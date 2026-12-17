//! The library title by title: each film, and each series with its
//! episodes, with what a page needs to sort, filter and search them all and
//! to tell how each one is doing. A film is there from the moment it is asked
//! for, as a followed series is: until its file comes in, its row tells where
//! its request stands. The rows are built from the stores when
//! one of them changed and kept in memory, so a page costs no disk read;
//! what the damage check and the replacements found is laid over them for
//! each answer.
use super::{adopted, assess_current, regular_file};
use crate::{
    Result, activity, disk,
    engine::{Engine, lock, public_job},
    exclusions::{self, Exclusion, Scope, Set},
    integrations::{self, report_text},
    json::Value,
    profiles::{self, Title},
    series::Record,
    storage::{self, Root},
    store::{Job, RecordedRelease, Request, Store},
};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::Path,
    time::{Duration, Instant},
};

/// Rows one page holds at most.
pub const MAX_LIMIT: usize = 500;
/// Rows are built again at least this often, so a file that went away shows.
const MAX_AGE: Duration = Duration::from_secs(600);
/// Library entries and series read at once.
const PAGE: usize = 200;
/// Jobs a title's history lists, newest first.
const HISTORY: usize = 50;
/// Files of one version whose tracks are read.
const MAX_MEDIA_FILES: usize = 8;

const KINDS: [&str; 3] = ["movie", "series", "file"];
const SORTS: [&str; 6] = ["title", "year", "added", "imported", "size", "quality"];
const STATES: [&str; 7] = [
    "complete", "missing", "upgrade", "damaged", "excluded", "busy", "wanted",
];
const RESOLUTIONS: [&str; 5] = ["2160", "1080", "720", "sd", "unknown"];

/// What a page of titles holds: a kind, a text, filters, an order and a
/// window of the matching rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleQuery {
    pub kind: Option<String>,
    /// Lowercase text the title holds, or the year.
    pub text: String,
    pub state: Option<String>,
    pub profile: Option<String>,
    pub resolution: Option<String>,
    pub followed: Option<bool>,
    pub on_disk: Option<bool>,
    pub sort: String,
    pub descending: bool,
    pub offset: usize,
    pub limit: usize,
}

impl TitleQuery {
    /// Reads `kind`, `q`, `state`, `profile`, `resolution`, `followed`,
    /// `on_disk`, `sort`, `order`, `offset` and `limit`, each at most once.
    /// Dates and sizes sort newest and largest first unless `order` says.
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 4096 {
            return Err("Library titles: the query is too long".into());
        }
        let mut query = Self {
            kind: None,
            text: String::new(),
            state: None,
            profile: None,
            resolution: None,
            followed: None,
            on_disk: None,
            sort: "title".into(),
            descending: false,
            offset: 0,
            limit: 100,
        };
        let mut order = None;
        let mut seen = Vec::new();
        for field in text.split('&').filter(|field| !field.is_empty()) {
            let (name, value) = field.split_once('=').unwrap_or((field, ""));
            if seen.contains(&name) {
                return Err(format!("Library titles: {name} is given twice"));
            }
            seen.push(name);
            let invalid = || format!("Library titles: invalid {name}");
            let value = crate::torrent::url_decode(value).map_err(|_| invalid())?;
            let pick = |allowed: &[&str]| {
                allowed
                    .contains(&value.as_str())
                    .then(|| value.clone())
                    .ok_or_else(invalid)
            };
            match name {
                "kind" => query.kind = Some(pick(&KINDS)?),
                "q" => query.text = value.trim().to_lowercase(),
                "state" => query.state = Some(pick(&STATES)?),
                "profile" => {
                    if value.is_empty() || value.len() > 256 {
                        return Err(invalid());
                    }
                    query.profile = Some(value.clone());
                }
                "resolution" => query.resolution = Some(pick(&RESOLUTIONS)?),
                "followed" => query.followed = Some(pick(&["true", "false"])? == "true"),
                "on_disk" => query.on_disk = Some(pick(&["true", "false"])? == "true"),
                "sort" => query.sort = pick(&SORTS)?,
                "order" => order = Some(pick(&["asc", "desc"])? == "desc"),
                "offset" | "limit" => {
                    let number = (1..=7)
                        .contains(&value.len())
                        .then(|| value.parse::<usize>().ok())
                        .flatten()
                        .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()))
                        .ok_or_else(invalid)?;
                    if name == "offset" {
                        query.offset = number;
                    } else if (1..=MAX_LIMIT).contains(&number) {
                        query.limit = number;
                    } else {
                        return Err("Library titles: limit must be 1 to 500".into());
                    }
                }
                _ => return Err(format!("Library titles: unknown field {name}")),
            }
        }
        let newest = matches!(
            query.sort.as_str(),
            "added" | "imported" | "size" | "quality"
        );
        query.descending = order.unwrap_or(newest);
        Ok(query)
    }
}

/// The episode a title's page asks the history of: `season=N&episode=M`.
fn episode_query(text: &str) -> Result<Option<(u32, u32)>> {
    let mut season = None;
    let mut episode = None;
    for field in text.split('&').filter(|field| !field.is_empty()) {
        let (name, value) = field.split_once('=').unwrap_or((field, ""));
        let number = (1..=5)
            .contains(&value.len())
            .then(|| value.parse::<u32>().ok())
            .flatten()
            .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()));
        let slot = match name {
            "season" => &mut season,
            "episode" => &mut episode,
            _ => return Err(format!("Library title: unknown field {name}")),
        };
        if slot.is_some() || number.is_none() {
            return Err(format!("Library title: invalid {name}"));
        }
        *slot = number;
    }
    match (season, episode) {
        (Some(season), Some(episode)) if episode > 0 => Ok(Some((season, episode))),
        (None, None) => Ok(None),
        _ => Err("Library title: give both season and episode".into()),
    }
}

/// What one current version tells of its files and quality. Reading it
/// costs a look at each file, so it is kept per version and read again only
/// when the version changed or after [`MAX_AGE`].
#[derive(Clone)]
struct Facts {
    imports: Vec<String>,
    release: Option<String>,
    profile: Option<String>,
    read_at: Instant,
    imported_at: u64,
    size: u64,
    present: bool,
    resolution: Option<u32>,
    source: Option<String>,
    codec: Option<String>,
    languages: Vec<String>,
    /// Whether the profile's cutoff is reached; `None` without a release.
    cutoff: Option<bool>,
}

/// One current version of a film or an episode.
struct Version {
    job: Job,
    facts: Facts,
    /// The new version on its way, and whether it replaces a damaged file.
    pending: Option<(String, bool)>,
}

/// A film asked for that the library lacks: the request furthest along.
struct Sought {
    job_id: String,
    request: Request,
    /// `importing`, `downloading`, `waiting` for disk space, `wanted`,
    /// `upcoming` while the film is not out yet, or `failed`.
    state: &'static str,
    /// The state of the job itself.
    job_state: String,
    /// The profile its requester's account gave it.
    profile: Option<String>,
    created_at: u64,
    /// When a film that is not out yet can be found; 0 otherwise.
    available_at: u64,
}

impl Sought {
    /// What an open request for a film tells; `None` for any other job: a
    /// film in the library, an upgrade, a request given up.
    fn of(row: &activity::Row) -> Option<Self> {
        if row.request.kind != "movie" || row.parent.is_some() || row.internal {
            return None;
        }
        let grabbed = row.release.is_some() || row.download_id.is_some();
        let state = match row.state.as_str() {
            // Its file is in the library's folders from `imported` on.
            "importing" | "imported" | "scanning" => "importing",
            "downloading" => "downloading",
            "queued" if row.group == "disk" => "waiting",
            "queued" | "processing" if grabbed => "downloading",
            "wanted" if row.available_at > 0 => "upcoming",
            "queued" | "processing" | "wanted" => "wanted",
            "failed" if row.next_attempt_at > 0 => "wanted",
            "failed" => "failed",
            _ => return None,
        };
        Some(Self {
            job_id: row.id.clone(),
            request: row.request.clone(),
            state,
            job_state: row.state.clone(),
            profile: row.profile.clone(),
            created_at: row.created_at,
            available_at: row.available_at,
        })
    }

    fn rank(&self) -> u8 {
        match self.state {
            "importing" => 5,
            "downloading" => 4,
            "waiting" => 3,
            "wanted" => 2,
            "upcoming" => 1,
            _ => 0,
        }
    }

    fn to_json(&self) -> Value {
        let mut value = Value::object();
        value.insert("job_id", self.job_id.clone());
        value.insert("state", self.state);
        value.insert(
            "available_at",
            match self.available_at {
                0 => Value::Null,
                at => at.to_string().into(),
            },
        );
        value
    }
}

/// How many episodes of a season, or of a series, are in each state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tally {
    total: u32,
    have: u32,
    /// Aired, followed and not in the library, sought or not.
    missing: u32,
    wanted: u32,
    downloading: u32,
    upcoming: u32,
}

impl Tally {
    fn add(&mut self, other: &Self) {
        self.total += other.total;
        self.have += other.have;
        self.missing += other.missing;
        self.wanted += other.wanted;
        self.downloading += other.downloading;
        self.upcoming += other.upcoming;
    }

    fn to_json(self) -> Value {
        let mut value = Value::object();
        for (name, count) in [
            ("total", self.total),
            ("have", self.have),
            ("missing", self.missing),
            ("wanted", self.wanted),
            ("downloading", self.downloading),
            ("upcoming", self.upcoming),
        ] {
            value.insert(name, count);
        }
        value
    }
}

/// One film, series or other download of the library.
struct Row {
    kind: &'static str,
    tmdb_id: Option<u64>,
    /// The TMDB identity, or `t` and a digest of the name and year.
    id: String,
    title: String,
    folded: String,
    year: u32,
    /// Current versions, episodes in their order.
    versions: Vec<Version>,
    /// The tracked scopes of a series.
    records: Vec<Record>,
    /// Each followed episode the library lacks, and the state of the job
    /// that seeks it.
    seeking: BTreeMap<(u32, u32), &'static str>,
    /// The request of a film the library lacks.
    sought: Option<Sought>,
    seasons: BTreeMap<u32, Tally>,
    excluded: Option<&'static str>,
    profile: Option<String>,
    added_at: u64,
    imported_at: u64,
    size: u64,
    resolution: Option<u32>,
}

impl Row {
    fn new(kind: &'static str, id: String, request: &Request) -> Self {
        let words: Vec<&str> = request.title.split_whitespace().collect();
        let title = words.join(" ");
        Self {
            kind,
            tmdb_id: request.tmdb_id.filter(|_| kind != "file"),
            id,
            folded: title.to_lowercase(),
            title,
            year: request.year,
            versions: Vec::new(),
            records: Vec::new(),
            seeking: BTreeMap::new(),
            sought: None,
            seasons: BTreeMap::new(),
            excluded: None,
            profile: None,
            added_at: 0,
            imported_at: 0,
            size: 0,
            resolution: None,
        }
    }

    /// Whether Mynou follows it: a series' new episodes, a film's upgrades
    /// or a film it still looks for.
    fn followed(&self) -> bool {
        if let Some(sought) = &self.sought {
            sought.state != "failed"
        } else if self.records.is_empty() {
            self.versions.iter().any(|version| version.job.monitored)
        } else {
            self.records.iter().any(|record| record.monitored)
        }
    }

    /// The request that names it: of its version, of the series it tracks or
    /// of the film still sought.
    fn request(&self) -> Option<&Request> {
        let version = self.versions.first().map(|version| &version.job.request);
        let record = || self.records.first().map(|record| &record.plan.request);
        let sought = || self.sought.as_ref().map(|sought| &sought.request);
        version.or_else(record).or_else(sought)
    }

    /// Which episodes of a tracked series are fetched.
    fn follow(&self) -> Value {
        if self.records.is_empty() {
            return Value::Null;
        }
        let monitored = |all: bool| {
            self.records
                .iter()
                .any(|record| record.monitored && (!all || record.start_date.is_none()))
        };
        if monitored(true) {
            "all".into()
        } else if monitored(false) {
            "future".into()
        } else {
            "none".into()
        }
    }

    /// What the stores say of its health; the overlay adds the rest.
    fn health(&self) -> Health {
        let mut health = Health::default();
        for version in &self.versions {
            health.files += 1;
            health.missing_files += u32::from(!version.facts.present);
            health.below += u32::from(version.facts.cutoff == Some(false));
            health.reached += u32::from(version.facts.cutoff == Some(true));
            match version.pending {
                Some((_, true)) => health.replacing += 1,
                Some((_, false)) => health.pending += 1,
                None => {}
            }
        }
        for tally in self.seasons.values() {
            health.episodes.add(tally);
        }
        // Nothing is looked for or imported for a title that is excluded.
        let sought = self.sought.as_ref().map(|sought| sought.state);
        health.sought = sought.filter(|_| self.excluded != Some("title"));
        health
    }

    fn json(&self, health: &Health) -> Value {
        let mut value = Value::object();
        value.insert("kind", self.kind);
        value.insert("id", self.id.clone());
        value.insert("tmdb_id", number(self.tmdb_id));
        value.insert("title", report_text(&self.title, 1_024));
        value.insert("year", self.year);
        value.insert("size_bytes", Value::Number(self.size as f64));
        value.insert("files", health.files);
        value.insert("missing_files", health.missing_files);
        let resolution = self.resolution.map_or(Value::Null, Value::from);
        value.insert("resolution", resolution);
        let newest = self.versions.first().filter(|_| self.kind != "series");
        let facts = newest.map(|version| &version.facts);
        let source = facts.and_then(|facts| facts.source.clone());
        value.insert("source", source.map_or(Value::Null, Value::String));
        let codec = facts.and_then(|facts| facts.codec.clone());
        value.insert("codec", codec.map_or(Value::Null, Value::String));
        value.insert(
            "job_id",
            newest.map_or(Value::Null, |version| version.job.id.clone().into()),
        );
        let sought = self.sought.as_ref().map(Sought::to_json);
        value.insert("requested", sought.unwrap_or(Value::Null));
        let profile = self.profile.clone().map_or(Value::Null, Value::String);
        value.insert("profile", profile);
        value.insert("cutoff", health.cutoff());
        value.insert("below_cutoff", health.below);
        value.insert("followed", self.followed());
        value.insert("follow", self.follow());
        let ids = self.records.iter().map(|record| record.id.clone().into());
        value.insert("series_ids", Value::Array(ids.collect()));
        if self.kind == "series" {
            value.insert("episodes", health.episodes.to_json());
            let seasons = self.seasons.iter().map(|(season, tally)| {
                let mut value = tally.to_json();
                value.insert("season", *season);
                value
            });
            value.insert("seasons", Value::Array(seasons.collect()));
        }
        value.insert("damaged", health.damaged);
        value.insert("replacing", health.replacing);
        value.insert("pending", health.pending);
        value.insert("busy", health.busy().map_or(Value::Null, Value::from));
        value.insert("excluded", self.excluded.map_or(Value::Null, Value::from));
        value.insert("health", health.label());
        value.insert("added_at", self.added_at.to_string());
        value.insert("imported_at", self.imported_at.to_string());
        value
    }
}

fn number(value: Option<u64>) -> Value {
    value.map_or(Value::Null, |number| Value::Number(number as f64))
}

/// How a row is doing, from the stores and from the damage check and the
/// replacements of the moment.
#[derive(Clone, Copy, Debug, Default)]
struct Health {
    files: u32,
    missing_files: u32,
    below: u32,
    reached: u32,
    pending: u32,
    replacing: u32,
    damaged: u32,
    episodes: Tally,
    /// Where the request of a film the library lacks stands.
    sought: Option<&'static str>,
}

impl Health {
    fn cutoff(&self) -> &'static str {
        if self.below > 0 {
            "below"
        } else if self.reached > 0 {
            "reached"
        } else {
            "unknown"
        }
    }

    /// The work on its way for the title, if any.
    fn busy(&self) -> Option<&'static str> {
        if self.replacing > 0 {
            Some("replacement")
        } else if self.pending > 0 {
            Some("upgrade")
        } else if self.episodes.downloading > 0
            || matches!(self.sought, Some("downloading" | "importing" | "waiting"))
        {
            Some("download")
        } else {
            None
        }
    }

    /// The one thing to tell first.
    fn label(&self) -> &'static str {
        if self.damaged > 0 {
            "damaged"
        } else if self.missing_files > 0 {
            "missing_files"
        } else if self.episodes.missing > 0 {
            "missing_episodes"
        } else if self.below > 0 {
            "upgrade"
        } else if self.sought.is_some() {
            "requested"
        } else {
            "ok"
        }
    }

    /// Whether something asked for has not been found yet.
    fn wanted(&self) -> bool {
        self.episodes.wanted > 0 || matches!(self.sought, Some("wanted" | "upcoming" | "failed"))
    }

    fn on_disk(&self) -> bool {
        self.files > 0 && self.missing_files == 0
    }
}

/// The library's titles as last built.
#[derive(Default)]
pub(crate) struct Titles {
    /// The sequences of the stores the rows were built from, and when.
    built: Option<([u64; 4], Instant)>,
    rows: Vec<Row>,
    /// Each row by kind and identity.
    keys: HashMap<(&'static str, String), usize>,
    /// The row of each current version.
    owners: HashMap<String, usize>,
    facts: HashMap<String, Facts>,
}

/// What the damage check and the replacements say of the rows.
struct Overlay {
    /// Damaged files by row, and by version.
    rows: HashMap<usize, u32>,
    versions: HashMap<String, u32>,
    replacing: HashMap<usize, u32>,
    check: Value,
}

/// The kind of row a request belongs to.
fn row_kind(kind: &str) -> &'static str {
    match kind {
        "movie" => "movie",
        "episode" | "series" => "series",
        _ => "file",
    }
}

/// The row a request belongs to: its kind and its identity, the TMDB one
/// or else a digest of its name and year.
fn row_identity(request: &Request) -> (&'static str, String) {
    let kind = row_kind(&request.kind);
    match request.tmdb_id {
        Some(id) if kind != "file" => (kind, id.to_string()),
        _ => {
            let whole = Request {
                kind: kind.into(),
                season: 0,
                episode: 0,
                source_path: None,
                source_url: None,
                tmdb_id: None,
                source_numbering: None,
                ..request.clone()
            };
            (kind, format!("t{}", &whole.media_key()[..16]))
        }
    }
}

/// How far the exclusions reach into a title: the whole of it, or a part.
fn exclusion_of(excluded: &Set, kind: &str, tmdb_id: u64) -> Option<&'static str> {
    use exclusions::Kind::{Episode, Season};
    let whole = match kind {
        "movie" => Scope::movie(tmdb_id),
        "series" => Scope::series(tmdb_id),
        _ => return None,
    };
    if excluded.get(&whole).is_some() {
        return Some("title");
    }
    let part = |exclusion: &Exclusion| {
        let scope = &exclusion.scope;
        scope.tmdb_id == tmdb_id && matches!(scope.kind, Season | Episode)
    };
    (kind == "series" && excluded.iter().any(part)).then_some("part")
}

/// The current version of one episode of a series row.
fn episode_version(row: &Row, number: (u32, u32)) -> Option<&Version> {
    row.versions
        .iter()
        .find(|v| (v.job.request.season, v.job.request.episode) == number)
}

fn optional(text: Option<&str>) -> Value {
    text.map_or(Value::Null, Value::from)
}

/// Text read from a file, cut to `limit` bytes.
fn label(text: Option<&str>, limit: usize) -> Value {
    text.map_or(Value::Null, |text| report_text(text, limit).into())
}

/// Whether `id` is a row identity as [`row_identity`] gives it.
fn valid_id(id: &str) -> bool {
    match id.strip_prefix('t') {
        Some(digest) => digest.len() == 16 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        None => {
            (1..=16).contains(&id.len())
                && id.bytes().all(|byte| byte.is_ascii_digit())
                && !id.starts_with('0')
        }
    }
}

fn resolution_class(resolution: Option<u32>) -> &'static str {
    match resolution {
        None => "unknown",
        Some(2160..) => "2160",
        Some(1080..) => "1080",
        Some(720..) => "720",
        Some(_) => "sd",
    }
}

/// The most common of `values`, the highest on a tie.
fn most_common(values: impl Iterator<Item = u32>) -> Option<u32> {
    let mut counts = BTreeMap::new();
    for value in values {
        *counts.entry(value).or_insert(0_u32) += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(value, count)| (*count, *value))
        .map(|(value, _)| value)
}

/// When a version came into the library: its first `ready` event, or its
/// last change once its events are gone.
fn ready_at(store: &mut Store, job: &Job) -> Result<u64> {
    Ok(store
        .events(&job.id)?
        .iter()
        .find(|event| event.state == "ready")
        .map_or(job.updated_at, |event| event.at))
}

fn keeps(row: &Row, health: &Health, query: &TitleQuery) -> bool {
    let state = |state: &str| match state {
        "complete" => health.on_disk() && health.episodes.missing == 0 && health.damaged == 0,
        "missing" => health.missing_files > 0 || health.episodes.missing > 0,
        "upgrade" => health.below > 0,
        "damaged" => health.damaged > 0,
        "excluded" => row.excluded.is_some(),
        "wanted" => health.wanted(),
        _ => health.busy().is_some(),
    };
    query.kind.as_deref().is_none_or(|kind| kind == row.kind)
        && (query.text.is_empty()
            || row.folded.contains(&query.text)
            || row.year.to_string() == query.text)
        && query
            .profile
            .as_ref()
            .is_none_or(|profile| row.profile.as_ref() == Some(profile))
        && query
            .resolution
            .as_deref()
            .is_none_or(|class| resolution_class(row.resolution) == class)
        && query.followed.is_none_or(|on| row.followed() == on)
        && query.on_disk.is_none_or(|on| health.on_disk() == on)
        && query.state.as_deref().is_none_or(state)
}

fn compare(a: &Row, b: &Row, query: &TitleQuery) -> Ordering {
    let order = match query.sort.as_str() {
        "year" => a.year.cmp(&b.year),
        "added" => a.added_at.cmp(&b.added_at),
        "imported" => a.imported_at.cmp(&b.imported_at),
        "size" => a.size.cmp(&b.size),
        "quality" => a.resolution.cmp(&b.resolution),
        _ => a.folded.cmp(&b.folded),
    };
    let order = if query.descending {
        order.reverse()
    } else {
        order
    };
    order.then_with(|| by_title(a, b))
}

fn by_title(a: &Row, b: &Row) -> Ordering {
    (&a.folded, a.year, &a.id).cmp(&(&b.folded, b.year, &b.id))
}

impl Titles {
    /// The row of a version, or of the film or episode a file belongs to.
    fn row_of(&self, job: Option<&str>, request: Option<&Request>) -> Option<usize> {
        job.and_then(|id| self.owners.get(id).copied())
            .or_else(|| self.keys.get(&row_identity(request?)).copied())
    }

    fn healths(&self, overlay: &Overlay) -> Vec<Health> {
        let mut healths: Vec<Health> = self.rows.iter().map(Row::health).collect();
        for (row, count) in &overlay.rows {
            healths[*row].damaged = *count;
        }
        for (row, count) in &overlay.replacing {
            let health = &mut healths[*row];
            health.replacing = health.replacing.max(*count);
        }
        healths
    }

    fn page(&self, query: &TitleQuery, overlay: &Overlay) -> Value {
        let healths = self.healths(overlay);
        let mut chosen: Vec<usize> = (0..self.rows.len())
            .filter(|index| keeps(&self.rows[*index], &healths[*index], query))
            .collect();
        chosen.sort_by(|a, b| compare(&self.rows[*a], &self.rows[*b], query));
        let matched = chosen.len();
        let start = query.offset.min(matched);
        let end = start.saturating_add(query.limit).min(matched);
        let titles = chosen[start..end]
            .iter()
            .map(|index| self.rows[*index].json(&healths[*index]));
        let mut value = Value::object();
        value.insert("titles", Value::Array(titles.collect()));
        value.insert("total", Value::Number(self.rows.len() as f64));
        value.insert("matched", Value::Number(matched as f64));
        value.insert("offset", Value::Number(start as f64));
        value.insert(
            "next",
            if end < matched {
                Value::Number(end as f64)
            } else {
                Value::Null
            },
        );
        value.insert("revision", self.revision());
        value.insert("summary", self.summary(&healths));
        value.insert("check", overlay.check.clone());
        value
    }

    /// Changes whenever the rows were built from changed stores.
    fn revision(&self) -> String {
        let Some((stamp, _)) = self.built else {
            return String::new();
        };
        stamp.map(|sequence| sequence.to_string()).join(".")
    }

    fn summary(&self, healths: &[Health]) -> Value {
        let mut counts = BTreeMap::new();
        let mut size = 0_u64;
        for (row, health) in self.rows.iter().zip(healths) {
            size += row.size;
            let mut count = |name: &'static str, by: u32| {
                *counts.entry(name).or_insert(0_u64) += u64::from(by);
            };
            count("titles", 1);
            count(
                match row.kind {
                    "movie" => "movies",
                    "series" => "series",
                    _ => "other",
                },
                1,
            );
            count("files", health.files);
            count("episodes", u32::from(row.kind == "series") * health.files);
            count("damaged", u32::from(health.damaged > 0));
            count("damaged_files", health.damaged);
            let missing = health.missing_files > 0 || health.episodes.missing > 0;
            count("missing", u32::from(missing));
            count("missing_files", health.missing_files);
            count("missing_episodes", health.episodes.missing);
            count("upgradable", u32::from(health.below > 0));
            count("excluded", u32::from(row.excluded.is_some()));
            count("busy", u32::from(health.busy().is_some()));
            count("wanted", u32::from(health.wanted()));
        }
        let mut value = Value::object();
        for name in [
            "titles",
            "movies",
            "series",
            "other",
            "files",
            "episodes",
            "damaged",
            "damaged_files",
            "missing",
            "missing_files",
            "missing_episodes",
            "upgradable",
            "excluded",
            "busy",
            "wanted",
        ] {
            let count = counts.get(name).copied().unwrap_or(0);
            value.insert(name, Value::Number(count as f64));
        }
        value.insert("size_bytes", Value::Number(size as f64));
        value
    }
}

impl Engine {
    /// A page of the library's titles, filtered and sorted on the server,
    /// with a summary of the whole library.
    ///
    /// It gives up after `storage::API_WAIT` while another answer holds the
    /// titles, as one that waits on a disk that does not answer.
    pub fn library_titles(&self, query: &TitleQuery) -> Result<Value> {
        let mut value = {
            let mut titles = self.titles_within()?;
            self.build_titles(&mut titles)?;
            let overlay = self.title_overlay(&titles)?;
            titles.page(query, &overlay)
        };
        // The free space of the disks the library is on, read out of the
        // titles' lock and lately or on a thread of its own: a disk that does
        // not answer holds no answer, and its space is then unknown.
        let mut free = Value::object();
        for (name, root) in [
            ("movies", &self.config().movies_root),
            ("series", &self.config().series_root),
        ] {
            let bytes = disk::free_bytes_within(root, Root::Library, disk::FREE_FRESH);
            free.insert(name, number(bytes));
        }
        value.insert("free_bytes", free);
        Ok(value)
    }

    /// The titles, waited for `storage::API_WAIT` at most.
    fn titles_within(&self) -> Result<std::sync::MutexGuard<'_, Titles>> {
        storage::lock_until(
            &self.library_titles,
            storage::deadline(),
            "Internal lock poisoned",
        )
    }

    /// What the damage check and the replacements say of the rows now.
    fn title_overlay(&self, titles: &Titles) -> Result<Overlay> {
        let mut overlay = Overlay {
            rows: HashMap::new(),
            versions: HashMap::new(),
            replacing: HashMap::new(),
            check: Value::Null,
        };
        {
            let check = lock(&self.library_check)?;
            for file in check.damaged() {
                let request = file.media.as_ref().map(|media| media.request());
                if let Some(row) = titles.row_of(file.job_id.as_deref(), request.as_ref()) {
                    *overlay.rows.entry(row).or_default() += 1;
                }
                if let Some(id) = &file.job_id {
                    *overlay.versions.entry(id.clone()).or_default() += 1;
                }
            }
            overlay.check = check.outline();
        }
        for (job, request, _) in lock(&self.replacements)?.active() {
            if let Some(row) = titles.row_of(job, Some(request)) {
                *overlay.replacing.entry(row).or_default() += 1;
            }
        }
        Ok(overlay)
    }

    /// Builds the rows again when a store changed since, or when they are
    /// older than [`MAX_AGE`].
    fn build_titles(&self, titles: &mut Titles) -> Result<()> {
        // One lock at a time: each guard ends with its statement.
        let jobs = lock(&self.store)?.sequence()?;
        let series = lock(&self.series_store)?.sequence()?;
        let exclusions = lock(&self.exclusions)?.sequence()?;
        let profiles = lock(&self.title_profiles)?.sequence()?;
        let stamp = [jobs, series, exclusions, profiles];
        if titles
            .built
            .is_some_and(|(built, at)| built == stamp && at.elapsed() < MAX_AGE)
        {
            return Ok(());
        }
        let bindings = self.title_bindings()?;
        let records = self.series_records()?;
        let excluded = self.exclusion_set()?;
        // The requests come first: a film imported in between is then found
        // among the versions, which win.
        let sought = self.sought_films(jobs)?;
        // The current versions, the new version each awaits, and when each
        // came in; the files are looked at once the journal is released.
        let mut read = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut store = lock(&self.store)?;
            let page = store.library_page(after.as_deref(), PAGE)?;
            for job in page.jobs {
                let pending = store
                    .pending_for(&job.request.media_key())?
                    .map(|child| (child.id, child.replacement));
                let imported_at = match titles.facts.get(&job.id) {
                    Some(facts) => facts.imported_at,
                    None => ready_at(&mut store, &job)?,
                };
                read.push((job, pending, imported_at));
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        let mut rows: Vec<Row> = Vec::new();
        let mut keys = HashMap::new();
        let mut facts = HashMap::with_capacity(read.len());
        for (job, pending, imported_at) in read {
            let known = titles.facts.get(&job.id);
            let found = self.version_facts(&bindings, &job, imported_at, known);
            facts.insert(job.id.clone(), found.clone());
            let (kind, id) = row_identity(&job.request);
            let row = *keys.entry((kind, id)).or_insert_with_key(|(kind, id)| {
                rows.push(Row::new(kind, id.clone(), &job.request));
                rows.len() - 1
            });
            rows[row].versions.push(Version {
                job,
                facts: found,
                pending,
            });
        }
        for record in records {
            let (kind, id) = row_identity(&record.plan.request);
            let row = *keys.entry((kind, id)).or_insert_with_key(|(kind, id)| {
                rows.push(Row::new(kind, id.clone(), &record.plan.request));
                rows.len() - 1
            });
            rows[row].records.push(record);
        }
        for film in sought {
            let (kind, id) = row_identity(&film.request);
            let row = *keys.entry((kind, id)).or_insert_with_key(|(kind, id)| {
                rows.push(Row::new(kind, id.clone(), &film.request));
                rows.len() - 1
            });
            let row = &mut rows[row];
            if row.versions.is_empty() {
                row.sought = Some(film);
            }
        }
        let today = crate::date::today();
        let mut sought = BTreeMap::new();
        for (index, row) in rows.iter_mut().enumerate() {
            for key in self.finish_row(row, &bindings, &excluded, &today) {
                sought.insert(key.0, (index, key.1));
            }
        }
        // The state of the job seeking each missing episode, if any.
        let wanted: BTreeSet<String> = sought.keys().cloned().collect();
        let states = lock(&self.store)?.states_for(&wanted)?;
        for (key, job) in states {
            let Some((index, number)) = sought.get(&key) else {
                continue;
            };
            let state = match job.state.as_str() {
                "wanted" => "wanted",
                "queued" | "processing" | "downloading" | "importing" => "downloading",
                _ => continue,
            };
            let row = &mut rows[*index];
            row.seeking.insert(*number, state);
            let tally = row.seasons.entry(number.0).or_default();
            if state == "wanted" {
                tally.wanted += 1;
            } else {
                tally.downloading += 1;
            }
        }
        // The page sorts by title unless asked otherwise: start there.
        rows.sort_by(by_title);
        titles.keys = rows
            .iter()
            .enumerate()
            .map(|(index, row)| ((row.kind, row.id.clone()), index))
            .collect();
        titles.owners = rows
            .iter()
            .enumerate()
            .flat_map(|(index, row)| {
                row.versions
                    .iter()
                    .map(move |version| (version.job.id.clone(), index))
            })
            .collect();
        titles.rows = rows;
        titles.facts = facts;
        titles.built = Some((stamp, Instant::now()));
        Ok(())
    }

    /// The films asked for that are neither in the library nor given up, one
    /// request each: the one furthest along, then the newest.
    fn sought_films(&self, sequence: u64) -> Result<Vec<Sought>> {
        let mut films: BTreeMap<String, Sought> = BTreeMap::new();
        for row in self.job_rows(sequence)?.rows() {
            let Some(film) = Sought::of(row) else {
                continue;
            };
            let newer = |known: &Sought| {
                (film.rank(), film.created_at, &film.job_id)
                    > (known.rank(), known.created_at, &known.job_id)
            };
            if films.get(&row.media).is_none_or(newer) {
                films.insert(row.media.clone(), film);
            }
        }
        Ok(films.into_values().collect())
    }

    /// Sorts a row's versions, counts its episodes and sums its files. It
    /// returns the media key of each followed episode that aired and that
    /// the library lacks, with its number, to look for the job seeking it.
    fn finish_row(
        &self,
        row: &mut Row,
        bindings: &BTreeMap<Title, String>,
        excluded: &Set,
        today: &str,
    ) -> Vec<(String, (u32, u32))> {
        row.versions.sort_by(|a, b| {
            let (a, b) = (&a.job, &b.job);
            (a.request.season, a.request.episode, b.created_at).cmp(&(
                b.request.season,
                b.request.episode,
                a.created_at,
            ))
        });
        row.size = row.versions.iter().map(|version| version.facts.size).sum();
        row.imported_at = row
            .versions
            .iter()
            .map(|version| version.facts.imported_at)
            .max()
            .unwrap_or(0);
        let created = row.versions.iter().map(|version| version.job.created_at);
        let tracked = row.records.iter().map(|record| record.created_at);
        let asked = row.sought.iter().map(|sought| sought.created_at);
        row.added_at = created.chain(tracked).chain(asked).min().unwrap_or(0);
        row.resolution = most_common(row.versions.iter().filter_map(|v| v.facts.resolution));
        row.profile = row
            .versions
            .first()
            .and_then(|version| version.facts.profile.clone())
            .or_else(|| {
                let kind = if row.kind == "series" {
                    "episode"
                } else {
                    row.kind
                };
                let title = Title::of(&Request {
                    kind: kind.into(),
                    title: row.title.clone(),
                    year: row.year,
                    season: 0,
                    episode: 0,
                    source_path: None,
                    source_url: None,
                    runtime_minutes: None,
                    source_numbering: None,
                    original_language: None,
                    tmdb_id: row.tmdb_id,
                });
                let binding = title.and_then(|title| bindings.get(&title));
                let captured = row.sought.as_ref().and_then(|film| film.profile.clone());
                if binding.is_none() && captured.is_some() {
                    return captured;
                }
                profiles::resolve(&self.config(), kind, None, binding.map(String::as_str))
                    .ok()
                    .map(|(name, _)| name.to_owned())
            });
        if let Some(tmdb_id) = row.tmdb_id {
            row.excluded = exclusion_of(excluded, row.kind, tmdb_id);
        }
        if row.kind != "series" {
            return Vec::new();
        }
        let held: BTreeSet<(u32, u32)> = row
            .versions
            .iter()
            .map(|version| &version.job.request)
            .filter(|request| request.kind == "episode")
            .map(|request| (request.season, request.episode))
            .collect();
        let mut planned = BTreeSet::new();
        let mut sought = Vec::new();
        for record in &row.records {
            for episode in &record.plan.episodes {
                let number = (episode.season, episode.episode);
                if !planned.insert(number) {
                    continue;
                }
                let tally = row.seasons.entry(episode.season).or_default();
                tally.total += 1;
                if held.contains(&number) || !record.episode_monitored(episode) {
                    continue;
                }
                if episode.air_date.as_deref().is_none_or(|day| day > today) {
                    tally.upcoming += 1;
                    continue;
                }
                tally.missing += 1;
                sought.push((record.episode_request(episode).media_key(), number));
            }
        }
        for number in &held {
            let tally = row.seasons.entry(number.0).or_default();
            tally.have += 1;
            if !planned.contains(number) {
                tally.total += 1;
            }
        }
        sought
    }

    /// What a version tells of its files and quality, the known facts kept
    /// when nothing they depend on changed.
    fn version_facts(
        &self,
        bindings: &BTreeMap<Title, String>,
        job: &Job,
        imported_at: u64,
        known: Option<&Facts>,
    ) -> Facts {
        let config = self.config();
        let binding = Title::of(&job.request).and_then(|title| bindings.get(&title));
        let capture = job.requester.as_ref().map(|provenance| &provenance.capture);
        let resolved = profiles::resolve(
            &config,
            &job.request.kind,
            capture,
            binding.map(String::as_str),
        )
        .ok();
        let profile = resolved.map(|(name, _)| name.to_owned());
        let release = job.release.as_ref().map(|release| release.title.clone());
        if let Some(known) = known
            && known.imports == job.imports
            && known.release == release
            && known.profile == profile
            && known.read_at.elapsed() < MAX_AGE
        {
            return known.clone();
        }
        let mut size = 0;
        let mut present = !job.imports.is_empty();
        for file in &job.imports {
            match storage::during(Root::Library, || fs::symlink_metadata(file)) {
                Ok(metadata) if metadata.is_file() => size += metadata.len(),
                _ => present = false,
            }
        }
        let judge = resolved.map(|(_, profile)| profile);
        let assessment = judge.and_then(|profile| assess_current(profile, job));
        let attributes = assessment.as_ref().map(|assessment| &assessment.attributes);
        let cutoff = judge
            .zip(assessment.as_ref())
            .map(|(profile, assessment)| profile.cutoff_reached(assessment));
        Facts {
            imports: job.imports.clone(),
            release,
            profile,
            read_at: Instant::now(),
            imported_at,
            size,
            present,
            resolution: attributes.and_then(|attributes| attributes.resolution),
            source: attributes.and_then(|attributes| attributes.source.clone()),
            codec: attributes.and_then(|attributes| attributes.codec.clone()),
            languages: attributes
                .map(|attributes| attributes.languages.clone())
                .unwrap_or_default(),
            cutoff,
        }
    }

    /// Every title profile binding.
    fn title_bindings(&self) -> Result<BTreeMap<Title, String>> {
        let mut bindings = BTreeMap::new();
        let mut store = lock(&self.title_profiles)?;
        let mut after: Option<Title> = None;
        loop {
            let (page, next) = store.page(after.as_ref(), PAGE)?;
            for binding in page {
                bindings.insert(binding.title, binding.profile);
            }
            match next {
                Some(next) => after = Some(next),
                None => return Ok(bindings),
            }
        }
    }

    /// Every tracked series scope, with its catalog.
    fn series_records(&self) -> Result<Vec<Record>> {
        let mut records = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut series = lock(&self.series_store)?;
            let page = series.page(after.as_deref(), PAGE)?;
            for summary in &page.series {
                if let Some(id) = summary.get("id").and_then(Value::as_str)
                    && let Some(record) = series.get(id)?
                {
                    records.push(record);
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(records),
            }
        }
    }

    /// One title: its row, its current versions, its episodes and tracked
    /// scopes, the exclusions, damaged files and replacements that concern
    /// it, and the history of the film or of the episode the query names
    /// (`season=N&episode=M`). `None` when Mynou knows nothing of it.
    pub fn library_title(&self, kind: &str, id: &str, query: &str) -> Result<Option<Value>> {
        let episode = episode_query(query)?;
        let Some(kind) = KINDS.into_iter().find(|known| *known == kind) else {
            return Ok(None);
        };
        if !valid_id(id) || (episode.is_some() && kind != "series") {
            return Ok(None);
        }
        let mut titles = self.titles_within()?;
        self.build_titles(&mut titles)?;
        let overlay = self.title_overlay(&titles)?;
        let found = titles.keys.get(&(kind, id.to_owned())).copied();
        let tmdb_id = id.parse::<u64>().ok();
        // The film or episode whose history is told.
        let told = match (kind, episode) {
            ("movie", _) => found
                .and_then(|row| titles.rows[row].request().cloned())
                .or_else(|| tmdb_id.map(|tmdb_id| synthetic("movie", tmdb_id, (0, 0)))),
            ("series", Some(number)) => found
                .and_then(|row| episode_version(&titles.rows[row], number))
                .map(|version| version.job.request.clone())
                .or_else(|| tmdb_id.map(|tmdb_id| synthetic("episode", tmdb_id, number))),
            _ => None,
        };
        let history = match &told {
            Some(request) => self.title_history(&request.media_key())?,
            None => Vec::new(),
        };
        let Some(index) = found else {
            // A film given up: its jobs tell its state.
            let Some(newest) = history.first().filter(|_| kind == "movie") else {
                return Ok(None);
            };
            let mut value = Value::object();
            value.insert("kind", kind);
            value.insert("id", id);
            value.insert("title", Value::Null);
            value.insert("request", title_request(&newest.request));
            value.insert("state", newest.state.clone());
            for name in ["versions", "episodes", "series", "exclusions", "damaged"] {
                value.insert(name, Value::Array(Vec::new()));
            }
            value.insert("replacements", Value::Array(Vec::new()));
            let jobs = history.iter().map(public_job).collect();
            value.insert("history", Value::Array(jobs));
            value.insert("check", overlay.check);
            return Ok(Some(value));
        };
        let healths = titles.healths(&overlay);
        let row = &titles.rows[index];
        let excluded = self.exclusion_set()?;
        let ids: BTreeSet<&str> = row
            .versions
            .iter()
            .map(|version| version.job.id.as_str())
            .collect();
        let mut value = Value::object();
        value.insert("kind", kind);
        value.insert("id", id);
        value.insert("title", row.json(&healths[index]));
        value.insert("request", row.request().map_or(Value::Null, title_request));
        value.insert(
            "state",
            match &row.sought {
                Some(sought) => sought.job_state.as_str(),
                None if row.versions.is_empty() => "tracked",
                None => "library",
            },
        );
        let versions = row.versions.iter().map(|version| {
            let damaged = overlay.versions.get(&version.job.id).copied().unwrap_or(0);
            version_json(version, damaged)
        });
        value.insert("versions", Value::Array(versions.collect()));
        value.insert("episodes", Value::Array(episodes_json(row, &excluded)));
        let records = row.records.iter().map(|record| {
            let mut value = Value::object();
            value.insert("id", record.id.clone());
            value.insert("season", record.plan.request.season);
            value.insert("monitored", record.monitored);
            value.insert("include_specials", record.include_specials);
            value.insert("start_date", optional(record.start_date.as_deref()));
            value.insert("checked_at", record.checked_at.to_string());
            value.insert("next_check_at", record.next_check_at.to_string());
            value.insert("last_error", label(record.last_error.as_deref(), 2_048));
            value
        });
        value.insert("series", Value::Array(records.collect()));
        let scoped = excluded
            .iter()
            .filter(|exclusion| {
                let film = matches!(exclusion.scope.kind, exclusions::Kind::Movie);
                row.tmdb_id == Some(exclusion.scope.tmdb_id) && film == (kind == "movie")
            })
            .map(|exclusion| exclusion.to_json());
        value.insert("exclusions", Value::Array(scoped.collect()));
        let damaged = lock(&self.library_check)?.findings_of(|file| {
            let request = file.media.as_ref().map(|media| media.request());
            titles.row_of(file.job_id.as_deref(), request.as_ref()) == Some(index)
        });
        value.insert("damaged", Value::Array(damaged));
        let mut replacements = Vec::new();
        for (job, request, status) in lock(&self.replacements)?.active() {
            if job.is_some_and(|job| ids.contains(job))
                || titles.row_of(None, Some(request)) == Some(index)
            {
                let mut item = Value::object();
                item.insert("job_id", job.map_or(Value::Null, Value::from));
                item.insert("season", request.season);
                item.insert("episode", request.episode);
                item.insert("status", status);
                replacements.push(item);
            }
        }
        value.insert("replacements", Value::Array(replacements));
        let jobs = history.iter().map(public_job).collect();
        value.insert("history", Value::Array(jobs));
        value.insert("check", overlay.check);
        Ok(Some(value))
    }

    /// The jobs of one film or episode, newest first.
    fn title_history(&self, media_key: &str) -> Result<Vec<Job>> {
        let (mut jobs, _) = lock(&self.store)?.media_page(media_key, None, PAGE)?;
        jobs.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
        jobs.truncate(HISTORY);
        Ok(jobs)
    }

    /// Upgrades a current version to the release the owner chose from a
    /// search. Nothing is deleted: the new version takes the place of the
    /// current one only once it is imported, as every upgrade does.
    pub fn upgrade_to(&self, id: &str, candidate_id: &str) -> Result<Job> {
        if self.read_only {
            return Err("Read-only preview cannot record a chosen release".into());
        }
        let job = {
            let mut store = lock(&self.store)?;
            let job = store.get(id)?.ok_or("Unknown library entry")?;
            if job.state != "ready" || !store.is_library_tip(id)? {
                return Err("Only the current version of a title can be upgraded".into());
            }
            job
        };
        self.refuse_excluded(&job.request)?;
        let config = self.configuration_for(&job)?;
        let mut request = job.request.clone();
        request.source_path = None;
        request.source_url = None;
        let (selected, _) = integrations::pick_release_before(
            &config,
            &request,
            candidate_id,
            Instant::now() + Duration::from_secs(90),
        )?;
        if job.acquisition_url.as_deref() == Some(&selected.url) {
            return Err("This release is the current version already".into());
        }
        request.source_url = Some(selected.url);
        let release = RecordedRelease {
            source_id: selected.source_id,
            size_bytes: selected.size_bytes,
            title: selected.title,
            profile: selected.profile,
        };
        lock(&self.store)?.submit_upgrade(&job.id, request, release)
    }

    /// What the files of a current version hold, read from the files
    /// themselves: container, length, video and audio tracks; and the
    /// languages of the subtitles beside them.
    pub fn library_media(&self, id: &str) -> Result<Value> {
        let job = lock(&self.store)?.get(id)?.ok_or("Unknown library entry")?;
        if job.state != "ready" {
            return Err("Only a version in the library has files to read".into());
        }
        let files = job
            .imports
            .iter()
            .take(MAX_MEDIA_FILES)
            .map(|path| media_json(path));
        let subtitles = job.subtitles.iter().map(|path| subtitle_json(path));
        let mut value = Value::object();
        value.insert("id", job.id.clone());
        value.insert("files", Value::Array(files.collect()));
        value.insert("subtitles", Value::Array(subtitles.collect()));
        Ok(value)
    }
}

/// A film or episode request that only names its identity.
fn synthetic(kind: &str, tmdb_id: u64, (season, episode): (u32, u32)) -> Request {
    Request {
        kind: kind.into(),
        title: "-".into(),
        year: 0,
        season,
        episode,
        source_path: None,
        source_url: None,
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
        tmdb_id: Some(tmdb_id),
    }
}

/// What a page shows of a title's request: its kind, name, year and identity.
fn title_request(request: &Request) -> Value {
    let mut value = Value::object();
    value.insert("kind", row_kind(&request.kind));
    value.insert("title", report_text(&request.title, 1_024));
    value.insert("year", request.year);
    value.insert("tmdb_id", number(request.tmdb_id));
    value
}

fn strings(values: &[String]) -> Value {
    Value::Array(values.iter().map(|value| value.clone().into()).collect())
}

fn version_json(version: &Version, damaged: u32) -> Value {
    let (job, facts) = (&version.job, &version.facts);
    let mut value = Value::object();
    value.insert("id", job.id.clone());
    value.insert("kind", job.request.kind.clone());
    value.insert("season", job.request.season);
    value.insert("episode", job.request.episode);
    value.insert("monitored", job.monitored);
    value.insert("imports", strings(&job.imports));
    value.insert("subtitles", strings(&job.subtitles));
    value.insert("size_bytes", Value::Number(facts.size as f64));
    value.insert("present", facts.present);
    let release = job.release.as_ref().map(|r| report_text(&r.title, 2_048));
    value.insert("release_title", release.map_or(Value::Null, Value::String));
    let resolution = facts.resolution.map_or(Value::Null, Value::from);
    value.insert("resolution", resolution);
    value.insert("source", optional(facts.source.as_deref()));
    value.insert("codec", optional(facts.codec.as_deref()));
    value.insert("languages", strings(&facts.languages));
    value.insert("profile", optional(facts.profile.as_deref()));
    value.insert(
        "cutoff",
        match facts.cutoff {
            Some(true) => "reached",
            Some(false) => "below",
            None => "unknown",
        },
    );
    value.insert("adopted", adopted(job));
    value.insert(
        "baseline_required",
        job.release.is_none() && job.shared_file.is_none(),
    );
    value.insert("shared", job.shared_file.is_some());
    let pending = version.pending.as_ref();
    value.insert(
        "pending_id",
        pending.map_or(Value::Null, |(id, _)| id.clone().into()),
    );
    let replacing = pending.is_some_and(|(_, replacing)| *replacing);
    value.insert("pending_replacement", replacing);
    value.insert("damaged", damaged);
    value.insert("created_at", job.created_at.to_string());
    value.insert("imported_at", facts.imported_at.to_string());
    value
}

/// A series' episodes, catalogued or in the library, each with its state:
/// `have`, `missing`, `wanted`, `downloading`, `upcoming` or `unfollowed`.
fn episodes_json(row: &Row, excluded: &Set) -> Vec<Value> {
    let today = crate::date::today();
    let today = today.as_str();
    let mut episodes = BTreeMap::new();
    let held: BTreeMap<(u32, u32), &Version> = row
        .versions
        .iter()
        .filter(|version| version.job.request.kind == "episode")
        .map(|version| {
            let request = &version.job.request;
            ((request.season, request.episode), version)
        })
        .collect();
    for record in &row.records {
        for episode in &record.plan.episodes {
            let number = (episode.season, episode.episode);
            if episodes.contains_key(&number) {
                continue;
            }
            let monitored = record.episode_monitored(episode);
            let state = if held.contains_key(&number) {
                "have"
            } else if !monitored {
                "unfollowed"
            } else if episode.air_date.as_deref().is_none_or(|day| day > today) {
                "upcoming"
            } else {
                row.seeking.get(&number).copied().unwrap_or("missing")
            };
            let mut value = Value::object();
            value.insert("season", episode.season);
            value.insert("episode", episode.episode);
            value.insert("title", report_text(&episode.title, 1_024));
            value.insert("air_date", optional(episode.air_date.as_deref()));
            value.insert(
                "runtime_minutes",
                episode.runtime_minutes.map_or(Value::Null, Value::from),
            );
            value.insert("monitored", monitored);
            let request = record.episode_request(episode);
            value.insert("excluded", excluded.covering(&request).is_some());
            value.insert("state", state);
            episodes.insert(number, value);
        }
    }
    for (number, version) in &held {
        let value = episodes.entry(*number).or_insert_with(|| {
            let mut value = Value::object();
            value.insert("season", number.0);
            value.insert("episode", number.1);
            value.insert("title", Value::Null);
            value.insert("air_date", Value::Null);
            value.insert("runtime_minutes", Value::Null);
            value.insert("monitored", false);
            let excluded = excluded.covering(&version.job.request).is_some();
            value.insert("excluded", excluded);
            value.insert("state", "have");
            value
        });
        value.insert("job_id", version.job.id.clone());
    }
    episodes.into_values().collect()
}

/// What one file holds, or why it could not be read.
fn media_json(path: &str) -> Value {
    let mut value = Value::object();
    value.insert("path", path);
    let file = Path::new(path);
    if !regular_file(file) {
        value.insert("error", "The file is missing");
        return value;
    }
    let media = match crate::media::analyze(file) {
        Ok(media) => media,
        Err(error) => {
            value.insert("error", report_text(&error, 512));
            return value;
        }
    };
    value.insert("size_bytes", Value::Number(media.size_bytes as f64));
    value.insert("container", media.container);
    value.insert(
        "duration_seconds",
        media.duration_seconds.map_or(Value::Null, Value::Number),
    );
    let video = media.video_streams.iter().map(|stream| {
        let mut value = Value::object();
        value.insert("codec", report_text(&stream.codec, 64));
        value.insert("width", stream.width.map_or(Value::Null, Value::from));
        value.insert("height", stream.height.map_or(Value::Null, Value::from));
        value.insert("language", label(stream.language.as_deref(), 64));
        value
    });
    value.insert("video", Value::Array(video.collect()));
    let audio = media.audio_streams.iter().map(|stream| {
        let mut value = Value::object();
        value.insert("codec", report_text(&stream.codec, 64));
        let channels = stream.channels.map(u32::from);
        value.insert("channels", channels.map_or(Value::Null, Value::from));
        value.insert("language", label(stream.language.as_deref(), 64));
        value.insert("title", label(stream.title.as_deref(), 256));
        value.insert("default", stream.default);
        value
    });
    value.insert("audio", Value::Array(audio.collect()));
    value
}

/// The language and flags of a subtitle under its sidecar name, such as
/// `Name.en.srt`, `Name.fr.forced.srt` or `Name.en.sdh.srt`.
fn subtitle_json(path: &str) -> Value {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut tags: Vec<&str> = name.rsplit('.').skip(1).take(3).collect();
    let sdh = tags.first() == Some(&"sdh");
    if sdh {
        tags.remove(0);
    }
    let forced = tags.first() == Some(&"forced");
    if forced {
        tags.remove(0);
    }
    let language = tags
        .first()
        .filter(|tag| (2..=3).contains(&tag.len()))
        .filter(|tag| tag.bytes().all(|byte| byte.is_ascii_alphabetic()))
        .map_or(Value::Null, |tag| tag.to_ascii_lowercase().into());
    let mut value = Value::object();
    value.insert("path", path);
    value.insert("language", language);
    value.insert("forced", forced);
    value.insert("sdh", sdh);
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<TitleQuery> {
        TitleQuery::parse(text)
    }

    #[test]
    fn a_title_query_reads_each_field_once_and_refuses_the_rest() {
        let query = parse("").unwrap();
        assert_eq!((query.sort.as_str(), query.descending), ("title", false));
        assert_eq!((query.offset, query.limit), (0, 100));
        let query = parse(
            "kind=series&q=%20Some%20Show&state=missing&profile=hd&resolution=1080\
             &followed=true&on_disk=false&sort=size&offset=20&limit=500",
        )
        .unwrap();
        assert_eq!(query.kind.as_deref(), Some("series"));
        assert_eq!(query.text, "some show");
        assert_eq!(query.state.as_deref(), Some("missing"));
        assert_eq!(query.profile.as_deref(), Some("hd"));
        assert_eq!(query.resolution.as_deref(), Some("1080"));
        assert_eq!((query.followed, query.on_disk), (Some(true), Some(false)));
        assert!(query.descending, "sizes sort largest first");
        assert_eq!((query.offset, query.limit), (20, 500));
        assert!(!parse("sort=added&order=asc").unwrap().descending);
        assert!(parse("sort=title&order=desc").unwrap().descending);
        for invalid in [
            "kind=book",
            "kind=movie&kind=series",
            "state=lost",
            "resolution=480",
            "followed=yes",
            "sort=rating",
            "order=up",
            "limit=0",
            "limit=501",
            "offset=-1",
            "offset=12345678",
            "profile=",
            "unknown=1",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
        assert_eq!(episode_query("season=2&episode=3").unwrap(), Some((2, 3)));
        assert_eq!(episode_query("").unwrap(), None);
        for invalid in [
            "season=1",
            "season=1&episode=0",
            "season=x&episode=1",
            "page=1",
        ] {
            assert!(episode_query(invalid).is_err(), "{invalid}");
        }
    }

    fn request(kind: &str, title: &str, tmdb_id: Option<u64>) -> Request {
        let mut request = synthetic(kind, 1, (0, 0));
        request.title = title.into();
        request.year = 2020;
        request.tmdb_id = tmdb_id;
        request
    }

    #[test]
    fn episodes_share_their_series_row_and_titles_without_identity_a_digest() {
        let mut episode = request("episode", "Some Show", Some(77));
        episode.season = 1;
        episode.episode = 2;
        assert_eq!(row_identity(&episode), ("series", "77".into()));
        assert_eq!(
            row_identity(&request("movie", "A Film", Some(5))),
            ("movie", "5".into())
        );
        let (kind, id) = row_identity(&request("movie", "A  Film", None));
        assert_eq!(kind, "movie");
        assert!(valid_id(&id), "{id}");
        assert_eq!(row_identity(&request("movie", "a film", None)).1, id);
        let (kind, other) = row_identity(&request("file", "A Film", Some(5)));
        assert_eq!(kind, "file");
        assert_ne!(other, id);
        for invalid in [
            "",
            "0",
            "012",
            "t123",
            "tzzzzzzzzzzzzzzzz",
            "12345678901234567",
        ] {
            assert!(!valid_id(invalid), "{invalid}");
        }
    }

    #[test]
    fn rows_are_classed_by_resolution_and_sidecars_by_language() {
        assert_eq!(resolution_class(Some(2160)), "2160");
        assert_eq!(resolution_class(Some(1080)), "1080");
        assert_eq!(resolution_class(Some(720)), "720");
        assert_eq!(resolution_class(Some(576)), "sd");
        assert_eq!(resolution_class(None), "unknown");
        assert_eq!(most_common([720, 1080, 1080, 720].into_iter()), Some(1080));
        assert_eq!(most_common([720, 720, 1080].into_iter()), Some(720));
        assert_eq!(most_common(std::iter::empty()), None);
        let subtitle = subtitle_json("/library/A Film (2020)/A Film (2020).fr.forced.srt");
        assert_eq!(subtitle.get("language").and_then(Value::as_str), Some("fr"));
        assert_eq!(subtitle.get("forced"), Some(&Value::Bool(true)));
        assert_eq!(subtitle.get("sdh"), Some(&Value::Bool(false)));
        let subtitle = subtitle_json("/library/A Film (2020)/A Film (2020).en.sdh.srt");
        assert_eq!(subtitle.get("language").and_then(Value::as_str), Some("en"));
        assert_eq!(subtitle.get("sdh"), Some(&Value::Bool(true)));
        let bare = subtitle_json("/library/A Film (2020)/A Film (2020).srt");
        assert_eq!(bare.get("language"), Some(&Value::Null));
    }

    #[test]
    fn health_tells_the_first_thing_to_fix() {
        let mut health = Health::default();
        assert_eq!(
            (health.label(), health.cutoff(), health.busy()),
            ("ok", "unknown", None)
        );
        health.files = 2;
        health.reached = 2;
        assert!(health.on_disk());
        assert_eq!(health.cutoff(), "reached");
        health.below = 1;
        assert_eq!((health.label(), health.cutoff()), ("upgrade", "below"));
        health.episodes.missing = 3;
        health.episodes.downloading = 1;
        assert_eq!(
            (health.label(), health.busy()),
            ("missing_episodes", Some("download"))
        );
        assert!(!health.wanted());
        health.missing_files = 1;
        assert!(!health.on_disk());
        assert_eq!(health.label(), "missing_files");
        health.pending = 1;
        assert_eq!(health.busy(), Some("upgrade"));
        health.replacing = 1;
        health.damaged = 1;
        assert_eq!(
            (health.label(), health.busy()),
            ("damaged", Some("replacement"))
        );
    }
}
