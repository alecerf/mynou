//! When the background work runs next, for `GET /api/schedule`. Each task
//! Mynou runs on its own says how often it runs, when it last ran and how
//! that went, and when it runs next, or why it has no next time: it is off,
//! always on, has nothing to do, waits for something, or backs off after
//! failures. Tasks that run once per indexer or IRC channel list each one.
//!
//! Everything comes from what the workers keep in memory and from the
//! scheduling indexes that status reads already. Nothing here waits for a
//! store a long operation holds, reads a record, lists a folder or reaches
//! the network, and no worker waits for it: the workers only record the
//! start and end of their passes, under a lock of their own.
use super::{Engine, library_upgrades_off, lock, try_lock};
use crate::{Result, config::Config, json::Value, store};
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// How long the request, series, upgrade and watchlist loops rest between
/// two passes.
pub(crate) const PAUSE: Duration = Duration::from_secs(60);
/// How often the update check runs.
const UPDATE_EVERY: u64 = 24 * 3_600;

/// What a worker recorded of its passes, in Unix seconds; 0 when unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pass {
    /// When the pass under way started; 0 while none runs.
    pub(crate) running_since: u64,
    /// When the last pass ended.
    pub(crate) finished_at: u64,
    /// Whether the last pass failed.
    pub(crate) failed: bool,
    /// When the worker looks again.
    pub(crate) next_at: u64,
}

/// The passes of the worker loops, by task. A loop that never recorded one
/// is not running.
#[derive(Default)]
pub(crate) struct Passes {
    started: AtomicBool,
    passes: Mutex<BTreeMap<&'static str, Pass>>,
}

impl Passes {
    fn with(&self, task: &'static str, change: impl FnOnce(&mut Pass, u64)) {
        let now = store::now();
        if let Ok(mut passes) = self.passes.lock() {
            change(passes.entry(task).or_default(), now);
        }
    }

    /// The workers started, once startup checks passed.
    pub(crate) fn workers_started(&self) {
        self.started.store(true, Ordering::Release);
    }

    /// A pass of `task` starts.
    pub(crate) fn begin(&self, task: &'static str) {
        self.with(task, |pass, now| pass.running_since = now.max(1));
    }

    /// A pass of `task` ended, and its loop looks again after `wait`.
    pub(crate) fn end(&self, task: &'static str, ok: bool, wait: Duration) {
        self.with(task, |pass, now| {
            pass.running_since = 0;
            pass.finished_at = now;
            pass.failed = !ok;
            pass.next_at = now.saturating_add(wait.as_secs());
        });
    }

    /// `task` did its work at once, such as handing a title to a worker.
    pub(crate) fn ran(&self, task: &'static str, ok: bool) {
        self.with(task, |pass, now| {
            pass.finished_at = now;
            pass.failed = !ok;
        });
    }

    /// The loop of `task` looks again after `wait`.
    pub(crate) fn wake(&self, task: &'static str, wait: Duration) {
        self.with(task, |pass, now| {
            pass.next_at = now.saturating_add(wait.as_secs());
        });
    }

    pub(crate) fn get(&self, task: &str) -> Option<Pass> {
        self.passes.lock().ok()?.get(task).copied()
    }
}

/// Where a task stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// It runs next at `next_run_at`, which may be past when work is due and
    /// its loop takes it at its next turn.
    Scheduled,
    /// A pass runs now.
    Running,
    /// Always on, with no single next time, such as a connection.
    Continuous,
    /// Nothing to do: it runs again once something comes.
    Idle,
    /// Off by the settings, or not started; `reason` says why.
    Off,
    /// Held by something else, which `reason` names.
    Waiting,
    /// Failed lately: it tries again at `next_run_at`.
    Backoff,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Running => "running",
            Self::Continuous => "continuous",
            Self::Idle => "idle",
            Self::Off => "off",
            Self::Waiting => "waiting",
            Self::Backoff => "backoff",
        }
    }
}

/// One task, or one indexer or channel of a task.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Task {
    pub(crate) id: String,
    /// What it is called: a task's label, or a source's name.
    pub(crate) label: String,
    /// How often it runs; `None` when no timer drives it.
    pub(crate) interval_secs: Option<u64>,
    pub(crate) last_run_at: Option<u64>,
    /// `ok`, `failed`, or the code of a source's last outcome.
    pub(crate) last_outcome: Option<String>,
    pub(crate) next_run_at: Option<u64>,
    pub(crate) state: State,
    pub(crate) reason: Option<String>,
    /// Each indexer or channel, for a task that runs once per source.
    pub(crate) sources: Option<Vec<Task>>,
}

impl Task {
    pub(crate) fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            interval_secs: None,
            last_run_at: None,
            last_outcome: None,
            next_run_at: None,
            state: State::Scheduled,
            reason: None,
            sources: None,
        }
    }

    pub(crate) fn every(mut self, secs: u64) -> Self {
        self.interval_secs = Some(secs);
        self
    }

    /// Leaves the task in `state` for `reason`, with no next time.
    pub(crate) fn hold(mut self, state: State, reason: impl Into<String>) -> Self {
        self.state = state;
        self.reason = Some(reason.into());
        self.next_run_at = None;
        self
    }

    pub(crate) fn continuous(mut self) -> Self {
        self.state = State::Continuous;
        self
    }

    /// The last run, at `at` (0 when none), and how it went.
    pub(crate) fn last(mut self, at: u64, outcome: Option<&str>) -> Self {
        self.last_run_at = (at > 0).then_some(at);
        self.last_outcome = self.last_run_at.and(outcome).map(str::to_owned);
        self
    }

    /// The task as its loop recorded it: running, or next at its next turn
    /// unless `next` is given. Its last pass counts when it ended later than
    /// `last`, which another record of the work gives.
    fn passes(mut self, pass: Option<Pass>, next: Option<u64>) -> Self {
        let pass = pass.unwrap_or_default();
        if pass.finished_at > 0 && self.last_run_at.is_none_or(|last| pass.finished_at >= last) {
            let outcome = if pass.failed { "failed" } else { "ok" };
            self = self.last(pass.finished_at, Some(outcome));
        }
        self.next_run_at = next.or((pass.next_at > 0).then_some(pass.next_at));
        if pass.running_since > 0 {
            self.state = State::Running;
        }
        self
    }

    pub(crate) fn to_json(&self, source: bool) -> Value {
        let number = |n: Option<u64>| n.map_or(Value::Null, |n| Value::Number(n as f64));
        let text = |s: &Option<String>| s.clone().map_or(Value::Null, Value::String);
        let mut v = Value::object();
        v.insert("id", self.id.clone());
        v.insert(if source { "name" } else { "label" }, self.label.clone());
        v.insert("interval_secs", number(self.interval_secs));
        v.insert("last_run_at", number(self.last_run_at));
        v.insert("last_outcome", text(&self.last_outcome));
        v.insert("next_run_at", number(self.next_run_at));
        v.insert("state", self.state.name());
        v.insert("reason", text(&self.reason));
        if let Some(sources) = &self.sources {
            let sources = sources.iter().map(|source| source.to_json(true)).collect();
            v.insert("sources", Value::Array(sources));
        }
        v
    }
}

/// `at`, an instant of the monotonic clock, in Unix seconds, given that
/// `clock` is `now`. A past instant gives a past time.
pub(crate) fn unix(at: Instant, clock: Instant, now: u64) -> u64 {
    match at.checked_duration_since(clock) {
        Some(ahead) => now.saturating_add(ahead.as_secs() + u64::from(ahead.subsec_nanos() > 0)),
        None => now.saturating_sub(clock.duration_since(at).as_secs()),
    }
}

/// When a loop that wakes at `wake` and takes the items due at each turn
/// works next: at that turn while `due` items wait, else when the first
/// item falls due, but not before the loop wakes. `None` with nothing due
/// and nothing to come.
pub(crate) fn item_next(due: bool, first: Option<u64>, wake: Option<u64>, now: u64) -> Option<u64> {
    if due {
        return Some(wake.unwrap_or(now));
    }
    first.map(|at| at.max(wake.unwrap_or(0)))
}

/// A task that runs once per source, from its sources. It runs next when
/// its first source does, as often as its most frequent one; it last ran
/// when one last did. It runs while one does, is always on while one is,
/// and waits or backs off only when every source that is on does. With
/// every source off, it is off for `off`.
pub(crate) fn combine(task: Task, sources: Vec<Task>, off: &str) -> Task {
    let mut task = task;
    let active: Vec<&Task> = sources.iter().filter(|s| s.state != State::Off).collect();
    let latest = sources
        .iter()
        .filter(|s| s.last_run_at.is_some())
        .max_by_key(|s| s.last_run_at);
    task.last_run_at = latest.and_then(|s| s.last_run_at);
    task.last_outcome = latest.and_then(|s| s.last_outcome.clone());
    task.interval_secs = active.iter().filter_map(|s| s.interval_secs).min();
    task.next_run_at = active.iter().filter_map(|s| s.next_run_at).min();
    let every = |state: State| active.iter().all(|s| s.state == state);
    let any = |state: State| active.iter().any(|s| s.state == state);
    task.state = if active.is_empty() {
        State::Off
    } else if any(State::Running) {
        State::Running
    } else if any(State::Scheduled) {
        State::Scheduled
    } else if any(State::Continuous) {
        State::Continuous
    } else if every(State::Backoff) {
        State::Backoff
    } else if every(State::Waiting) {
        State::Waiting
    } else if any(State::Idle) {
        State::Idle
    } else {
        State::Waiting
    };
    task.reason = match task.state {
        State::Off => Some(off.to_owned()),
        State::Backoff => Some("Every source failed lately and tries again later".to_owned()),
        State::Waiting => active.iter().find_map(|s| s.reason.clone()),
        _ => None,
    };
    if task.state == State::Off {
        task.next_run_at = None;
    }
    task.sources = Some(sources);
    task
}

/// The reason a whole engine runs no worker, if it runs none.
fn held(engine: &Engine) -> Option<(State, &'static str)> {
    if engine.read_only {
        Some((State::Off, "A read-only preview runs no background work"))
    } else if engine.stopped.load(Ordering::Acquire) {
        Some((State::Off, "Mynou is stopping"))
    } else if engine.starting.load(Ordering::Acquire) {
        Some((
            State::Waiting,
            "Mynou checks its stored data before it starts working",
        ))
    } else if !engine.passes.started.load(Ordering::Acquire) {
        Some((State::Off, "The background workers are not running"))
    } else {
        None
    }
}

/// A capital to the first letter of a reason worded inside a sentence.
fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

impl Engine {
    /// Every task Mynou runs in the background, in a fixed order.
    pub fn schedule(&self) -> Result<Value> {
        let config = self.config();
        let now = store::now();
        let clock = Instant::now();
        let mut tasks = vec![
            self.requests_task(),
            self.feeds_task(&config),
            self.cross_seed_task(&config, now, clock)?,
            self.wanted_task(&config, now)?,
            self.series_task(&config, now)?,
            self.library_task(&config, now)?,
            self.watchlists_task(&config)?,
            self.transfers_task(),
            self.irc_task(&config),
            self.cross_seed_scan_task(&config, now, clock)?,
            self.season_folders_task(),
            self.update_task(&config, now, clock),
        ];
        if let Some((state, reason)) = held(self) {
            for task in &mut tasks {
                if task.state != State::Off {
                    *task = task.clone().hold(state, reason);
                    task.sources = None;
                }
            }
        }
        let mut v = Value::object();
        v.insert("now", Value::Number(now as f64));
        v.insert(
            "tasks",
            Value::Array(tasks.iter().map(|task| task.to_json(false)).collect()),
        );
        Ok(v)
    }

    /// The request workers look for a job at every poll interval.
    fn requests_task(&self) -> Task {
        let task = Task::new("requests", "Requests").continuous();
        match self.claims_held() {
            Some(reason) => task.hold(State::Waiting, capital(&reason)),
            None => task,
        }
    }

    /// The feed of each watched indexer, read at its own interval.
    fn feeds_task(&self, config: &Config) -> Task {
        let task = Task::new("feeds", "Indexer feeds");
        if !config.downloads_enabled {
            return task.hold(State::Off, "Downloads are off, so no feed is read");
        }
        let sources = self.feed_schedule(config);
        if sources.is_empty() {
            return task.hold(State::Off, "No indexer has its feed watched");
        }
        combine(task, sources, "Every watched indexer is paused")
    }

    /// The feed of each indexer that looks for cross-seeds, read at its own
    /// interval; the searches for completed transfers follow every pass.
    fn cross_seed_task(&self, config: &Config, now: u64, clock: Instant) -> Result<Task> {
        let task = Task::new("cross_seed", "Cross-seed feeds");
        if let Some(reason) = cross_seed_off(config) {
            return Ok(task.hold(State::Off, reason));
        }
        let pass = self.passes.get("cross_seed");
        let next_pass = pass.map(|pass| pass.next_at).filter(|&at| at > 0);
        let sources = self.cross_seed_schedule(config, now, clock, next_pass)?;
        Ok(combine(
            task,
            sources,
            "No indexer reads its feed for cross-seeds",
        ))
    }

    /// The folders scanned for cross-seeds, at their own interval.
    fn cross_seed_scan_task(&self, config: &Config, now: u64, clock: Instant) -> Result<Task> {
        let task = Task::new("cross_seed_scan", "Cross-seed folder scan");
        if let Some(reason) = cross_seed_off(config) {
            return Ok(task.hold(State::Off, reason));
        }
        let folders = &config.cross_seed_folders;
        let Some(interval) = folders.scan_interval_secs else {
            return Ok(task.hold(State::Off, "No scan interval is set"));
        };
        if folders.scan.is_empty() {
            return Ok(task.hold(State::Off, "No folder is set to scan"));
        }
        let (next, last) = self.cross_seed_scan_schedule(now, clock)?;
        let next_pass = self.passes.get("cross_seed").map(|pass| pass.next_at);
        let mut task = task.every(interval).last(last.unwrap_or(0), Some("ok"));
        task.next_run_at = next.or(next_pass.filter(|&at| at > 0));
        Ok(task)
    }

    /// Wanted titles are searched again one at a time, each once per
    /// interval, the one due first first.
    fn wanted_task(&self, config: &Config, now: u64) -> Result<Task> {
        let task = Task::new("wanted", "Wanted titles").every(config.wanted.interval_secs);
        if !config.downloads_enabled {
            return Ok(task.hold(
                State::Off,
                "Downloads are off, so no wanted title is searched",
            ));
        }
        let pass = self.passes.get("wanted");
        let wake = pass.map(|pass| pass.next_at).filter(|&at| at > 0);
        let task = task.passes(pass, None);
        if self.network_waiting() {
            return Ok(task.hold(State::Waiting, "Waiting for the VPN to connect"));
        }
        // A store that a long operation holds: the pass looks at its turn.
        let Some(first) = try_lock(&self.store)?.map(|mut store| store.wanted_next()) else {
            return Ok(task);
        };
        let mut task = task;
        match first? {
            Some(first) => task.next_run_at = item_next(false, Some(first), wake, now),
            None => task = task.hold(State::Idle, "No title is wanted"),
        }
        Ok(task)
    }

    /// Each followed series has its episode list read again every hour.
    fn series_task(&self, config: &Config, now: u64) -> Result<Task> {
        let task = Task::new("series", "Followed series").every(crate::series::REFRESH_SECS);
        if !config.catalog.enabled {
            return Ok(task.hold(State::Off, "Episode lists come from TMDB, which is off"));
        }
        let failed = lock(&self.last_series_error)?.is_some();
        let pass = self.passes.get("series");
        let wake = pass.map(|pass| pass.next_at).filter(|&at| at > 0);
        let mut task = task.passes(pass, None);
        if task.last_outcome.is_some() && failed {
            task.last_outcome = Some("failed".into());
        }
        let Some(read) = try_lock(&self.series_store)?.map(|mut series| series.schedule(now))
        else {
            return Ok(task);
        };
        let (due, first, last) = read?;
        if task.last_run_at.is_none() {
            task = task.last(last.unwrap_or(0), Some("ok"));
        }
        task.next_run_at = item_next(due > 0, first, wake, now);
        if task.next_run_at.is_none() && task.state != State::Running {
            task = task.hold(State::Idle, "No series is followed");
        }
        Ok(task)
    }

    /// Each title of the library is searched for a better version once per
    /// interval, a few at each pass.
    fn library_task(&self, config: &Config, now: u64) -> Result<Task> {
        let interval = config.monitoring.interval_secs;
        let task = Task::new("library", "Library upgrades").every(interval);
        if let Some(reason) = library_upgrades_off(config) {
            return Ok(task.hold(State::Off, reason));
        }
        let failed = lock(&self.last_upgrade_error)?.is_some();
        let pass = self.passes.get("library");
        let wake = pass.map(|pass| pass.next_at).filter(|&at| at > 0);
        let mut task = task.passes(pass, None);
        if task.last_outcome.is_some() && failed {
            task.last_outcome = Some("failed".into());
        }
        let Some(read) =
            try_lock(&self.store)?.map(|mut store| store.library_schedule(now, interval))
        else {
            return Ok(task);
        };
        let (due, first, last) = read?;
        if task.last_run_at.is_none() {
            task = task.last(last.unwrap_or(0), Some("ok"));
        }
        task.next_run_at = item_next(due, first, wake, now);
        if task.next_run_at.is_none() && task.state != State::Running {
            task = task.hold(
                State::Idle,
                "Nothing in the library is checked for upgrades",
            );
        }
        Ok(task)
    }

    /// The Plex watchlist and each requester's list, read every minute.
    fn watchlists_task(&self, config: &Config) -> Result<Task> {
        let task = Task::new("watchlists", "Watchlists").every(PAUSE.as_secs());
        if !config.plex.enabled && config.requesters.accounts.is_empty() {
            return Ok(task.hold(State::Off, "No Plex account or requester is connected"));
        }
        let synced = self.last_sync_at.load(Ordering::Acquire);
        let failed = lock(&self.last_sync_error)?.is_some();
        let mut task = task
            .last(synced, Some("ok"))
            .passes(self.passes.get("watchlists"), None);
        if failed && task.last_outcome.is_some() {
            task.last_outcome = Some("failed".into());
        }
        Ok(task)
    }

    /// The native client keeps its transfers going.
    fn transfers_task(&self) -> Task {
        let task = Task::new("transfers", "Transfers").continuous();
        match self.native_client() {
            Ok(_) => task,
            Err(reason) if self.client_phase().0 == "off" => task.hold(State::Off, reason),
            Err(reason) => task.hold(State::Waiting, reason),
        }
    }

    /// Each IRC channel stays connected, and reconnects after a pause.
    fn irc_task(&self, config: &Config) -> Task {
        let task = Task::new("irc", "IRC connections").continuous();
        let sources = self.irc_schedule(config);
        if sources.is_empty() {
            return task.hold(State::Off, "No IRC channel is set up");
        }
        combine(task, sources, "Every IRC channel is off")
    }

    /// The season folders of the library are looked through every few hours.
    fn season_folders_task(&self) -> Task {
        let every = crate::library::SEASON_PASS_EVERY.as_secs();
        Task::new("season_folders", "Season folders")
            .every(every)
            .passes(self.passes.get("season_folders"), None)
    }

    /// The daily check for a new release of Mynou.
    fn update_task(&self, config: &Config, now: u64, clock: Instant) -> Task {
        let task = Task::new("update", "Update check").every(UPDATE_EVERY);
        if !config.updates_automatic {
            return task.hold(State::Off, "Automatic updates are off");
        }
        if self.passes.get("update").is_none() {
            let reason = crate::update::executable().err();
            return task.hold(
                State::Off,
                reason.unwrap_or_else(|| "Not checked here".into()),
            );
        }
        let check = crate::update::schedule();
        let mut task = task.last(
            check.checked_at.unwrap_or(0),
            Some(if check.failed { "failed" } else { "ok" }),
        );
        task.next_run_at = check.next.map(|at| unix(at, clock, now));
        if check.running {
            task.state = State::Running;
        }
        task
    }
}

/// Why cross-seed discovery does not run, if it does not.
fn cross_seed_off(config: &Config) -> Option<&'static str> {
    if !config.downloads_enabled {
        Some("Downloads are off")
    } else if !config.downloads.seed {
        Some("Seeding is off, so no cross-seed is looked for")
    } else if !config
        .sources
        .iter()
        .any(|source| source.options.cross_seed.enabled)
    {
        Some("No indexer looks for cross-seeds")
    } else {
        None
    }
}
