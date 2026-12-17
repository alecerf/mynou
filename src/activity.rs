//! Activity: who or what asked for each request, what holds a request back,
//! what is on its way, what arrived, and the story of one title.
//!
//! A job records its origin when it is created. A job recorded before origins
//! were gets one read from its provenance, marked as derived when that is a
//! guess. Each job also keeps a short story, written in the transaction of the
//! change it tells: requested, searched, grabbed, downloading, downloaded,
//! imported, failed, retried, cancelled. Repeated searches and failures fold
//! into one step with a count, so the story stays bounded.
use crate::{
    Result,
    integrations::{report_integer, report_text},
    json::{self, Value},
    store::{Event, JOB_STATES, Job, RecordedRelease, Request},
    wanted::Unfulfilled,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;

/// Who or what asks for a request.
pub const ORIGINS: [&str; 9] = [
    "manual",
    "watchlist",
    "series",
    "irc",
    "feed",
    "upgrade",
    "replacement",
    "pack",
    "import",
];

/// The lists of the activity page.
pub const VIEWS: [&str; 4] = ["attention", "progress", "arrived", "all"];

/// Why a request needs attention, in the order the page shows them, then
/// where a request on its way is, then what arrived.
pub const GROUPS: [&str; 18] = [
    "import_failed",
    "download_failed",
    "grab_failed",
    "failed",
    "unreachable",
    "all_refused",
    "no_release",
    "disk",
    "retrying",
    "not_released",
    "upgrade_failed",
    "downloading",
    "importing",
    "processing",
    "queued",
    "scanning",
    "staged",
    "imported",
];

/// The steps of a story.
pub const STEPS: [&str; 13] = [
    "requested",
    "adopted",
    "searched",
    "waiting",
    "grabbed",
    "downloading",
    "downloaded",
    "imported",
    "available",
    "failed",
    "retried",
    "cancelled",
    "excluded",
];

/// The history message of a release an operator chose.
pub const MANUAL_RELEASE: &str = "release chosen manually";
/// The history message of a release a feed routed to a wanted request.
pub const FEED_RELEASE: &str = "release routed from a feed";
/// The history message of an episode searched now because a feed offers a
/// pack of its season.
pub const FEED_PACK: &str = "season pack seen in a feed";
/// The history message of a request that takes its file of a season pack.
pub const PACK_RELEASE: &str = "season pack chosen";
const IRC_RELEASE: &str = "verified IRC candidate routed";
const RETRIED: &str = "request retried";
const EXCLUDED: &str = "request excluded";

/// Steps a story keeps; the first, how the request began, always stays.
pub const MAX_STEPS: usize = 32;
/// Refusal reasons a search summary keeps, most frequent first.
pub const MAX_REFUSALS: usize = 5;
/// Distinct refusal reasons one search tallies; the rest count as one.
pub const MAX_TALLY: usize = 32;
/// The reason the refusals beyond [`MAX_TALLY`] are counted under.
pub const OTHER_REASONS: &str = "Other reasons";
/// How long an imported title stays in the recent arrivals.
pub const ARRIVED_SECS: u64 = 30 * 86_400;
pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 500;

const MAX_DETAIL: usize = 128;
const MAX_NOTE: usize = 512;
const MAX_REASON: usize = 256;

/// `text` without control characters, cut to `limit` bytes at a character
/// boundary.
fn bounded(text: &str, limit: usize) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    let end = clean.floor_char_boundary(limit);
    clean[..end].to_owned()
}

fn valid_text(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && !text.chars().any(char::is_control)
}

fn time(at: u64) -> Value {
    // Timestamps are decimal strings, like every stored job time.
    Value::String(at.to_string())
}

fn read_time(value: Option<&Value>) -> Option<u64> {
    let text = value?.as_str()?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn optional_text(value: &Value, name: &str, limit: usize) -> Option<Option<String>> {
    match value.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) if valid_text(text, limit) => Some(Some(text.clone())),
        Some(_) => None,
    }
}

fn optional_count(value: &Value, name: &str) -> Option<Option<u64>> {
    match value.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(other) => other.as_u64().map(Some),
    }
}

/// Who or what asked for a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    /// One of [`ORIGINS`].
    pub kind: String,
    /// The source the origin names, such as an IRC source or the indexer of
    /// a feed.
    pub detail: Option<String>,
}

impl Origin {
    pub fn new(kind: &str) -> Self {
        Self {
            kind: kind.to_owned(),
            detail: None,
        }
    }

    pub fn from_source(kind: &str, source: &str) -> Self {
        let detail = bounded(source, MAX_DETAIL);
        Self {
            kind: kind.to_owned(),
            detail: (!detail.is_empty()).then_some(detail),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = Value::object();
        value.insert("kind", self.kind.clone());
        if let Some(detail) = &self.detail {
            value.insert("detail", detail.clone());
        }
        value
    }

    /// A stored origin, or `None` when it is not one this version knows: the
    /// job's origin is then derived again rather than the job refused.
    pub fn from_json(value: &Value) -> Option<Self> {
        let kind = value.get("kind")?.as_str()?;
        if !ORIGINS.contains(&kind) {
            return None;
        }
        let detail = match value.get("detail") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if valid_text(text, MAX_DETAIL) => Some(text.clone()),
            Some(_) => return None,
        };
        Some(Self {
            kind: kind.to_owned(),
            detail,
        })
    }
}

/// The origin of the requests a demand of a requester creates: an IRC
/// request rule when only such rules ask for it, else a watchlist.
pub(crate) fn demand_origin<'a>(origins: impl IntoIterator<Item = &'a String>) -> Origin {
    let mut sources = BTreeSet::new();
    let mut watchlist = false;
    for origin in origins {
        match origin.strip_prefix("irc:") {
            // `irc:<source>:<rule>`: the source names where it came from.
            Some(rest) => {
                sources.insert(rest.rsplit_once(':').map_or(rest, |(source, _)| source));
            }
            None => watchlist = true,
        }
    }
    match sources.first() {
        Some(source) if !watchlist => Origin::from_source("irc", source),
        _ => Origin::new("watchlist"),
    }
}

/// A job's origin and whether it is a guess: the origin recorded when it
/// was created, or for an older job the one its provenance tells. An
/// upgrade, a replacement, an episode of a pack and an adopted file are
/// certain; a watchlist, a followed series or a manual request is a guess.
pub fn origin_of(job: &Job) -> (Origin, bool) {
    if let Some(origin) = &job.origin {
        return (origin.clone(), false);
    }
    let certain = if job.replacement {
        Some("replacement")
    } else if job.upgrade_parent.is_some() || job.shared_upgrade.is_some() {
        Some("upgrade")
    } else if job.shared_file.is_some()
        // Without the pack's own link, the request was there before the pack.
        || (job.request.source_url.is_some()
            && (job.pack_file.is_some() || job.pack_origin.is_some()))
    {
        Some("pack")
    } else if job.request.source_path.is_some() {
        Some("import")
    } else {
        None
    };
    if let Some(kind) = certain {
        return (Origin::new(kind), false);
    }
    let origin = if job.requester.is_some() {
        Origin::new("watchlist")
    } else if let Some(irc) = &job.irc_origin {
        Origin::from_source("irc", &irc.source_id)
    } else if job.request.kind == "episode" {
        Origin::new("series")
    } else {
        Origin::new("manual")
    };
    (origin, true)
}

/// What the last automatic search of a request found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchSummary {
    pub at: u64,
    /// Releases the indexers offered.
    pub found: u64,
    /// Releases the profile accepted.
    pub accepted: u64,
    /// Indexers asked, and those that answered.
    pub indexers: u64,
    pub answered: u64,
    /// Why the others were refused: the most frequent reasons, with how many
    /// releases each refused, most frequent first.
    pub refusals: Vec<(String, u64)>,
}

impl SearchSummary {
    /// `counts` are the releases found and accepted, and the indexers asked
    /// and answering.
    pub fn tallied(at: u64, counts: [u64; 4], refusals: &BTreeMap<String, u64>) -> Self {
        let [found, accepted, indexers, answered] = counts;
        let mut ranked: Vec<_> = refusals.iter().collect();
        ranked.sort_by_key(|(reason, count)| (Reverse(**count), *reason));
        Self {
            at,
            found,
            accepted,
            indexers,
            answered,
            refusals: ranked
                .into_iter()
                .take(MAX_REFUSALS)
                .map(|(reason, count)| (bounded(reason, MAX_REASON), *count))
                .filter(|(reason, _)| !reason.is_empty())
                .collect(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = Value::object();
        value.insert("at", time(self.at));
        value.insert("found", report_integer(self.found));
        value.insert("accepted", report_integer(self.accepted));
        value.insert("indexers", report_integer(self.indexers));
        value.insert("answered", report_integer(self.answered));
        let mut refusals = Vec::new();
        for (reason, count) in &self.refusals {
            let mut entry = Value::object();
            entry.insert("reason", reason.clone());
            entry.insert("count", report_integer(*count));
            refusals.push(entry);
        }
        value.insert("refusals", Value::Array(refusals));
        value
    }

    /// A stored summary, or `None` when it cannot be read: it is only shown,
    /// so a damaged one is dropped rather than the job refused.
    pub fn from_json(value: &Value) -> Option<Self> {
        let count = |name: &str| value.get(name).and_then(Value::as_u64);
        let listed = value.get("refusals")?.as_array()?;
        let mut refusals = Vec::new();
        for entry in listed.iter().take(MAX_REFUSALS) {
            let reason = entry.get("reason")?.as_str()?;
            if !valid_text(reason, MAX_REASON) {
                return None;
            }
            refusals.push((reason.to_owned(), entry.get("count")?.as_u64()?));
        }
        Some(Self {
            at: read_time(value.get("at"))?,
            found: count("found")?,
            accepted: count("accepted")?,
            indexers: count("indexers")?,
            answered: count("answered")?,
            refusals,
        })
    }
}

/// Counts the reasons a release was refused for.
pub fn tally(refusals: &mut BTreeMap<String, u64>, reasons: &[String]) {
    for reason in reasons {
        if let Some(count) = refusals.get_mut(reason) {
            *count = count.saturating_add(1);
        } else if refusals.len() < MAX_TALLY {
            refusals.insert(reason.clone(), 1);
        } else {
            let other = refusals.entry(OTHER_REASONS.to_owned()).or_insert(0);
            *other = other.saturating_add(1);
        }
    }
}

/// One step of a request's story.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// One of [`STEPS`].
    pub step: String,
    /// When it happened; the last time for a folded step.
    pub at: u64,
    /// When the first of the folded steps happened.
    pub since: u64,
    pub count: u64,
    /// The release, or the error, the step is about.
    pub note: Option<String>,
    /// How a release was found (`search`, `feed`, `irc`, `manual`), or for
    /// the first step the request's origin.
    pub via: Option<String>,
    /// The indexer source a grabbed release came from.
    pub source: Option<String>,
    /// For a search: releases found, and accepted.
    pub found: Option<u64>,
    pub accepted: Option<u64>,
}

impl Step {
    pub fn new(step: &str, at: u64) -> Self {
        Self {
            step: step.to_owned(),
            at,
            since: at,
            count: 1,
            note: None,
            via: None,
            source: None,
            found: None,
            accepted: None,
        }
    }

    /// A step about a release or an error.
    fn noted(step: &str, at: u64, note: Option<&str>) -> Self {
        let mut noted = Self::new(step, at);
        noted.note = note
            .map(|note| bounded(note, MAX_NOTE))
            .filter(|note| !note.is_empty());
        noted
    }

    pub fn to_json(&self) -> Value {
        let mut value = Value::object();
        value.insert("step", self.step.clone());
        value.insert("at", time(self.at));
        if self.since != self.at {
            value.insert("since", time(self.since));
        }
        if self.count > 1 {
            value.insert("count", report_integer(self.count));
        }
        for (name, text) in [
            ("note", &self.note),
            ("via", &self.via),
            ("source", &self.source),
        ] {
            if let Some(text) = text {
                value.insert(name, text.clone());
            }
        }
        for (name, count) in [("found", self.found), ("accepted", self.accepted)] {
            if let Some(count) = count {
                value.insert(name, report_integer(count));
            }
        }
        value
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let step = value.get("step")?.as_str()?;
        if !STEPS.contains(&step) {
            return None;
        }
        let at = read_time(value.get("at"))?;
        Some(Self {
            step: step.to_owned(),
            at,
            since: match value.get("since") {
                None => at,
                since => read_time(since)?,
            },
            count: optional_count(value, "count")?.unwrap_or(1).max(1),
            note: optional_text(value, "note", MAX_NOTE)?,
            via: optional_text(value, "via", MAX_DETAIL)?,
            source: optional_text(value, "source", MAX_DETAIL)?,
            found: optional_count(value, "found")?,
            accepted: optional_count(value, "accepted")?,
        })
    }
}

/// Steps that fold into the previous one when they repeat it.
const FOLDED: [&str; 4] = ["searched", "waiting", "failed", "retried"];

/// Adds `step` to a story: a repeated search or failure folds into the last
/// step, and past [`MAX_STEPS`] the oldest step after the first gives way.
pub fn extend(story: &mut Vec<Step>, step: Step) {
    if let Some(last) = story.last_mut()
        && last.step == step.step
        && last.note == step.note
        && FOLDED.contains(&step.step.as_str())
    {
        last.count = last.count.saturating_add(step.count);
        last.at = last.at.max(step.at);
        if step.found.is_some() {
            last.found = step.found;
            last.accepted = step.accepted;
        }
        return;
    }
    if story.len() >= MAX_STEPS {
        story.remove(1.min(story.len() - 1));
    }
    story.push(step);
}

pub fn encode_story(story: &[Step]) -> Vec<u8> {
    let steps = story.iter().map(Step::to_json).collect();
    json::stringify(&Value::Array(steps)).into_bytes()
}

/// A stored story. It is only shown, so what cannot be read is left out
/// rather than failing the read.
pub fn decode_story(bytes: &[u8]) -> Vec<Step> {
    let parsed = std::str::from_utf8(bytes).map(json::parse);
    let Ok(Ok(Value::Array(steps))) = parsed else {
        return Vec::new();
    };
    steps
        .iter()
        .filter_map(Step::from_json)
        .take(MAX_STEPS)
        .collect()
}

/// How the release of a grabbed step was found.
fn found_via(previous: Option<&Job>, job: &Job, message: &str) -> &'static str {
    if message == MANUAL_RELEASE {
        "manual"
    } else if message == FEED_RELEASE {
        "feed"
    } else if message == IRC_RELEASE
        || (job.irc_origin.is_some() && previous.is_none_or(|p| p.irc_origin.is_none()))
    {
        "irc"
    } else {
        "search"
    }
}

fn grabbed(previous: Option<&Job>, job: &Job, message: &str) -> Option<Step> {
    let release = job.release.as_ref()?;
    let mut step = Step::noted("grabbed", job.updated_at, Some(release.title.as_str()));
    let via = match previous {
        Some(_) => found_via(previous, job, message),
        // A request created with its release.
        None => match origin_of(job).0.kind.as_str() {
            "manual" => "manual",
            "feed" => "feed",
            "irc" => "irc",
            _ if message == MANUAL_RELEASE => "manual",
            _ => "search",
        },
    };
    step.via = Some(via.to_owned());
    step.source = release
        .source_id
        .as_deref()
        .map(|source| bounded(source, MAX_DETAIL));
    if via == "search"
        && let Some(search) = &job.search
        && previous.is_none_or(|p| p.search.as_ref() != Some(search))
    {
        step.found = Some(search.found);
        step.accepted = Some(search.accepted);
    }
    Some(step)
}

/// The step a job's move to `state` tells, if any.
fn state_step(job: &Job, state: &str, message: &str) -> Option<&'static str> {
    Some(match state {
        "wanted" if !crate::wanted::available(job, job.updated_at) => "waiting",
        "wanted" => "searched",
        "downloading" => "downloading",
        "importing" => "downloaded",
        "ready" if job.imports.is_empty() => "available",
        "ready" => "imported",
        "failed" => "failed",
        "cancelled" if message == EXCLUDED => "excluded",
        "cancelled" => "cancelled",
        "queued" if message == RETRIED => "retried",
        _ => return None,
    })
}

/// The steps one change of a job tells: none for most changes, such as a
/// lease taken or renewed.
pub fn milestones(previous: Option<&Job>, job: &Job, message: &str) -> Vec<Step> {
    let mut steps = Vec::new();
    let Some(before) = previous else {
        let (origin, _) = origin_of(job);
        let first = if job.state == "ready" {
            "adopted"
        } else {
            "requested"
        };
        let mut step = Step::new(first, job.created_at);
        step.via = Some(origin.kind);
        steps.push(step);
        if job.state != "ready"
            && let Some(step) = grabbed(None, job, message)
        {
            steps.push(step);
        }
        return steps;
    };
    if job.release.is_some()
        && job.release != before.release
        && let Some(step) = grabbed(previous, job, message)
    {
        steps.push(step);
    }
    if before.state != job.state
        && let Some(name) = state_step(job, &job.state, message)
    {
        let note = match name {
            "imported" => job.release.as_ref().map(|release| release.title.as_str()),
            "searched" | "failed" | "cancelled" | "excluded" => job.last_error.as_deref(),
            _ => None,
        };
        let mut step = Step::noted(name, job.updated_at, note);
        if name == "searched"
            && let Some(search) = &job.search
            && before.search.as_ref() != Some(search)
        {
            step.found = Some(search.found);
            step.accepted = Some(search.accepted);
        }
        steps.push(step);
    }
    steps
}

/// The story of a job recorded before stories were, read from its history:
/// its creation, then each change of state the retained history holds.
pub fn derived_story(job: &Job, events: &[Event]) -> Vec<Step> {
    let mut story = Vec::new();
    let (origin, _) = origin_of(job);
    let adopted = events.first().is_some_and(|event| event.state == "ready");
    let first = if adopted { "adopted" } else { "requested" };
    let mut first = Step::new(first, job.created_at);
    first.via = Some(origin.kind);
    extend(&mut story, first);
    let mut state: Option<&str> = None;
    for event in events {
        let changed = state.is_some_and(|state| state != event.state);
        if changed && let Some(name) = state_step(job, &event.state, &event.message) {
            let note = match name {
                "imported" => job.release.as_ref().map(|release| release.title.as_str()),
                "searched" | "failed" | "cancelled" | "excluded" => Some(event.message.as_str()),
                _ => None,
            };
            extend(&mut story, Step::noted(name, event.at, note));
        }
        state = Some(event.state.as_str());
    }
    story
}

/// Where a request is, for the activity lists: its list and group. A ready
/// request that was already in the library and a cancelled one are in no
/// list but the history.
pub fn classify(job: &Job, now: u64) -> (&'static str, &'static str) {
    let error = job.last_error.as_deref().unwrap_or_default();
    let unreachable = crate::wanted::unfulfilled(error) == Some(Unfulfilled::Unreachable);
    let refused = matches!(&job.search, Some(s) if s.found > 0 && s.accepted == 0);
    let downloaded = !job.files.is_empty() || !job.imports.is_empty();
    let attention = |group| ("attention", group);
    match job.state.as_str() {
        "wanted" if !crate::wanted::available(job, now) => attention("not_released"),
        "wanted" if unreachable => attention("unreachable"),
        "wanted" if refused => attention("all_refused"),
        "wanted" => attention("no_release"),
        "failed" if job.upgrade_parent.is_some() => attention("upgrade_failed"),
        "failed" if job.next_attempt_at > 0 => attention("retrying"),
        "failed" if downloaded => attention("import_failed"),
        "failed" if job.download_id.is_some() => attention("download_failed"),
        "failed" if job.acquisition_url.is_some() => attention("grab_failed"),
        "failed" => attention("failed"),
        "queued" if crate::disk::waits(error) => attention("disk"),
        "ready" if job.imports.is_empty() => ("", "available"),
        "ready" => ("arrived", "imported"),
        "cancelled" => ("", "cancelled"),
        "queued" => ("progress", "queued"),
        "downloading" => ("progress", "downloading"),
        "importing" => ("progress", "importing"),
        "scanning" => ("progress", "scanning"),
        "staged" => ("progress", "staged"),
        _ => ("progress", "processing"),
    }
}

/// What the activity page needs of one job, kept for every job between two
/// reads of the store.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: String,
    pub media: String,
    /// The request without its source path or URL.
    pub request: Request,
    pub state: String,
    pub view: &'static str,
    pub group: &'static str,
    pub origin: Origin,
    pub derived: bool,
    pub requester: Option<String>,
    /// The profile its requester's account gave it.
    pub profile: Option<String>,
    /// An adopted file, or a bookkeeping step of a shared file: shown only
    /// when asked for.
    pub internal: bool,
    pub created_at: u64,
    pub updated_at: u64,
    /// When an imported title arrived; 0 for others.
    pub arrived_at: u64,
    pub next_attempt_at: u64,
    pub searched_at: u64,
    /// When a film that is not out yet can be found; 0 when nothing holds
    /// it back.
    pub available_at: u64,
    /// A film's dates as TMDB told them, out or not.
    pub availability: Option<crate::wanted::Availability>,
    pub attempts: u32,
    pub progress: f64,
    pub last_error: Option<String>,
    pub release: Option<RecordedRelease>,
    pub parent: Option<String>,
    pub replacement: bool,
    /// The release of the version an upgrade replaces.
    pub previous: Option<RecordedRelease>,
    pub search: Option<SearchSummary>,
    pub download_id: Option<String>,
}

impl Row {
    pub fn new(job: &Job, now: u64) -> Self {
        let (view, group) = classify(job, now);
        let (origin, derived) = origin_of(job);
        let mut request = job.request.clone();
        request.source_path = None;
        request.source_url = None;
        let internal = origin.kind == "import" || job.state == "staged";
        Self {
            id: job.id.clone(),
            media: job.request.media_key(),
            request,
            state: job.state.clone(),
            view,
            group,
            internal,
            requester: job.requester.as_ref().map(|p| p.account_id.clone()),
            profile: job
                .requester
                .as_ref()
                .map(|p| p.capture.profile_name.clone()),
            created_at: job.created_at,
            updated_at: job.updated_at,
            // A file adopted into the library arrived when it was adopted;
            // the time of any other import is read from its story.
            arrived_at: if view != "arrived" {
                0
            } else if origin.kind == "import" {
                job.created_at
            } else {
                job.updated_at
            },
            origin,
            derived,
            next_attempt_at: job.next_attempt_at,
            searched_at: job.searched_at,
            available_at: job
                .availability
                .as_ref()
                .map_or(0, |a| if a.at > now { a.at } else { 0 }),
            availability: job.availability.clone(),
            attempts: job.attempts,
            progress: job.progress,
            last_error: job.last_error.as_deref().map(|e| bounded(e, MAX_NOTE)),
            release: job.release.clone(),
            parent: job.upgrade_parent.clone(),
            replacement: job.replacement,
            previous: None,
            search: job.search.clone(),
            download_id: job.download_id.clone(),
        }
    }

    /// The time a list orders and filters by: arrival for arrivals, the last
    /// change for what is pending, the request for the history.
    pub fn time(&self, view: &str) -> u64 {
        match view {
            "arrived" => self.arrived_at,
            "attention" | "progress" => self.updated_at,
            _ => self.created_at,
        }
    }

    fn matches(&self, needle: &str) -> bool {
        [
            Some(self.request.title.as_str()),
            self.release.as_ref().map(|release| release.title.as_str()),
            Some(self.id.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|text| text.to_lowercase().contains(needle))
    }
}

/// Display names: requester accounts by ID, with whether the account is the
/// owner's, and indexers by source ID.
#[derive(Clone, Debug, Default)]
pub struct Names {
    pub requesters: BTreeMap<String, (String, bool)>,
    pub indexers: BTreeMap<String, String>,
}

impl Names {
    fn requester(&self, id: &str) -> Value {
        let mut value = Value::object();
        value.insert("id", id);
        match self.requesters.get(id) {
            Some((name, owner)) => {
                value.insert("name", report_text(name, 128));
                value.insert("owner", *owner);
            }
            None => {
                value.insert("name", Value::Null);
                value.insert("owner", false);
            }
        }
        value
    }

    fn indexer(&self, source: &str) -> Value {
        self.indexers
            .get(source)
            .map_or(Value::Null, |name| Value::String(report_text(name, 128)))
    }

    fn origin(&self, origin: &Origin, derived: bool) -> Value {
        let mut value = origin.to_json();
        value.insert("derived", derived);
        if let Some(detail) = &origin.detail {
            let name = match origin.kind.as_str() {
                "feed" => self.indexer(detail),
                _ => Value::String(detail.clone()),
            };
            value.insert("name", name);
        }
        value
    }

    fn release(&self, release: &RecordedRelease) -> Value {
        let mut value = Value::object();
        value.insert("title", report_text(&release.title, 2_048));
        value.insert("profile", release.profile.clone());
        value.insert(
            "size_bytes",
            release.size_bytes.map_or(Value::Null, report_integer),
        );
        if let Some(source) = &release.source_id {
            value.insert("source_id", source.clone());
            value.insert("indexer", self.indexer(source));
        }
        value
    }
}

fn request_json(request: &Request) -> Value {
    let mut value = Value::object();
    value.insert("kind", request.kind.clone());
    value.insert("title", request.title.clone());
    value.insert("year", request.year);
    value.insert("season", request.season);
    value.insert("episode", request.episode);
    value.insert(
        "tmdb_id",
        request.tmdb_id.map_or(Value::Null, report_integer),
    );
    value
}

fn item(row: &Row, names: &Names) -> Value {
    let mut value = Value::object();
    value.insert("id", row.id.clone());
    value.insert("state", row.state.clone());
    value.insert("view", row.view);
    value.insert("group", row.group);
    value.insert("progress", Value::Number(row.progress));
    value.insert("attempts", row.attempts);
    value.insert("request", request_json(&row.request));
    value.insert("origin", names.origin(&row.origin, row.derived));
    value.insert("internal", row.internal);
    if let Some(id) = &row.requester {
        value.insert("requester", names.requester(id));
    }
    if let Some(release) = &row.release {
        value.insert("release", names.release(release));
    }
    if let Some(previous) = &row.previous {
        value.insert("previous", names.release(previous));
    }
    if let Some(parent) = &row.parent {
        value.insert("upgrade_parent", parent.clone());
        value.insert("replacement", row.replacement);
    }
    if let Some(search) = &row.search {
        value.insert("search", search.to_json());
    }
    if let Some(error) = &row.last_error {
        value.insert("last_error", error.clone());
    }
    if let Some(id) = &row.download_id {
        value.insert("download_id", id.clone());
    }
    value.insert("created_at", time(row.created_at));
    value.insert("updated_at", time(row.updated_at));
    for (name, at) in [
        ("next_attempt_at", row.next_attempt_at),
        ("searched_at", row.searched_at),
        ("arrived_at", row.arrived_at),
    ] {
        if at != 0 {
            value.insert(name, time(at));
        }
    }
    if row.available_at != 0 {
        let mut availability = Value::object();
        availability.insert("at", time(row.available_at));
        value.insert("availability", availability);
    }
    value
}

/// The query of `GET /api/activity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub view: String,
    pub group: Option<String>,
    pub origin: Option<String>,
    pub requester: Option<String>,
    pub kind: Option<String>,
    pub state: Option<String>,
    pub since: Option<u64>,
    pub until: Option<u64>,
    /// Lowercase text matched against the title, the release and the ID.
    pub text: Option<String>,
    pub internal: bool,
    pub limit: usize,
    pub offset: usize,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            view: "attention".into(),
            group: None,
            origin: None,
            requester: None,
            kind: None,
            state: None,
            since: None,
            until: None,
            text: None,
            internal: false,
            limit: DEFAULT_LIMIT,
            offset: 0,
        }
    }
}

fn one_of(value: &str, options: &[&str], name: &str) -> Result<String> {
    if options.contains(&value) {
        Ok(value.to_owned())
    } else {
        Err(format!("Unknown {name}; use one of {}", options.join(", ")))
    }
}

fn whole(value: &str, name: &str) -> Result<u64> {
    if value.is_empty() || value.len() > 16 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{name} must be a whole number"));
    }
    value
        .parse()
        .map_err(|_| format!("{name} must be a whole number"))
}

fn within(value: &str, name: &str, range: std::ops::RangeInclusive<usize>) -> Result<usize> {
    usize::try_from(whole(value, name)?)
        .ok()
        .filter(|n| range.contains(n))
        .ok_or_else(|| format!("{name} must be {} to {}", range.start(), range.end()))
}

/// A requester account ID as the requesters store writes them.
fn valid_account(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'@'))
}

fn search_text(value: &str) -> Result<Option<String>> {
    let decoded = crate::torrent::url_decode(value)
        .map_err(|_| "Search text must be percent-encoded UTF-8")?;
    if decoded.chars().any(char::is_control) {
        return Err("Search text must not contain control characters".into());
    }
    let trimmed = decoded.trim();
    if trimmed.chars().count() > 128 {
        return Err("Search text must be at most 128 characters".into());
    }
    Ok((!trimmed.is_empty()).then(|| trimmed.to_lowercase()))
}

impl Query {
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 2048 {
            return Err("Activity query is too large".into());
        }
        let mut query = Self::default();
        let mut seen = BTreeSet::new();
        for pair in text.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').ok_or("Invalid activity query")?;
            if !seen.insert(name) {
                return Err(format!("Duplicate activity query field: {name}"));
            }
            match name {
                "view" => query.view = one_of(value, &VIEWS, "view")?,
                "group" => query.group = Some(one_of(value, &GROUPS, "group")?),
                "origin" => query.origin = Some(one_of(value, &ORIGINS, "origin")?),
                "requester" => {
                    if !valid_account(value) {
                        return Err("Unknown requester: use the ID of an account".into());
                    }
                    query.requester = Some(value.to_owned());
                }
                "kind" => query.kind = Some(one_of(value, &["movie", "episode"], "kind")?),
                "state" => query.state = Some(one_of(value, &JOB_STATES, "job state")?),
                "since" => query.since = Some(whole(value, "since")?),
                "until" => query.until = Some(whole(value, "until")?),
                "q" => query.text = search_text(value)?,
                "internal" => {
                    query.internal = match value {
                        "0" => false,
                        "1" => true,
                        _ => return Err("internal must be 0 or 1".into()),
                    }
                }
                "limit" => query.limit = within(value, "limit", 1..=MAX_LIMIT)?,
                "offset" => query.offset = within(value, "offset", 0..=1_000_000)?,
                _ => return Err(format!("Unknown activity query field: {name}")),
            }
        }
        if query
            .since
            .zip(query.until)
            .is_some_and(|(since, until)| since > until)
        {
            return Err("since must not come after until".into());
        }
        Ok(query)
    }

    fn period(&self, at: u64) -> bool {
        self.since.is_none_or(|since| at >= since) && self.until.is_none_or(|until| at <= until)
    }

    /// Whether a row passes the filters other than the list, the group and
    /// the state; `origin` says whether the origin filter applies.
    fn admits(&self, row: &Row, origin: bool) -> bool {
        (self.internal || !row.internal)
            && (!origin || self.origin.as_deref().is_none_or(|o| o == row.origin.kind))
            && self
                .requester
                .as_deref()
                .is_none_or(|id| row.requester.as_deref() == Some(id))
            && self.kind.as_deref().is_none_or(|k| k == row.request.kind)
            && self.text.as_deref().is_none_or(|text| row.matches(text))
    }

    fn shows(&self, row: &Row) -> bool {
        (self.view == "all" || row.view == self.view)
            && self.period(row.time(&self.view))
            && self.state.as_deref().is_none_or(|s| s == row.state)
    }
}

fn rank(group: &str) -> usize {
    GROUPS
        .iter()
        .position(|known| *known == group)
        .unwrap_or(GROUPS.len())
}

/// What became of a requester's titles, by their most advanced request.
const OUTCOMES: [&str; 4] = ["ready", "pending", "failed", "cancelled"];

fn facet(found: &BTreeMap<&str, u64>, order: &[&str], field: &str) -> Value {
    let mut entries = Vec::new();
    for name in order {
        if let Some(count) = found.get(*name) {
            let mut entry = Value::object();
            entry.insert(field, *name);
            entry.insert("count", report_integer(*count));
            entries.push(entry);
        }
    }
    Value::Array(entries)
}

/// What became of the films and episodes each requester asked for, and of
/// the owner's own requests: requested, ready, pending, failed, cancelled.
/// A title counts once, by the most advanced of its requests.
fn requesters(rows: &[Row], query: &Query, names: &Names) -> (Value, Value) {
    let kind = query.kind.as_deref();
    let mut best: BTreeMap<(Option<&str>, &str), usize> = BTreeMap::new();
    for row in rows {
        if row.internal
            || matches!(row.origin.kind.as_str(), "upgrade" | "replacement")
            || kind.is_some_and(|k| k != row.request.kind)
            || !query.period(row.created_at)
        {
            continue;
        }
        let who = match &row.requester {
            Some(id) => Some(id.as_str()),
            None if row.origin.kind == "manual" => None,
            None => continue,
        };
        let category = match row.state.as_str() {
            "ready" => 0,
            "failed" => 2,
            "cancelled" => 3,
            _ => 1,
        };
        let known = best.entry((who, row.media.as_str())).or_insert(category);
        *known = (*known).min(category);
    }
    let mut counts: BTreeMap<Option<&str>, [u64; 4]> = BTreeMap::new();
    for ((who, _), category) in best {
        counts.entry(who).or_default()[category] += 1;
    }
    let tally = |value: &mut Value, counts: &[u64; 4]| {
        value.insert("requested", report_integer(counts.iter().sum()));
        for (name, count) in OUTCOMES.iter().zip(counts) {
            value.insert(*name, report_integer(*count));
        }
    };
    let mut you = Value::object();
    tally(&mut you, &counts.remove(&None).unwrap_or_default());
    let mut accounts: Vec<_> = counts
        .into_iter()
        .filter_map(|(who, counts)| Some((who?, counts)))
        .collect();
    accounts.sort_by_key(|(id, counts)| (Reverse(counts.iter().sum::<u64>()), *id));
    let accounts = accounts
        .into_iter()
        .map(|(id, counts)| {
            let mut value = names.requester(id);
            tally(&mut value, &counts);
            value
        })
        .collect();
    (Value::Array(accounts), you)
}

/// The rows of every job, as last read.
#[derive(Clone, Debug, Default)]
pub struct Digest {
    pub rows: Vec<Row>,
    pub computed_at: u64,
    /// Whether the store held more jobs than one pass reads.
    pub partial: bool,
}

/// The answer of `GET /api/activity`.
pub fn respond(digest: &Digest, query: &Query, names: &Names) -> Value {
    let rows = &digest.rows;
    let mut counts = BTreeMap::from([
        ("attention", 0_u64),
        ("progress", 0),
        ("arrived", 0),
        ("all", 0),
    ]);
    let mut groups: BTreeMap<&str, u64> = BTreeMap::new();
    let mut origins: BTreeMap<&str, u64> = BTreeMap::new();
    let mut items = Vec::new();
    for row in rows {
        if query.admits(row, false) && query.shows(row) {
            *origins.entry(row.origin.kind.as_str()).or_default() += 1;
        }
        if !query.admits(row, true) {
            continue;
        }
        if !row.view.is_empty() && query.period(row.time(row.view)) {
            *counts.entry(row.view).or_default() += 1;
        }
        if query.period(row.created_at) {
            *counts.entry("all").or_default() += 1;
        }
        if !query.shows(row) {
            continue;
        }
        *groups.entry(row.group).or_default() += 1;
        if query
            .group
            .as_deref()
            .is_none_or(|group| group == row.group)
        {
            items.push(row);
        }
    }
    match query.view.as_str() {
        "attention" | "progress" => {
            items.sort_by_key(|row| (rank(row.group), Reverse(row.updated_at)));
        }
        "arrived" => items.sort_by_key(|row| Reverse(row.arrived_at)),
        _ => items.sort_by_key(|row| Reverse(row.created_at)),
    }
    let total = items.len();
    let end = query.offset.saturating_add(query.limit);
    let mut value = Value::object();
    value.insert("computed_at", time(digest.computed_at));
    value.insert("partial", digest.partial);
    value.insert("view", query.view.clone());
    value.insert("total", report_integer(total as u64));
    value.insert(
        "next",
        if end < total {
            report_integer(end as u64)
        } else {
            Value::Null
        },
    );
    let mut tabs = Value::object();
    for (name, count) in counts {
        tabs.insert(name, report_integer(count));
    }
    value.insert("counts", tabs);
    value.insert("groups", facet(&groups, &GROUPS, "group"));
    value.insert("origins", facet(&origins, &ORIGINS, "origin"));
    let (accounts, you) = requesters(rows, query, names);
    value.insert("requesters", accounts);
    value.insert("you", you);
    value.insert(
        "items",
        Value::Array(
            items
                .into_iter()
                .skip(query.offset)
                .take(query.limit)
                .map(|row| item(row, names))
                .collect(),
        ),
    );
    value
}

/// Days `GET /api/upcoming` covers when none are asked for, and at most.
pub const UPCOMING_DAYS: i64 = 14;
pub const MAX_UPCOMING_DAYS: i64 = 62;

/// The window of `GET /api/upcoming`: from a day, a number of days, both
/// ends included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upcoming {
    pub from: String,
    pub to: String,
}

impl Upcoming {
    /// `from=YYYY-MM-DD` (today by default) and `days=N`, 1 to
    /// [`MAX_UPCOMING_DAYS`].
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 256 {
            return Err("Upcoming query is too large".into());
        }
        let mut fields = BTreeMap::new();
        for pair in text.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').ok_or("Invalid upcoming query")?;
            if !["from", "days"].contains(&name) {
                return Err(format!("Unknown upcoming query field: {name}"));
            }
            if fields.insert(name, value).is_some() {
                return Err(format!("Duplicate upcoming query field: {name}"));
            }
        }
        let from = match fields.get("from") {
            Some(day) => {
                crate::date::day(day)?;
                (*day).to_owned()
            }
            None => crate::date::today(),
        };
        let days = match fields.get("days") {
            Some(days) => i64::try_from(whole(days, "days")?)
                .ok()
                .filter(|days| (1..=MAX_UPCOMING_DAYS).contains(days))
                .ok_or_else(|| format!("days must be 1 to {MAX_UPCOMING_DAYS}"))?,
            None => UPCOMING_DAYS,
        };
        let to = crate::date::add(&from, days - 1)?;
        Ok(Self { from, to })
    }
}

/// Wanted films that come out within `window`, each title once, by day then
/// title, and how many come out after it. A film's day is the UTC day of
/// the date it can be found from.
pub fn upcoming_films(rows: &[Row], window: &Upcoming) -> Result<(Vec<(String, Value)>, u64)> {
    let first = crate::date::day(&window.from)?;
    let last = crate::date::day(&window.to)?;
    let mut seen = BTreeSet::new();
    let mut films = Vec::new();
    let mut later = 0_u64;
    for row in rows {
        if row.internal
            || row.group != "not_released"
            || row.request.kind != "movie"
            || row.available_at == 0
            || !seen.insert(row.media.as_str())
        {
            continue;
        }
        let day = i64::try_from(row.available_at / 86_400).unwrap_or(i64::MAX);
        if day > last {
            later += 1;
            continue;
        }
        if day < first {
            continue;
        }
        let date = crate::date::from_day(day)?;
        let mut value = Value::object();
        value.insert("kind", "movie");
        value.insert("date", date.clone());
        value.insert("title", report_text(&row.request.title, 4096));
        value.insert("year", row.request.year);
        value.insert(
            "tmdb_id",
            row.request.tmdb_id.map_or(Value::Null, report_integer),
        );
        value.insert("job_id", row.id.clone());
        value.insert("state", row.group);
        films.push((date, value));
    }
    films.sort_by(|(a, x), (b, y)| {
        let title = |value: &Value| {
            value
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_lowercase)
        };
        a.cmp(b).then_with(|| title(x).cmp(&title(y)))
    });
    Ok((films, later))
}

const SUBJECT_FIELDS: [&str; 5] = ["job", "kind", "tmdb_id", "season", "episode"];
const NAMED_SUBJECT: &str = "A timeline names a job, or a kind and a TMDB ID";

/// What `GET /api/activity/timeline` tells the story of: one job and the
/// other versions of its title, a film or an episode, or the episodes of a
/// series.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    Job(String),
    Media {
        kind: String,
        tmdb_id: u64,
        season: u32,
        episode: u32,
    },
}

impl Subject {
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 512 {
            return Err("Timeline query is too large".into());
        }
        let mut fields = BTreeMap::new();
        for pair in text.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').ok_or("Invalid timeline query")?;
            if !SUBJECT_FIELDS.contains(&name) {
                return Err(format!("Unknown timeline query field: {name}"));
            }
            if fields.insert(name, value).is_some() {
                return Err(format!("Duplicate timeline query field: {name}"));
            }
        }
        if let Some(id) = fields.remove("job") {
            if !fields.is_empty() {
                return Err(NAMED_SUBJECT.into());
            }
            if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("Unknown job".into());
            }
            return Ok(Self::Job(id.to_ascii_lowercase()));
        }
        let kind = fields.get("kind").ok_or(NAMED_SUBJECT)?;
        let kind = one_of(kind, &["movie", "episode", "series"], "kind")?;
        let tmdb_id = whole(fields.get("tmdb_id").ok_or(NAMED_SUBJECT)?, "tmdb_id")?;
        if tmdb_id == 0 || tmdb_id > 9_007_199_254_740_991 {
            return Err("tmdb_id must be a positive whole number".into());
        }
        let number = |name: &str| -> Result<u32> {
            let value = fields
                .get(name)
                .ok_or_else(|| format!("An episode's timeline needs its {name}"))?;
            let number = whole(value, name)?;
            u32::try_from(number).map_err(|_| format!("{name} is too large"))
        };
        let (season, episode) = if kind == "episode" {
            (number("season")?, number("episode")?)
        } else if fields.contains_key("season") || fields.contains_key("episode") {
            return Err("Only an episode's timeline takes a season and an episode".into());
        } else {
            (0, 0)
        };
        Ok(Self::Media {
            kind,
            tmdb_id,
            season,
            episode,
        })
    }

    /// The media key of a film or an episode.
    pub fn media_key(&self) -> Option<String> {
        let Self::Media {
            kind,
            tmdb_id,
            season,
            episode,
        } = self
        else {
            return None;
        };
        if kind == "series" {
            return None;
        }
        let request = Request {
            kind: kind.clone(),
            title: String::new(),
            year: 0,
            season: *season,
            episode: *episode,
            source_path: None,
            source_url: None,
            tmdb_id: Some(*tmdb_id),
            runtime_minutes: None,
            source_numbering: None,
            original_language: None,
        };
        Some(request.media_key())
    }
}

/// One job of a timeline with its story, and whether that story was read
/// from the job's history rather than recorded.
pub struct Told {
    pub job: Job,
    pub story: Vec<Step>,
    pub derived: bool,
}

fn role(job: &Job) -> &'static str {
    if job.replacement {
        "replacement"
    } else if job.upgrade_parent.is_some() {
        "upgrade"
    } else {
        "original"
    }
}

fn step_json(step: &Step, names: &Names) -> Value {
    let mut value = step.to_json();
    if let Some(source) = &step.source {
        value.insert("indexer", names.indexer(source));
    }
    value
}

fn told_json(entry: &Told, names: &Names) -> Value {
    let job = &entry.job;
    let (origin, derived) = origin_of(job);
    let mut value = Value::object();
    value.insert("id", job.id.clone());
    value.insert("state", job.state.clone());
    value.insert("role", role(job));
    if let Some(parent) = &job.upgrade_parent {
        value.insert("upgrade_parent", parent.clone());
    }
    value.insert("origin", names.origin(&origin, derived));
    if let Some(provenance) = &job.requester {
        value.insert("requester", names.requester(&provenance.account_id));
    }
    if let Some(release) = &job.release {
        value.insert("release", names.release(release));
    }
    value.insert("request", request_json(&job.request));
    value.insert("created_at", time(job.created_at));
    value.insert("updated_at", time(job.updated_at));
    if let Some(error) = &job.last_error {
        value.insert("last_error", bounded(error, MAX_NOTE));
    }
    value.insert("story_derived", entry.derived);
    let steps = entry
        .story
        .iter()
        .map(|step| step_json(step, names))
        .collect();
    value.insert("steps", Value::Array(steps));
    value
}

fn order(told: &Told) -> (u32, u32, u64) {
    let request = &told.job.request;
    (request.season, request.episode, told.job.created_at)
}

/// The answer of `GET /api/activity/timeline`: each job, oldest first, or
/// episode by episode, with its story.
pub fn timeline(mut told: Vec<Told>, names: &Names, truncated: bool) -> Value {
    told.sort_by_key(order);
    let jobs = told.iter().map(|entry| told_json(entry, names)).collect();
    let mut value = Value::object();
    value.insert("jobs", Value::Array(jobs));
    value.insert("truncated", truncated);
    value
}
