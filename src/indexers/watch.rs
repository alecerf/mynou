//! Opt-in feed watching. Source I/O holds no storage lock, every poll commits
//! observations and captured candidates before routing, and a release only reaches
//! demand that already exists: a feed never creates a request.
use super::feed;
use crate::{
    Result,
    config::{Config, Source},
    engine::{
        Engine, lock,
        schedule::{State as ScheduleState, Task},
        try_lock,
    },
    integrations::{self, FeedEntry, WatchCandidate},
    json::Value,
    pack::{FeedPack, PackInFeed},
    requesters::engine::interest,
    store::{self, Job, RecordedRelease},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Unseen entries considered per poll; the rest stay new for the next poll.
const MAX_NEW_PER_POLL: usize = 200;
const MAX_POLLS_PER_PASS: usize = 4;
const MAX_ROUTES_PER_POLL: usize = 32;
const MAX_ROUTE_ROWS: usize = 200;
const ROUTE_BUDGET: Duration = Duration::from_secs(10);
const POLL_BUDGET: Duration = Duration::from_secs(30);
const BUSY_RETRY: Duration = Duration::from_secs(10);
const MAX_RETRY: Duration = Duration::from_secs(3_600);
/// Announced releases waiting per source; the oldest leave first.
const MAX_ANNOUNCED: usize = 64;

/// Volatile health: it resets when the service restarts, unlike the cursor.
pub(crate) struct Runtime {
    sources: BTreeMap<String, State>,
    started_at: u64,
}
impl Default for Runtime {
    fn default() -> Self {
        Self {
            sources: BTreeMap::new(),
            started_at: store::now(),
        }
    }
}
impl Runtime {
    /// Whether announced releases are due: `Some(true)` while a capture of them
    /// still routes, `Some(false)` when only queued ones wait.
    fn announced(&self, id: &str) -> Option<bool> {
        let state = self.sources.get(id)?;
        let waiting = state.announcing || !state.announced.is_empty();
        let due = state.announce_due.is_none_or(|at| at <= Instant::now());
        (waiting && due).then_some(state.announcing)
    }
}
#[derive(Default)]
struct State {
    next_due: Option<Instant>,
    next_due_at: Option<u64>,
    /// A poll of the source is under way.
    polling: bool,
    outcome: &'static str,
    last_attempt_at: u64,
    polls: u64,
    failures: u64,
    consecutive_failures: u32,
    last: Tally,
    routed: u64,
    upgrades: u64,
    /// Releases announced on IRC that wait for routing, oldest first.
    announced: Vec<FeedEntry>,
    /// The pending capture holds announced releases, so announcements route it.
    announcing: bool,
    announce_due: Option<Instant>,
    announce_outcome: &'static str,
    announcements: u64,
    /// Announced releases that left a full queue unrouted.
    dropped: u64,
}
#[derive(Clone, Copy, Default)]
struct Tally {
    baseline: bool,
    observed: u32,
    new_entries: u32,
    duplicates: u32,
    skipped: u32,
    truncated: bool,
    routed: u32,
    upgrades: u32,
    available: u32,
    unverified: u32,
    changed: u32,
    failed: u32,
    resumed: bool,
    pending: bool,
    examined: u32,
}
impl Tally {
    fn insert_into(&self, v: &mut Value) {
        v.insert("baseline", self.baseline);
        v.insert("observed", self.observed);
        v.insert("new", self.new_entries);
        v.insert("duplicates", self.duplicates);
        v.insert("skipped", self.skipped);
        v.insert("truncated", self.truncated);
        v.insert("routed", self.routed);
        v.insert("upgrades_queued", self.upgrades);
        v.insert("already_available", self.available);
        v.insert("unverified", self.unverified);
        v.insert("changed", self.changed);
        v.insert("routing_failed", self.failed);
        v.insert("routing_resumed", self.resumed);
        v.insert("routing_pending", self.pending);
        v.insert("routing_examined", self.examined);
    }
}

#[derive(Clone, Copy)]
enum Attach {
    Routed,
    Available,
    Unverified,
    Changed,
    Upgraded,
    /// Upgrades of this many episodes from one season pack.
    Packed(u32),
    Revoked,
    Retry,
}

/// Work that no one has started and that no other path has selected yet. Such
/// a job would otherwise search the indexers on its own. A wanted title is
/// routable as long as it waits, unless it is a film that is not out yet.
fn routable(job: &Job) -> bool {
    (job.state == "queued"
        || (job.state == "failed" && job.next_attempt_at != 0)
        || crate::wanted::routable(job, store::now()))
        && job.lease_id.is_none()
        && job.lease_until == 0
        && matches!(job.request.kind.as_str(), "movie" | "episode")
        && job.request.source_path.is_none()
        && job.request.source_url.is_none()
        && job.acquisition_url.is_none()
        && job.download_id.is_none()
        && job.release.is_none()
        && job.files.is_empty()
        && job.imports.is_empty()
        && job.upgrade_parent.is_none()
        && job.pack_file.is_none()
        && job.pack_origin.is_none()
        && job.shared_file.is_none()
        && job.shared_upgrade.is_none()
        && job.irc_origin.is_none()
}

/// The best fresh entry for `request`, passing over the releases `refused`
/// for this title once downloaded.
fn best(
    config: &Config,
    request: &store::Request,
    refused: &[String],
    fresh: &[&FeedEntry],
    source: &Source,
) -> Option<WatchCandidate> {
    fresh
        .iter()
        .filter(|entry| !integrations::refused(refused, &entry.release.title))
        .filter_map(|entry| integrations::assess_feed_entry(config, request, entry, source))
        .reduce(|best, next| if next.beats(&best) { next } else { best })
}

/// Whether `source` is the watched indexer with this stable ID.
fn watches(source: &Source, indexer: &str) -> bool {
    source.options.id.as_deref() == Some(indexer) && source.options.watched()
}

/// When the source may be polled again. A 429 cooldown and the source interval
/// bound the delay from below.
fn delay(source: &Source, outcome: &str, failures: u32) -> Duration {
    let interval = Duration::from_secs(source.options.watch.interval_secs);
    match outcome {
        "ok" => interval,
        "busy" => BUSY_RETRY.min(interval),
        "rate_limited" => {
            let wait = crate::indexers::cooldown(source)
                .unwrap_or_else(|| Duration::from_millis(source.options.min_interval_ms));
            (wait + Duration::from_secs(1)).max(Duration::from_secs(1))
        }
        _ => Duration::from_secs(30)
            .saturating_mul(1_u32 << failures.saturating_sub(1).min(7))
            .min(interval)
            .min(MAX_RETRY),
    }
}

impl Engine {
    /// Only configured scheduling metadata (at most MAX_WATCHED point
    /// lookups), never retained observations or captured candidate payloads.
    pub(crate) fn feed_backlog(&self, at: u64) -> Result<Value> {
        let Some(mut feeds) = try_lock(&self.feed_store)? else {
            return Ok(crate::inventory::report("busy", None));
        };
        let Some(runtime) = try_lock(&self.feed_runtime)? else {
            return Ok(crate::inventory::report("busy", None));
        };
        let last = match feeds.last_pass() {
            Ok(last) => last,
            Err(_) => return Ok(crate::inventory::backlog::unavailable()),
        };
        let mut count = 0;
        let mut unknown = 0_u64;
        let mut oldest = None;
        let mut enabled = false;
        let now = Instant::now();
        for source in &self.config().sources {
            if !self.config().downloads_enabled || !source.options.watched() {
                continue;
            }
            enabled = true;
            let state = runtime.sources.get(&feed::source_id(source));
            if state.and_then(|s| s.next_due).is_none_or(|due| due <= now) {
                count += 1;
                match state.map_or(Some(runtime.started_at), |state| state.next_due_at) {
                    Some(due) => {
                        let due = due.min(at);
                        oldest = Some(oldest.map_or(due, |old: u64| old.min(due)));
                    }
                    None => unknown += 1,
                }
            }
        }
        let due = crate::inventory::backlog::Due {
            count,
            unknown,
            oldest,
        };
        let mut report = crate::inventory::backlog::report("feed_source_pass", at, due, last);
        if !enabled {
            report.insert("state", "disabled");
        }
        Ok(report)
    }
    /// Each watched indexer's feed for the schedule: read every interval,
    /// sooner after a capture that still routes, later after failures. A
    /// source not polled since the start is due from the start.
    pub(crate) fn feed_schedule(&self, config: &Config) -> Vec<Task> {
        let Ok(runtime) = lock(&self.feed_runtime) else {
            return Vec::new();
        };
        let mut tasks = Vec::new();
        for source in config.sources.iter().filter(|s| s.options.watch.enabled) {
            let id = feed::source_id(source);
            let state = runtime.sources.get(&id);
            let outcome = state.map(|s| s.outcome).filter(|o| !o.is_empty());
            let task = Task::new(id.clone(), integrations::report_text(&source.name, 128))
                .every(source.options.watch.interval_secs)
                .last(state.map_or(0, |s| s.last_attempt_at), outcome);
            let task = if !source.options.watched() {
                let reason = if source.options.effective_enabled() {
                    "Kept for seeding and cross-seeds: its releases are not downloaded"
                } else {
                    "The indexer is paused or off"
                };
                task.hold(ScheduleState::Off, reason)
            } else {
                let mut task = task;
                task.next_run_at = Some(state.map_or(runtime.started_at, |s| {
                    s.next_due_at.unwrap_or(runtime.started_at)
                }));
                match state {
                    Some(s) if s.polling => task.state = ScheduleState::Running,
                    Some(s)
                        if s.consecutive_failures > 0 && !matches!(s.outcome, "ok" | "busy") =>
                    {
                        let n = s.consecutive_failures;
                        task.state = ScheduleState::Backoff;
                        task.reason = Some(format!(
                            "{n} failed poll{} in a row",
                            if n == 1 { "" } else { "s" }
                        ));
                    }
                    _ => {}
                }
                task
            };
            tasks.push(task);
        }
        tasks
    }
    pub fn feeds_retained(&self, query: &str) -> Result<Value> {
        let (after, limit) = feed::retained_query(query)?;
        lock(&self.feed_store)?.retained(after.as_deref(), limit)
    }
    /// One bounded pass over the sources that are due. `force` ignores only the
    /// watcher's own schedule: intervals, busy state and cooldowns still apply.
    pub fn feeds_poll(&self, only: Option<&str>, force: bool) -> Result<Value> {
        if self.read_only || self.stopped.load(Ordering::Acquire) {
            return Err("Feeds: polling requires the running service".into());
        }
        let config = self.config();
        if !config.downloads_enabled {
            return Err("Feeds: routing requires enabled downloads".into());
        }
        let _pass = self
            .feed_lock
            .try_lock()
            .map_err(|_| "Feeds: a poll is already in progress")?;
        let mut sources: Vec<(String, &Source)> = config
            .sources
            .iter()
            .filter(|source| source.options.watch.enabled)
            .map(|source| (feed::source_id(source), source))
            .collect();
        sources.sort_by(|a, b| a.0.cmp(&b.0));
        let scheduled = lock(&self.feed_store)?.schedule_cursor()?;
        let pivot = sources.partition_point(|(id, _)| id <= &scheduled);
        sources.rotate_left(pivot);
        if only.is_some_and(|id| !sources.iter().any(|(known, _)| known == id)) {
            return Err("Feeds: source is not watched".into());
        }
        let mut reports = Vec::new();
        let mut not_due = 0_u32;
        let mut completed = true;
        for (id, source) in sources {
            if only.is_some_and(|only| only != id) {
                continue;
            }
            if !source.options.watched() {
                // Resuming a paused source baselines it again, as does turning
                // downloads back on: nothing listed meanwhile is taken.
                let outcome = match lock(&self.feed_store)?.suspend(&id) {
                    Ok(_) if !source.options.downloads => "downloads_off",
                    Ok(_) => "disabled",
                    Err(_) => "storage_failed",
                };
                completed &= outcome != "storage_failed";
                let mut state = lock(&self.feed_runtime)?;
                let state = state.sources.entry(id.clone()).or_default();
                state.outcome = outcome;
                state.next_due = None;
                state.next_due_at = None;
                state.announced.clear();
                state.announcing = false;
                continue;
            }
            // Captured work is due at once after a restart and while it advances;
            // `poll_source` rests a pass that could not settle anything.
            let due = force
                || lock(&self.feed_runtime)?
                    .sources
                    .get(&id)
                    .and_then(|state| state.next_due)
                    .is_none_or(|at| at <= Instant::now());
            let announced = lock(&self.feed_runtime)?.announced(&id);
            if !due && announced.is_none() {
                not_due += 1;
                continue;
            }
            if reports.len() == MAX_POLLS_PER_PASS || self.stopped.load(Ordering::Acquire) {
                break;
            }
            if lock(&self.feed_store)?.scheduled(&id).is_err() {
                let mut failure = Value::object();
                failure.insert("id", id);
                failure.insert("outcome", "storage_failed");
                Tally::default().insert_into(&mut failure);
                reports.push(failure);
                break;
            }
            let report = match announced {
                Some(announcing) if announcing || !due => {
                    self.route_announced(source, &id, announcing)
                }
                _ => self.poll_source(source, &id),
            };
            reports.push(report);
        }
        let mut report = Value::object();
        report.insert("polled", reports.len() as u32);
        report.insert("not_due", not_due);
        if completed
            && only.is_none()
            && !force
            && !self.stopped.load(Ordering::Acquire)
            && reports
                .iter()
                .all(|r| r.get("outcome").and_then(Value::as_str) == Some("ok"))
        {
            lock(&self.feed_store)?.finish_pass(store::now())?;
        }
        report.insert("sources", Value::Array(reports));
        Ok(report)
    }

    fn poll_source(&self, source: &Source, id: &str) -> Value {
        let at = store::now();
        let mut tally = Tally::default();
        if let Ok(mut runtime) = lock(&self.feed_runtime) {
            runtime.sources.entry(id.to_owned()).or_default().polling = true;
        }
        let outcome = match self.run_poll(source, id, at, &mut tally) {
            Ok(()) => "ok",
            Err(code) => code,
        };
        if let Ok(mut runtime) = lock(&self.feed_runtime) {
            let state = runtime.sources.entry(id.to_owned()).or_default();
            state.polling = false;
            state.polls = state.polls.saturating_add(1);
            state.last_attempt_at = at;
            state.outcome = outcome;
            // A poll resumes whatever capture is pending, announced or not.
            state.announcing = false;
            if outcome == "ok" {
                if state.consecutive_failures > 0 {
                    crate::info!("Feed {}: polling again", source.name);
                }
                state.consecutive_failures = 0;
                state.last = tally;
            } else if outcome == "busy" {
                // Another request holds the source: this round is skipped and
                // tried again soon. Nothing failed, so no backoff builds up.
                crate::debug!("Feed {}: source busy, polling again soon", source.name);
            } else {
                state.failures = state.failures.saturating_add(1);
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                if outcome != "disabled" {
                    crate::warn!(
                        "Feed {}: poll failed ({outcome}), {} in a row",
                        source.name,
                        state.consecutive_failures
                    );
                }
            }
            state.routed = state.routed.saturating_add(u64::from(tally.routed));
            state.upgrades = state.upgrades.saturating_add(u64::from(tally.upgrades));
            let wait = if outcome == "ok" && tally.pending {
                if tally.examined > 0 && tally.unverified == 0 {
                    Duration::ZERO
                } else {
                    BUSY_RETRY
                }
            } else {
                delay(source, outcome, state.consecutive_failures.max(1))
            };
            state.next_due = Some(Instant::now() + wait);
            state.next_due_at = Some(store::now().saturating_add(wait.as_secs()));
        }
        let mut report = Value::object();
        report.insert("id", id);
        report.insert("outcome", outcome);
        tally.insert_into(&mut report);
        report
    }

    fn run_poll(
        &self,
        source: &Source,
        id: &str,
        at: u64,
        tally: &mut Tally,
    ) -> std::result::Result<(), &'static str> {
        drop(
            self.source_publication(source.options.protection)
                .map_err(|_| "protection_unavailable")?,
        );
        let policy_revision = {
            let mut policy = lock(&self.indexer_store).map_err(|_| "storage_failed")?;
            let (enabled, revision) = policy.authorization(id).map_err(|_| "storage_failed")?;
            if !enabled || !source.options.watched() {
                return Err("disabled");
            }
            revision
        };
        let pending = lock(&self.feed_store)
            .map_err(|_| "storage_failed")?
            .pending(id)
            .map_err(|_| "storage_failed")?;
        if let Some(generation) = pending {
            tally.resumed = true;
            if generation.header.policy_revision != policy_revision {
                lock(&self.feed_store)
                    .map_err(|_| "storage_failed")?
                    .suspend(id)
                    .map_err(|_| "storage_failed")?;
                return Ok(());
            }
            return self
                .route_generation(source, &generation, tally)
                .map_err(|_| "storage_failed");
        }
        let mut poll = integrations::poll_feed(source, Instant::now() + POLL_BUDGET)?;
        // An entry outside the capture bounds is skipped like a malformed item, so
        // one announcement can never reject the window that holds the others.
        let listed = poll.entries.len();
        poll.entries.retain(feed::generation::capturable);
        poll.skipped = poll
            .skipped
            .saturating_add((listed - poll.entries.len()) as u32);
        let ids: Vec<&str> = poll.entries.iter().map(|entry| entry.id.as_str()).collect();
        // The authoritative source policy fences a pause/re-enable during I/O.
        let generation = {
            let _publication = self
                .source_publication(source.options.protection)
                .map_err(|_| "protection_unavailable")?;
            let mut policy = lock(&self.indexer_store).map_err(|_| "storage_failed")?;
            let (enabled, revision) = policy.authorization(id).map_err(|_| "storage_failed")?;
            if !enabled || revision != policy_revision || !source.options.watched() {
                return Err("disabled");
            }
            let mut feeds = lock(&self.feed_store).map_err(|_| "storage_failed")?;
            let current = feeds
                .row(id)
                .map_err(|_| "storage_failed")?
                .ok_or("storage_failed")?;
            let observation = feed::observe(&current, &ids, at, MAX_NEW_PER_POLL);
            tally.baseline = observation.baseline;
            tally.observed = poll.entries.len() as u32;
            tally.new_entries = observation.fresh.len() as u32;
            tally.duplicates = observation.duplicates;
            tally.skipped = poll.skipped;
            tally.truncated = poll.truncated;
            if observation.baseline || observation.fresh.is_empty() {
                feeds
                    .commit(observation.record)
                    .map_err(|_| "storage_failed")?;
                None
            } else {
                let entries = observation
                    .fresh
                    .iter()
                    .map(|index| poll.entries[*index].clone())
                    .collect();
                let generation =
                    feed::generation::Generation::new(&observation.record, revision, entries, at)
                        .map_err(|_| "capture_rejected")?;
                feeds
                    .capture(observation.record, generation.clone())
                    .map_err(|_| "storage_failed")?;
                Some(generation)
            }
        };
        if let Some(generation) = generation {
            self.route_generation(source, &generation, tally)
                .map_err(|_| "storage_failed")?;
        }
        Ok(())
    }

    /// Queues a release an IRC channel announced for a watched indexer: the
    /// next feed pass routes it as an entry of that indexer's feed. Returns
    /// `queued`, `duplicate` or `ignored`.
    pub(crate) fn feed_announce(&self, indexer: &str, entry: FeedEntry) -> Result<&'static str> {
        let watched = self
            .config()
            .sources
            .iter()
            .any(|source| watches(source, indexer));
        if !watched || !self.config().downloads_enabled || self.read_only {
            return Ok("ignored");
        }
        let mut runtime = lock(&self.feed_runtime)?;
        let state = runtime.sources.entry(indexer.to_owned()).or_default();
        if state.announced.iter().any(|queued| queued.id == entry.id) {
            return Ok("duplicate");
        }
        if state.announced.len() == MAX_ANNOUNCED {
            state.announced.remove(0);
            state.dropped = state.dropped.saturating_add(1);
        }
        state.announced.push(entry);
        state.announcements = state.announcements.saturating_add(1);
        Ok("queued")
    }

    /// Routes the releases announced for a source between its polls.
    fn route_announced(&self, source: &Source, id: &str, announcing: bool) -> Value {
        let mut tally = Tally::default();
        let (outcome, owned) = match self.run_announced(source, id, announcing, &mut tally) {
            Ok(owned) => ("ok", owned),
            Err(code) => (code, false),
        };
        if let Ok(mut runtime) = lock(&self.feed_runtime) {
            let state = runtime.sources.entry(id.to_owned()).or_default();
            if outcome == "disabled" {
                state.announced.clear();
            } else if outcome != "ok" && outcome != state.announce_outcome {
                crate::warn!("Feed {}: announcements wait ({outcome})", source.name);
            }
            state.announce_outcome = outcome;
            state.announcing = owned;
            state.routed = state.routed.saturating_add(u64::from(tally.routed));
            state.upgrades = state.upgrades.saturating_add(u64::from(tally.upgrades));
            let advanced = owned && tally.examined > 0 && tally.unverified == 0;
            state.announce_due = if outcome != "ok" {
                Some(Instant::now() + delay(source, outcome, 1))
            } else if tally.pending && !advanced {
                Some(Instant::now() + BUSY_RETRY)
            } else {
                None
            };
        }
        let mut report = Value::object();
        report.insert("id", id);
        report.insert("outcome", outcome);
        report.insert("announced", true);
        tally.insert_into(&mut report);
        report
    }

    /// Captures the queued announcements as one generation of the source's
    /// feed, or resumes the one they captured before. Returns whether a capture
    /// of announced releases still routes.
    fn run_announced(
        &self,
        source: &Source,
        id: &str,
        announcing: bool,
        tally: &mut Tally,
    ) -> std::result::Result<bool, &'static str> {
        let at = store::now();
        let generation = {
            let _publication = self
                .source_publication(source.options.protection)
                .map_err(|_| "protection_unavailable")?;
            let mut policy = lock(&self.indexer_store).map_err(|_| "storage_failed")?;
            let (enabled, revision) = policy.authorization(id).map_err(|_| "storage_failed")?;
            if !enabled || !source.options.watched() {
                return Err("disabled");
            }
            let mut feeds = lock(&self.feed_store).map_err(|_| "storage_failed")?;
            let pending = feeds.pending_header(id).map_err(|_| "storage_failed")?;
            if pending.is_some() {
                if !announcing {
                    // The poll that captured it routes it first.
                    tally.pending = true;
                    return Ok(false);
                }
                let generation = feeds
                    .pending(id)
                    .map_err(|_| "storage_failed")?
                    .ok_or("storage_failed")?;
                tally.resumed = true;
                if generation.header.policy_revision != revision {
                    feeds.suspend(id).map_err(|_| "storage_failed")?;
                    return Ok(false);
                }
                generation
            } else {
                let queued = self.queued_announcements(id);
                if queued.is_empty() {
                    return Ok(false);
                }
                let current = feeds
                    .row(id)
                    .map_err(|_| "storage_failed")?
                    .ok_or("storage_failed")?;
                let ids: Vec<&str> = queued.iter().map(|entry| entry.id.as_str()).collect();
                tally.observed = queued.len() as u32;
                let Some(observation) = feed::announced(&current, &ids, at) else {
                    // Until a poll sets the baseline, nothing the feed lists is new.
                    tally.skipped = tally.observed;
                    self.settle_announcements(id, &queued);
                    return Ok(false);
                };
                tally.new_entries = observation.fresh.len() as u32;
                tally.duplicates = observation.duplicates;
                if observation.fresh.is_empty() {
                    self.settle_announcements(id, &queued);
                    return Ok(false);
                }
                let entries = observation
                    .fresh
                    .iter()
                    .map(|index| queued[*index].clone())
                    .collect();
                let Ok(generation) =
                    feed::generation::Generation::new(&observation.record, revision, entries, at)
                else {
                    self.settle_announcements(id, &queued);
                    return Err("capture_rejected");
                };
                feeds
                    .capture(observation.record, generation.clone())
                    .map_err(|_| "storage_failed")?;
                self.settle_announcements(id, &queued);
                generation
            }
        };
        self.route_generation(source, &generation, tally)
            .map_err(|_| "storage_failed")?;
        Ok(tally.pending)
    }

    fn queued_announcements(&self, id: &str) -> Vec<FeedEntry> {
        let Ok(runtime) = lock(&self.feed_runtime) else {
            return Vec::new();
        };
        runtime
            .sources
            .get(id)
            .map(|state| state.announced.clone())
            .unwrap_or_default()
    }

    /// Removes announcements that were captured, or that are known or early.
    fn settle_announcements(&self, id: &str, settled: &[FeedEntry]) {
        if let Ok(mut runtime) = lock(&self.feed_runtime)
            && let Some(state) = runtime.sources.get_mut(id)
        {
            state
                .announced
                .retain(|entry| !settled.iter().any(|done| done.id == entry.id));
        }
    }

    fn route_generation(
        &self,
        source: &Source,
        generation: &feed::generation::Generation,
        tally: &mut Tally,
    ) -> Result<()> {
        self.route_window(
            source,
            &generation.header,
            &generation.entries,
            tally,
            Instant::now() + ROUTE_BUDGET,
        )?;
        if tally.routed > 0 {
            self.requester_reconcile()?;
        }
        Ok(())
    }
    fn route_window(
        &self,
        source: &Source,
        header: &feed::generation::Header,
        entries: &[FeedEntry],
        tally: &mut Tally,
        deadline: Instant,
    ) -> Result<()> {
        tally.pending = true;
        let fresh: Vec<_> = entries.iter().collect();
        let mut durable = header.clone();
        let mut progress = durable.clone();
        let _upgrades = if progress.library {
            if !self.config().monitoring.enabled {
                lock(&self.feed_store)?.checkpoint(&durable, None)?;
                tally.pending = false;
                return Ok(());
            }
            match self.upgrade_lock.try_lock() {
                Ok(guard) => Some(guard),
                Err(_) => return Ok(()),
            }
        } else {
            None
        };
        let page = if progress.library {
            lock(&self.store)?.library_page(
                progress.after.as_deref(),
                MAX_ROUTE_ROWS - tally.examined as usize,
            )?
        } else {
            lock(&self.store)?.page(
                progress.after.as_deref(),
                MAX_ROUTE_ROWS - tally.examined as usize,
            )?
        };
        let mut settled = 0;
        // Seasons offered their packs in this window.
        let mut seasons = BTreeSet::new();
        // An excluded request takes no release from a feed.
        let excluded = self.exclusion_set()?;
        for job in &page.jobs {
            if tally.routed as usize + tally.upgrades as usize >= MAX_ROUTES_PER_POLL
                || Instant::now() >= deadline
                || self.stopped.load(Ordering::Acquire)
            {
                break;
            }
            let eligible = if progress.library || !routable(job) || excluded.job(job).is_some() {
                false
            } else {
                let requesters = lock(&self.requester_store)?;
                interest(&*requesters, job, &self.config())?
            };
            let action = if progress.library {
                // A season pack is read only at the start of a window.
                let timing = (deadline, tally.examined == 0);
                self.library_offer(
                    source,
                    header.policy_revision,
                    job,
                    &fresh,
                    &mut seasons,
                    timing,
                )?
            } else if eligible {
                let config = self.configuration_for(job)?;
                // `Some(None)` searches the episode now, for its season pack.
                let own = || {
                    best(
                        &config,
                        &job.request,
                        &job.rejected_releases,
                        &fresh,
                        source,
                    )
                };
                let packs = self.pack_in_feed(&config, source, job, &fresh)?;
                let mut own = own();
                let found = own.is_some();
                if !matches!(packs, PackInFeed::Episode)
                    && let Some(release) = own.take()
                {
                    self.set_release_aside(&config, job, release)?;
                }
                let offer = match packs {
                    PackInFeed::Search => None,
                    PackInFeed::Offered => Some(None),
                    PackInFeed::Unsearched => found.then_some(None),
                    PackInFeed::Episode => own.map(Some),
                };
                match offer {
                    Some(candidate) => self.attach_release(
                        source,
                        header.policy_revision,
                        job,
                        &config,
                        candidate.as_ref(),
                    )?,
                    None => Attach::Changed,
                }
            } else {
                Attach::Changed
            };
            tally.examined += 1;
            match action {
                Attach::Revoked => {
                    lock(&self.feed_store)?.suspend(&header.source)?;
                    tally.pending = false;
                    return Ok(());
                }
                Attach::Retry | Attach::Unverified => {
                    tally.unverified += 1;
                    break;
                }
                Attach::Routed => tally.routed += 1,
                Attach::Upgraded => tally.upgrades += 1,
                Attach::Packed(count) => tally.upgrades += count,
                Attach::Available => tally.available += 1,
                Attach::Changed => tally.changed += 1,
            }
            progress.after = Some(format!("{:016x}{}", job.created_at, job.id));
            settled += 1;
            if matches!(
                action,
                Attach::Routed | Attach::Upgraded | Attach::Packed(_)
            ) {
                if !lock(&self.feed_store)?.checkpoint(&durable, Some(&progress))? {
                    tally.pending = false;
                    return Ok(());
                }
                durable.clone_from(&progress);
            }
        }
        if settled == page.jobs.len() && page.next.is_none() {
            if progress.library || !self.config().monitoring.enabled {
                lock(&self.feed_store)?.checkpoint(&durable, None)?;
                tally.pending = false;
            } else {
                progress.library = true;
                progress.after = None;
                tally.pending = lock(&self.feed_store)?.checkpoint(&durable, Some(&progress))?;
                if tally.pending
                    && tally.examined < MAX_ROUTE_ROWS as u32
                    && tally.routed + tally.upgrades < MAX_ROUTES_PER_POLL as u32
                    && Instant::now() < deadline
                {
                    self.route_window(source, &progress, entries, tally, deadline)?;
                }
            }
        } else if progress != durable {
            tally.pending = lock(&self.feed_store)?.checkpoint(&durable, Some(&progress))?;
        }
        Ok(())
    }

    /// Gives a waiting request the release a feed offers; without one, the
    /// request is searched now.
    fn attach_release(
        &self,
        source: &Source,
        policy_revision: u64,
        job: &Job,
        config: &Config,
        candidate: Option<&WatchCandidate>,
    ) -> Result<Attach> {
        // Existing media is verified outside storage locks, as the search path does.
        if config.plex.enabled {
            match integrations::available_before(
                config,
                &job.request,
                job.requester.is_some(),
                Instant::now() + Duration::from_secs(10),
            ) {
                Ok(false) => {}
                Ok(true) => return Ok(Attach::Available),
                Err(_) => return Ok(Attach::Unverified),
            }
        }
        let _publication = self.source_publication(source.options.protection)?;
        // Policy/control and requester locks fence the final job mutation.
        let mut policy = lock(&self.indexer_store)?;
        let (enabled, revision) = policy.authorization(&feed::source_id(source))?;
        if !enabled || revision != policy_revision || !source.options.watched() {
            return Ok(Attach::Revoked);
        }
        let requesters = lock(&self.requester_store)?;
        let mut jobs = lock(&self.store)?;
        let Some(current) = jobs.get(&job.id)? else {
            return Ok(Attach::Changed);
        };
        if self.stopped.load(Ordering::Acquire) {
            return Ok(Attach::Retry);
        }
        if !self.config().downloads_enabled
            || !source.options.watched()
            || &current != job
            || !routable(&current)
            || !interest(&*requesters, &current, &self.config())?
        {
            return Ok(Attach::Changed);
        }
        let mut next = current;
        next.state = "queued".into();
        next.last_error = None;
        next.next_attempt_at = 0;
        let Some(candidate) = candidate else {
            jobs.update_as(next, crate::activity::FEED_PACK)?;
            return Ok(Attach::Routed);
        };
        next.acquisition_url = Some(candidate.url.clone());
        next.release = Some(RecordedRelease {
            source_id: candidate.source_id.clone(),
            size_bytes: candidate.size_bytes,
            title: candidate.title.clone(),
            profile: candidate.profile.clone(),
        });
        jobs.update_as(next, crate::activity::FEED_RELEASE)?;
        Ok(Attach::Routed)
    }

    /// Offers a feed's new entries to the library title `job`: a release of
    /// the title itself, else, with series packs on, a pack of its season.
    fn library_offer(
        &self,
        source: &Source,
        policy_revision: u64,
        job: &Job,
        fresh: &[&FeedEntry],
        seasons: &mut BTreeSet<(String, u32)>,
        timing: (Instant, bool),
    ) -> Result<Attach> {
        // An excluded title keeps the file it has: no upgrade, no pack.
        if self.excluded_job(job)? {
            return Ok(Attach::Changed);
        }
        // Most of a large library is not in a given feed: a title no
        // entry names is passed over without a lock.
        if crate::library::offered(job, fresh) {
            let action = self.attach_upgrade(source, policy_revision, job, fresh)?;
            if !matches!(action, Attach::Changed) {
                return Ok(action);
            }
        }
        if !self.config().series_packs_enabled {
            return Ok(Attach::Changed);
        }
        let pack = self.feed_season_pack(source, policy_revision, job, fresh, seasons, timing)?;
        Ok(match pack {
            FeedPack::Skipped | FeedPack::Queued(0) => Attach::Changed,
            FeedPack::Queued(count) => Attach::Packed(count),
            FeedPack::Later => Attach::Retry,
            FeedPack::Revoked => Attach::Revoked,
        })
    }

    fn attach_upgrade(
        &self,
        source: &Source,
        policy_revision: u64,
        parent: &Job,
        fresh: &[&FeedEntry],
    ) -> Result<Attach> {
        let _publication = self.source_publication(source.options.protection)?;
        let mut policy = lock(&self.indexer_store)?;
        let (enabled, revision) = policy.authorization(&feed::source_id(source))?;
        if !enabled || revision != policy_revision || !source.options.watched() {
            return Ok(Attach::Revoked);
        }
        if self.stopped.load(Ordering::Acquire) {
            return Ok(Attach::Retry);
        }
        let requesters = lock(&self.requester_store)?;
        let mut jobs = lock(&self.store)?;
        let Some(current) = jobs.get(&parent.id)? else {
            return Ok(Attach::Changed);
        };
        if &current != parent
            || !current.monitored
            || current.shared_file.is_some()
            || !matches!(current.request.kind.as_str(), "movie" | "episode")
            || !jobs.is_library_tip(&current.id)?
            || !crate::library::import_exists(&current)
            || !interest(&*requesters, &current, &self.config())?
        {
            return Ok(Attach::Changed);
        }
        let config = self.configuration_for(&current)?;
        let Some(candidate) = crate::library::upgrade_candidate(&config, &current, fresh, source)
        else {
            return Ok(Attach::Changed);
        };
        let mut request = current.request.clone();
        request.source_path = None;
        if current.acquisition_url.as_deref() == Some(candidate.url.as_str())
            || current.request.source_url.as_deref() == Some(candidate.url.as_str())
        {
            return Ok(Attach::Changed);
        }
        request.source_url = Some(candidate.url.clone());
        let release = RecordedRelease {
            source_id: candidate.source_id,
            size_bytes: candidate.size_bytes,
            title: candidate.title,
            profile: candidate.profile,
        };
        let before = jobs.sequence()?;
        let origin = crate::activity::Origin::from_source("feed", &feed::source_id(source));
        match jobs.submit_upgrade_from(&current.id, request, release, origin) {
            Ok(_) => Ok(if jobs.sequence()? != before {
                Attach::Upgraded
            } else {
                Attach::Changed
            }),
            Err(error)
                if matches!(
                    error.as_str(),
                    "an upgrade for this media is already pending"
                        | "upgrade source URL is already owned by an unrelated request"
                ) =>
            {
                Ok(Attach::Changed)
            }
            Err(error) => Err(error),
        }
    }

    pub fn feeds(&self) -> Result<Value> {
        let mut feeds = lock(&self.feed_store)?;
        let runtime = lock(&self.feed_runtime)?;
        let mut rows = Vec::new();
        for source in self.config().sources.iter().filter(|source| {
            matches!(source.kind.as_str(), "rss" | "torznab") || source.options.watched()
        }) {
            let id = feed::source_id(source);
            let mut v = Value::object();
            v.insert("id", id.clone());
            v.insert("name", integrations::report_text(&source.name, 128));
            v.insert("kind", source.kind.clone());
            v.insert("watch_enabled", source.options.watch.enabled);
            v.insert("protection", source.options.protection.name());
            v.insert(
                "protection_ready",
                source
                    .options
                    .protection
                    .check(source.options.network.as_ref())
                    .is_ok(),
            );
            v.insert("active", source.options.watched());
            v.insert(
                "interval_secs",
                source.options.watch.interval_secs.to_string(),
            );
            let pending = feeds.pending_header(&id)?;
            v.insert("routing_pending", pending.is_some());
            v.insert(
                "captured_entries",
                pending.as_ref().map_or(0, |header| header.count as u32),
            );
            v.insert(
                "routing_captured_at",
                pending
                    .as_ref()
                    .map_or(0, |header| header.captured_at)
                    .to_string(),
            );
            v.insert(
                "routing_phase",
                pending.as_ref().map_or(Value::Null, |header| {
                    Value::from(if header.library { "library" } else { "jobs" })
                }),
            );
            let owned_row = feeds.row(&id)?;
            let row = owned_row.as_ref();
            v.insert("baselined", row.is_some_and(|row| row.baselined));
            v.insert(
                "baselined_at",
                row.map_or(0, |row| row.baselined_at).to_string(),
            );
            v.insert(
                "last_success_at",
                row.map_or(0, |row| row.last_success_at).to_string(),
            );
            v.insert("successes", row.map_or(0, |row| row.successes).to_string());
            v.insert(
                "new_entries",
                row.map_or(0, |row| row.new_entries).to_string(),
            );
            v.insert(
                "retained_identities",
                row.map_or(0, |row| row.seen.len()) as u32,
            );
            v.insert("cursor_set", row.is_some_and(|row| !row.cursor.is_empty()));
            let state = runtime.sources.get(&id);
            let outcome = state.map_or("", |state| state.outcome);
            v.insert(
                "last_outcome",
                if outcome.is_empty() {
                    Value::Null
                } else {
                    outcome.into()
                },
            );
            v.insert(
                "last_attempt_at",
                state.map_or(0, |state| state.last_attempt_at).to_string(),
            );
            v.insert("polls", state.map_or(0, |state| state.polls).to_string());
            v.insert(
                "failures",
                state.map_or(0, |state| state.failures).to_string(),
            );
            v.insert(
                "consecutive_failures",
                state.map_or(0, |state| state.consecutive_failures),
            );
            v.insert(
                "next_poll_in_secs",
                state
                    .and_then(|state| state.next_due)
                    .map_or(Value::Null, |at| {
                        (at.saturating_duration_since(Instant::now()).as_secs() as u32).into()
                    }),
            );
            v.insert(
                "cooldown_secs",
                crate::indexers::cooldown(source).map_or(Value::Null, |wait| {
                    (wait.as_secs().min(u64::from(u32::MAX)) as u32).into()
                }),
            );
            let last = state.map(|state| state.last).unwrap_or_default();
            v.insert("last_observed", last.observed);
            v.insert("last_new", last.new_entries);
            v.insert("last_skipped", last.skipped);
            v.insert("routed", state.map_or(0, |state| state.routed).to_string());
            v.insert(
                "upgrades_queued",
                state.map_or(0, |state| state.upgrades).to_string(),
            );
            v.insert(
                "announced",
                state.map_or(0, |state| state.announcements).to_string(),
            );
            v.insert(
                "announced_waiting",
                state.map_or(0, |state| state.announced.len() as u32),
            );
            v.insert(
                "announced_dropped",
                state.map_or(0, |state| state.dropped).to_string(),
            );
            let announced = state.map_or("", |state| state.announce_outcome);
            v.insert(
                "last_announced_outcome",
                if announced.is_empty() {
                    Value::Null
                } else {
                    announced.into()
                },
            );
            rows.push(v);
        }
        let mut report = Value::object();
        report.insert("routing_enabled", self.config().downloads_enabled);
        let (generations, entries) = feeds.routing_counts()?;
        report.insert("pending_generations", generations.to_string());
        report.insert("captured_entries", entries.to_string());
        report.insert("retained_sources", feeds.total()?.to_string());
        report.insert("sources", Value::Array(rows));
        Ok(report)
    }
}

pub(crate) fn start(engine: &Arc<Engine>, handles: &mut Vec<JoinHandle<()>>) {
    if !engine.config().downloads_enabled
        || !engine
            .config()
            .sources
            .iter()
            .any(|source| source.options.watch.enabled)
    {
        return;
    }
    let engine = engine.clone();
    handles.push(thread::spawn(move || {
        while !engine.stopped.load(Ordering::Acquire) {
            let _ = engine.feeds_poll(None, false);
            engine.wait(1000);
        }
    }));
}
