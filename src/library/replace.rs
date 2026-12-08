//! Replacing damaged files, at the owner's request only: a film, an
//! episode, a season or a whole series.
//!
//! A control names the files and returns at once; the work goes on in the
//! background, one file at a time. Each file is checked first
//! ([`crate::media::integrity`]): those of a season or a series are replaced
//! only when found damaged, a film or an episode named alone always is.
//! A file Mynou does not know is adopted where it is, so that its
//! replacement can take its place. Then a release is chosen as an upgrade's
//! is, except that the same quality is enough
//! ([`integrations::select_replacement_before`]); the episodes of one season
//! try a season pack first. The new version downloads, is checked again,
//! and is imported as any upgrade: it takes the old file's place only once
//! it is complete and verified, and a failure or a cancel leaves the old
//! file as it is. A new version that failed once its download was complete,
//! for a reason other than its release, is queued again instead of a search:
//! it imports what the download client still holds. A release an earlier
//! attempt failed with for such a reason stays a candidate: neither refused
//! nor taken for the release the damaged file came from.
use super::check::file_json;
use super::files::{self, File, Media, Title};
use crate::{
    Result,
    engine::{Engine, lock},
    exclusions,
    integrations::{self, Replacing},
    json::Value,
    media::integrity,
    pack::Damaged,
    selection::{Assessment, Profile},
    store::{self, Job, RecordedRelease, Request},
};
use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Items one control names at most.
const MAX_ITEMS: usize = 100;
/// Entries the list keeps; the oldest settled ones are forgotten first.
const MAX_ENTRIES: usize = 2_000;
/// Time one search, or one season pack search, may take.
const SEARCH_TIME: Duration = Duration::from_secs(90);
/// Pages of 200 jobs of one title read for a new version to retry.
const MAX_MEDIA_PAGES: usize = 50;
/// Fields an item may hold.
const ITEM_FIELDS: [&str; 9] = [
    "job_id",
    "kind",
    "tmdb_id",
    "season",
    "episode",
    "title",
    "year",
    "path",
    "release_title",
];

/// A file to replace.
#[derive(Clone, Debug)]
struct Target {
    /// The film or episode, without a source.
    request: Request,
    path: PathBuf,
    /// The current library entry whose import the file is.
    job_id: Option<String>,
    /// What the owner says a file Mynou does not know came from.
    release_title: Option<String>,
    /// Named with the other files of a season or a series: replaced only
    /// when found damaged, and a season pack may replace it.
    grouped: bool,
}

/// One file of the replacement list.
#[derive(Clone)]
struct Entry {
    id: u64,
    /// The control that asked for it.
    control: u64,
    target: Target,
    status: &'static str,
    detail: Option<String>,
    damage: Option<Value>,
    /// The library entry the replacement takes the place of.
    parent_id: Option<String>,
    replacement_id: Option<String>,
    release_title: Option<String>,
    /// A season pack was looked for.
    pack_tried: bool,
    updated_at: u64,
}

/// The replacements the owner asked for since the service started.
#[derive(Default)]
pub(crate) struct Replacements {
    next: u64,
    controls: u64,
    entries: VecDeque<Entry>,
}

// The states of an entry.
const WAITING: &str = "waiting";
const CHECKING: &str = "checking";
const TO_SEARCH: &str = "to_search";
const SEARCHING: &str = "searching";
const QUEUED: &str = "queued";
const SOUND: &str = "sound";
const NO_RELEASE: &str = "no_release";
const PENDING: &str = "pending";
const EXCLUDED: &str = "excluded";
const FAILED: &str = "failed";
const CANCELLED: &str = "cancelled";

impl Replacements {
    /// The library entry and the film or episode of each replacement still
    /// on its way, with its status.
    pub(super) fn active(&self) -> impl Iterator<Item = (Option<&str>, &Request, &'static str)> {
        self.entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry.status,
                    WAITING | CHECKING | TO_SEARCH | SEARCHING | QUEUED
                )
            })
            .map(|entry| {
                let target = &entry.target;
                (target.job_id.as_deref(), &target.request, entry.status)
            })
    }

    /// Whether a replacement on its way names a file below `folder`, or an
    /// episode of a series `series` holds the TMDB identifier of.
    pub(super) fn busy_with(&self, folder: &Path, series: &BTreeSet<u64>) -> bool {
        self.entries.iter().any(|entry| {
            let target = &entry.target;
            matches!(
                entry.status,
                WAITING | CHECKING | TO_SEARCH | SEARCHING | QUEUED
            ) && (target.path.starts_with(folder)
                || (target.request.kind == "episode"
                    && target
                        .request
                        .tmdb_id
                        .is_some_and(|id| series.contains(&id))))
        })
    }

    /// Names the files below `from` by their place below `to`, the folder's
    /// new name.
    pub(super) fn moved(&mut self, from: &Path, to: &Path) {
        for entry in &mut self.entries {
            if let Some(path) = crate::organizer::moved_path(&entry.target.path, from, to) {
                entry.target.path = path;
            }
        }
    }

    /// Adds the entries of one control, forgetting the oldest settled ones
    /// past [`MAX_ENTRIES`]. A file already on its way keeps its entry.
    fn add(&mut self, targets: Vec<(Target, Option<&'static str>)>) -> Result<Vec<u64>> {
        self.controls += 1;
        let mut ids = Vec::with_capacity(targets.len());
        for (target, status) in targets {
            if let Some(entry) = self
                .entries
                .iter()
                .find(|entry| entry.target.path == target.path && open(entry.status))
            {
                ids.push(entry.id);
                continue;
            }
            while self.entries.len() >= MAX_ENTRIES {
                let Some(at) = self.entries.iter().position(|entry| !open(entry.status)) else {
                    return Err("Replacements: the list is full; wait for some to finish".into());
                };
                self.entries.remove(at);
            }
            self.next += 1;
            self.entries.push_back(Entry {
                id: self.next,
                control: self.controls,
                parent_id: target.job_id.clone(),
                target,
                status: status.unwrap_or(WAITING),
                detail: status.map(|_| "The title is on the exclusion list".to_owned()),
                damage: None,
                replacement_id: None,
                release_title: None,
                pack_tried: false,
                updated_at: store::now(),
            });
            ids.push(self.next);
        }
        Ok(ids)
    }

    fn get(&mut self, id: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.id == id)
    }

    /// Settles the entry `id`, unless it was cancelled meanwhile.
    fn settle(&mut self, id: u64, status: &'static str, detail: Option<String>) {
        if let Some(entry) = self.get(id)
            && entry.status != CANCELLED
        {
            entry.status = status;
            entry.detail = detail;
            entry.updated_at = store::now();
        }
    }
}

/// Whether an entry still waits for its check or its search.
fn open(status: &str) -> bool {
    matches!(status, WAITING | CHECKING | TO_SEARCH | SEARCHING)
}

/// What an item names.
enum Item {
    Job(String),
    Title {
        title: Title,
        /// An episode, or a film, named alone.
        single: Option<u32>,
        path: Option<String>,
        release_title: Option<String>,
    },
}

fn number(value: &Value, key: &str, max: u64) -> Result<Option<u32>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(found) => found
            .as_u64()
            .filter(|n| *n <= max)
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("Replacements: {key} must be 0 to {max}")),
    }
}

fn text(value: &Value, key: &str) -> Result<Option<String>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(found) => found
            .as_str()
            .filter(|text| !text.trim().is_empty() && text.len() <= 4_096 && !text.contains('\0'))
            .map(|text| Some(text.to_owned()))
            .ok_or_else(|| format!("Replacements: {key} must be a non-empty string")),
    }
}

impl Item {
    fn from_json(value: &Value) -> Result<Self> {
        let fields = value
            .as_object()
            .ok_or("Replacements: each item must be a JSON object")?;
        if fields
            .keys()
            .any(|key| !ITEM_FIELDS.contains(&key.as_str()))
        {
            return Err("Replacements: unknown item field".into());
        }
        if let Some(id) = value.get("job_id") {
            if fields.len() > 1 {
                return Err("Replacements: job_id names the file alone".into());
            }
            let id = id
                .as_str()
                .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("Replacements: job_id must be a library entry id")?;
            return Ok(Self::Job(id.to_owned()));
        }
        let kind = value
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("Replacements: kind must be movie, episode, season or series")?;
        let tmdb_id = value
            .get("tmdb_id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0 && *id <= 9_007_199_254_740_991)
            .ok_or("Replacements: tmdb_id must be a positive integer")?;
        let season = number(value, "season", 9_999)?;
        let episode = number(value, "episode", 99_999)?;
        let year = number(value, "year", 9_999)?.unwrap_or(0);
        let name = text(value, "title")?.map(|title| (title, year));
        let path = text(value, "path")?;
        let release_title = text(value, "release_title")?;
        let (series, single, season) = match kind {
            "movie" if season.is_none() && episode.is_none() => (false, Some(0), None),
            "episode" => match (season, episode) {
                (Some(season), Some(episode)) if episode > 0 => (true, Some(episode), Some(season)),
                _ => return Err("Replacements: an episode needs its season and episode".into()),
            },
            "season" if season.is_some() && episode.is_none() => (true, None, season),
            "series" if season.is_none() && episode.is_none() => (true, None, None),
            "movie" | "season" | "series" => {
                return Err(
                    "Replacements: a film takes no numbers, a season its season, a series none"
                        .into(),
                );
            }
            _ => return Err("Replacements: kind must be movie, episode, season or series".into()),
        };
        if single.is_none() && (path.is_some() || release_title.is_some()) {
            return Err("Replacements: path and release_title name one film or episode".into());
        }
        Ok(Self::Title {
            title: Title {
                kind: if series { "series" } else { "movie" }.into(),
                tmdb_id,
                season,
                name,
            },
            single,
            path,
            release_title,
        })
    }
}

/// The entries of a control: `items`, 1 to [`MAX_ITEMS`].
fn items(value: &Value) -> Result<Vec<Item>> {
    let items = value
        .get("items")
        .and_then(Value::as_array)
        .ok_or("Replacements: items must be an array")?;
    if items.is_empty() || items.len() > MAX_ITEMS {
        return Err(format!("Replacements: 1 to {MAX_ITEMS} items per call"));
    }
    items.iter().map(Item::from_json).collect()
}

/// The request of a library entry, without its source.
fn bare(request: &Request) -> Request {
    let mut request = request.clone();
    request.source_path = None;
    request.source_url = None;
    request
}

/// How `profile` judges the file of `parent`: by the release it came from,
/// else by its name, the way a release name tells a quality.
fn floor(profile: &Profile, parent: &Job, request: &Request) -> Assessment {
    let name = parent
        .release
        .as_ref()
        .map(|release| release.title.clone())
        .or_else(|| {
            let file = Path::new(parent.imports.first()?);
            Some(file.file_stem()?.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    profile.assess_with_runtime(
        &name,
        &request.title,
        None,
        Some(1),
        request.runtime_minutes,
        request.original_language.as_deref(),
    )
}

impl Engine {
    /// The files `item` names, with why some are left out. A known file must
    /// be the current version of its film or episode; another must be a
    /// video file in a folder inside the library folder of its kind.
    fn targets(&self, item: &Item) -> Result<(Vec<Target>, Vec<Value>)> {
        let config = self.config();
        let (title, single, path, release_title) = match item {
            Item::Job(id) => {
                let job = {
                    let mut store = lock(&self.store)?;
                    let job = store
                        .get(id)?
                        .ok_or("Replacements: unknown library entry")?;
                    if !store.is_library_tip(id)? {
                        return Err(
                            "Replacements: only a current library version is replaced".into()
                        );
                    }
                    job
                };
                let [file] = job.imports.as_slice() else {
                    return Err("Replacements: the entry has no single file to replace".into());
                };
                if job.state != "ready"
                    || !matches!(job.request.kind.as_str(), "movie" | "episode")
                    || job.shared_file.is_some()
                {
                    return Err(
                        "Replacements: only the file of one film or one episode is replaced".into(),
                    );
                }
                return Ok((
                    vec![Target {
                        request: bare(&job.request),
                        path: PathBuf::from(file),
                        job_id: Some(job.id.clone()),
                        release_title: None,
                        grouped: false,
                    }],
                    Vec::new(),
                ));
            }
            Item::Title {
                title,
                single,
                path,
                release_title,
            } => (title, *single, path, release_title),
        };
        let index = self.library_index(Some(title))?;
        let mut listed = files::title_files(&config, &index, title);
        let movie = title.kind == "movie";
        let root = if movie {
            &config.movies_root
        } else {
            &config.series_root
        };
        if let Some(path) = path {
            let path = PathBuf::from(path);
            if !listed.iter().any(|file| file.path == path) {
                super::adoptable_file(root, &path)
                    .map_err(|error| error.replace("Adoption:", "Replacements:"))?;
                listed.push(File {
                    path: path.clone(),
                    job_id: None,
                    media: None,
                });
            }
            listed.retain(|file| file.path == path);
        }
        let mut targets: Vec<Target> = Vec::new();
        let mut skipped = Vec::new();
        let mut several = false;
        for file in listed {
            let media = match (&file.media, single) {
                (Some(media), _) => media.clone(),
                // A file named by path takes the title of the item.
                (None, Some(episode)) if path.is_some() => {
                    let (name, year) = title
                        .name
                        .clone()
                        .ok_or("Replacements: title is required for a file Mynou does not know")?;
                    let mut media = Media {
                        kind: if movie { "movie" } else { "episode" }.into(),
                        tmdb_id: title.tmdb_id,
                        title: name,
                        year,
                        season: title.season.unwrap_or(0),
                        episode,
                    };
                    if !movie
                        && files::episode_number(&file.path).is_some_and(|number| {
                            (number.season, number.episode) != (media.season, episode)
                        })
                    {
                        return Err("Replacements: the file name names another episode".into());
                    }
                    media.episode = episode;
                    media
                }
                (None, _) => {
                    if single.is_none() {
                        skipped.push(skip(&file, "the name tells no episode number"));
                    }
                    continue;
                }
            };
            if single.is_some_and(|episode| !movie && media.episode != episode) {
                continue;
            }
            let request = match &file.job_id {
                Some(id) => {
                    let job = lock(&self.store)?.get(id)?;
                    match job {
                        Some(job) => bare(&job.request),
                        None => media.request(),
                    }
                }
                None => media.request(),
            };
            // One file per film or episode: the one the library keeps, else
            // the only one there is.
            let key = request.media_key();
            if let Some(at) = targets.iter().position(|t| t.request.media_key() == key) {
                several |= targets[at].job_id.is_none() && file.job_id.is_none();
                if targets[at].job_id.is_none() && file.job_id.is_some() {
                    let other = std::mem::replace(
                        &mut targets[at],
                        target(request, &file, release_title, single.is_none()),
                    );
                    skipped.push(skip_path(
                        &other.path,
                        "the library keeps another file for it",
                    ));
                } else {
                    skipped.push(skip(&file, "the library keeps another file for it"));
                }
                continue;
            }
            targets.push(target(request, &file, release_title, single.is_none()));
        }
        if single.is_some() {
            if targets.is_empty() {
                return Err(if movie {
                    "Replacements: no file of this film was found in the library".into()
                } else {
                    "Replacements: no file of this episode was found in the library".into()
                });
            }
            if several && path.is_none() && targets[0].job_id.is_none() {
                return Err(
                    "Replacements: several files could be this one; name it with path".into(),
                );
            }
        }
        // A file the library keeps for another title is left alone.
        let mut kept = Vec::new();
        for target in targets {
            let media = target.request.media_key();
            let current = lock(&self.store)?.current_media_job(&media)?;
            let other = current.as_ref().filter(|job| {
                super::imported(job)
                    && !job
                        .imports
                        .iter()
                        .any(|import| names_file(Path::new(import), &target.path))
            });
            if let Some(job) = other {
                if single.is_some() {
                    return Err(format!(
                        "Replacements: the library keeps another file for this title: {}",
                        job.imports.join(", ")
                    ));
                }
                skipped.push(skip_path(
                    &target.path,
                    "the library keeps another file for it",
                ));
                continue;
            }
            kept.push(target);
        }
        Ok((kept, skipped))
    }

    /// Queues the replacement of the files `items` name, or with `preview`
    /// only tells which files they are. An excluded film or episode named
    /// alone, or an excluded season or series, is refused with an
    /// `Excluded:` error; an excluded episode of a season is listed as such.
    fn replace(&self, items: &[Item], preview: bool) -> Result<Value> {
        if !preview {
            if self.read_only {
                return Err("Replacements: read-only preview".into());
            }
            if !self.config().downloads_enabled {
                return Err("Replacements wait while downloads are off: turn them on first".into());
            }
        }
        let excluded_set = self.exclusion_set()?;
        let mut all = Vec::new();
        let mut skipped = Vec::new();
        for item in items {
            if let Item::Title {
                title,
                single: None,
                ..
            } = item
            {
                let whole = Media {
                    kind: "series".into(),
                    tmdb_id: title.tmdb_id,
                    title: "series".into(),
                    year: 0,
                    season: title.season.unwrap_or(0),
                    episode: 0,
                }
                .request();
                if let Some(exclusion) = excluded_set.covering(&whole) {
                    return Err(exclusions::refusal(exclusion));
                }
            }
            let (targets, left) = self.targets(item)?;
            skipped.extend(left);
            for target in targets {
                let excluded = excluded_set.covering(&target.request);
                if let Some(exclusion) = excluded
                    && !target.grouped
                {
                    return Err(exclusions::refusal(exclusion));
                }
                all.push((target, excluded.map(|_| EXCLUDED)));
            }
        }
        let mut value = Value::object();
        value.insert("preview", preview);
        value.insert("skipped", Value::Array(skipped));
        if preview {
            let rows = all
                .iter()
                .map(|(target, excluded)| {
                    let mut row = target_json(target);
                    row.insert("status", excluded.unwrap_or("replaceable"));
                    row
                })
                .collect();
            value.insert("items", Value::Array(rows));
            return Ok(value);
        }
        let mut list = lock(&self.replacements)?;
        let ids = list.add(all)?;
        let rows = ids
            .iter()
            .filter_map(|id| list.entries.iter().find(|entry| entry.id == *id))
            .map(|entry| entry_json(entry, None))
            .collect();
        value.insert("items", Value::Array(rows));
        Ok(value)
    }

    /// Cancels the replacements `ids` names, or every one: those still
    /// waiting are dropped, and the download of a queued one is cancelled.
    /// The old file stays as it is.
    fn cancel_replacements(&self, ids: Option<Vec<u64>>) -> Result<Value> {
        let children = {
            let mut list = lock(&self.replacements)?;
            let mut children = Vec::new();
            for entry in list.entries.iter_mut() {
                if ids.as_ref().is_some_and(|ids| !ids.contains(&entry.id)) {
                    continue;
                }
                if open(entry.status) {
                    entry.status = CANCELLED;
                    entry.detail = Some("Cancelled by the owner".into());
                    entry.updated_at = store::now();
                } else if entry.status == QUEUED
                    && let Some(child) = &entry.replacement_id
                {
                    children.push((entry.id, child.clone()));
                }
            }
            children
        };
        let mut cancelled = 0_u32;
        for (id, child) in children {
            let state = lock(&self.store)?.get(&child)?.map(|job| job.state);
            if state
                .as_deref()
                .is_some_and(|state| !matches!(state, "ready" | "cancelled" | "failed"))
                && self.cancel(&child).is_ok()
            {
                cancelled += 1;
                lock(&self.replacements)?.settle(
                    id,
                    CANCELLED,
                    Some("Cancelled by the owner".into()),
                );
            }
        }
        let mut value = Value::object();
        value.insert("downloads_cancelled", cancelled);
        Ok(value)
    }

    /// `{"action": "preview" | "replace", "items": [...]}` or
    /// `{"action": "cancel", "ids"?: [...]}`.
    pub fn replacement_control(&self, value: &Value) -> Result<Value> {
        match value.get("action").and_then(Value::as_str) {
            Some(action @ ("preview" | "replace")) => {
                if value.get("ids").is_some() {
                    return Err("Replacements: ids go with cancel".into());
                }
                self.replace(&items(value)?, action == "preview")
            }
            Some("cancel") => {
                if value.get("items").is_some() {
                    return Err("Replacements: cancel takes ids, not items".into());
                }
                let ids = match value.get("ids") {
                    None => None,
                    Some(ids) => Some(
                        ids.as_array()
                            .filter(|ids| !ids.is_empty() && ids.len() <= MAX_ENTRIES)
                            .ok_or("Replacements: ids must be a non-empty array")?
                            .iter()
                            .map(|id| id.as_u64().ok_or("Replacements: ids are numbers"))
                            .collect::<std::result::Result<Vec<_>, _>>()?,
                    ),
                };
                self.cancel_replacements(ids)
            }
            _ => Err("Replacements: action must be preview, replace or cancel".into()),
        }
    }

    /// One page of the replacement list, oldest first: `after=ID&limit=N`.
    pub fn replacements(&self, query: &str) -> Result<Value> {
        let (after, limit) = page(query)?;
        let mut rows: Vec<Entry> = lock(&self.replacements)?
            .entries
            .iter()
            .filter(|entry| entry.id > after)
            .take(limit + 1)
            .cloned()
            .collect();
        let more = rows.len() > limit;
        rows.truncate(limit);
        let mut items = Vec::with_capacity(rows.len());
        for entry in &rows {
            let child = match &entry.replacement_id {
                Some(id) => lock(&self.store)?.get(id)?,
                None => None,
            };
            items.push(entry_json(entry, child.as_ref()));
        }
        let mut value = Value::object();
        value.insert("items", Value::Array(items));
        value.insert(
            "next",
            match rows.last() {
                Some(entry) if more => Value::String(entry.id.to_string()),
                _ => Value::Null,
            },
        );
        Ok(value)
    }

    /// Moves the replacements one step: checks one file, or searches for
    /// one file or one season. Whether there was anything to do.
    pub fn replacement_step(&self) -> Result<bool> {
        let waiting = {
            let mut list = lock(&self.replacements)?;
            list.entries
                .iter_mut()
                .find(|entry| entry.status == WAITING)
                .map(|entry| {
                    entry.status = CHECKING;
                    (entry.id, entry.target.clone())
                })
        };
        if let Some((id, target)) = waiting {
            let outcome = integrity::check(&target.path);
            let mut list = lock(&self.replacements)?;
            match outcome {
                Ok(Some(damage)) => {
                    if let Some(entry) = list.get(id) {
                        entry.damage = Some(damage.to_json());
                    }
                    list.settle(id, TO_SEARCH, Some(damage.reason()));
                }
                Ok(None) if target.grouped => list.settle(
                    id,
                    SOUND,
                    Some("The file reads as sound: it is kept".into()),
                ),
                Ok(None) => list.settle(
                    id,
                    TO_SEARCH,
                    Some("The file reads as sound; it is replaced as asked".into()),
                ),
                Err(error) => list.settle(id, FAILED, Some(error)),
            }
            return Ok(true);
        }
        if !self.config().downloads_enabled || self.network_waiting() {
            return Ok(false);
        }
        let batch = {
            let mut list = lock(&self.replacements)?;
            let Some(first) = list.entries.iter().find(|entry| entry.status == TO_SEARCH) else {
                return Ok(false);
            };
            let season = first.target.request.season;
            let tmdb = first.target.request.tmdb_id;
            let control = first.control;
            let pack = first.target.grouped
                && !first.pack_tried
                && first.target.request.kind == "episode"
                && self.config().series_packs_enabled;
            let mut batch = Vec::new();
            for entry in list.entries.iter_mut() {
                let joins = entry.status == TO_SEARCH
                    && if pack {
                        entry.target.grouped
                            && !entry.pack_tried
                            && entry.control == control
                            && entry.target.request.kind == "episode"
                            && entry.target.request.tmdb_id == tmdb
                            && entry.target.request.season == season
                    } else {
                        batch.is_empty()
                    };
                if joins {
                    entry.status = SEARCHING;
                    entry.pack_tried |= pack;
                    entry.updated_at = store::now();
                    batch.push((entry.id, entry.target.clone()));
                }
            }
            (batch, pack)
        };
        self.search_batch(batch.0, batch.1);
        // Searches are spaced, as the indexers' other users would want.
        self.wait(1_000);
        Ok(true)
    }

    /// Gives each target of `batch` its parent, then looks for a season
    /// pack when `pack`, else for a release of the one target.
    fn search_batch(&self, batch: Vec<(u64, Target)>, pack: bool) {
        let deadline = Instant::now() + SEARCH_TIME;
        let mut parents = Vec::with_capacity(batch.len());
        for (id, target) in batch {
            let outcome = self.replacement_parent(&target);
            let Ok(mut list) = lock(&self.replacements) else {
                return;
            };
            match outcome {
                Ok(Parent::Current(job)) => {
                    if let Some(entry) = list.get(id) {
                        entry.parent_id = Some(job.id.clone());
                    }
                    parents.push((id, job));
                }
                Ok(Parent::Pending(job)) => {
                    if let Some(entry) = list.get(id) {
                        entry.replacement_id = Some(job.id.clone());
                    }
                    list.settle(
                        id,
                        PENDING,
                        Some("Another new version of this title is already on its way".into()),
                    );
                }
                Ok(Parent::Retried(child)) => {
                    if let Some(entry) = list.get(id) {
                        entry.parent_id = child.upgrade_parent.clone();
                    }
                    queued(
                        &mut list,
                        id,
                        &child,
                        "The new version was already downloaded: it is imported again",
                    );
                }
                Err(error) => list.settle(id, FAILED, Some(error)),
            }
        }
        if pack {
            let damaged = parents
                .iter()
                .filter_map(|(_, parent)| {
                    let config = self.configuration_for(parent).ok()?;
                    let (_, profile) = config.selection.profile("episode").ok()?;
                    let current = floor(profile, parent, &bare(&parent.request));
                    Some(Damaged {
                        parent: parent.clone(),
                        current,
                    })
                })
                .collect();
            let children = self.replacement_pack(damaged, deadline).unwrap_or_default();
            let Ok(mut list) = lock(&self.replacements) else {
                return;
            };
            for (id, parent) in &parents {
                let child = children
                    .iter()
                    .find(|child| child.upgrade_parent.as_ref() == Some(&parent.id));
                match child {
                    Some(child) => queued(&mut list, *id, child, "A season pack replaces it"),
                    None => list.settle(
                        *id,
                        TO_SEARCH,
                        Some("No season pack fits: it is searched for alone".into()),
                    ),
                }
            }
            drop(list);
            self.cancel_dropped();
            return;
        }
        for (id, parent) in parents {
            let outcome = self.replace_one(&parent, deadline);
            let Ok(mut list) = lock(&self.replacements) else {
                return;
            };
            match outcome {
                Ok(child) => queued(&mut list, id, &child, "A new version is on its way"),
                Err(error) if error == integrations::NO_RELEASE => list.settle(
                    id,
                    NO_RELEASE,
                    Some(
                        "No release fits: none the profile accepts at the file's quality or better"
                            .into(),
                    ),
                ),
                Err(error) if error == "an upgrade for this media is already pending" => list
                    .settle(
                        id,
                        PENDING,
                        Some("Another new version of this title is already on its way".into()),
                    ),
                Err(error) if exclusions::status(&error) == 409 => {
                    list.settle(id, EXCLUDED, Some(error))
                }
                Err(error) => list.settle(id, FAILED, Some(error)),
            }
        }
        self.cancel_dropped();
    }

    /// Cancels the download of a replacement whose entry was cancelled while
    /// its search ran.
    fn cancel_dropped(&self) {
        let children: Vec<String> = match lock(&self.replacements) {
            Ok(list) => list
                .entries
                .iter()
                .filter(|entry| entry.status == CANCELLED)
                .filter_map(|entry| entry.replacement_id.clone())
                .collect(),
            Err(_) => return,
        };
        for child in children {
            let open = lock(&self.store)
                .ok()
                .and_then(|mut store| store.get(&child).ok().flatten())
                .is_some_and(|job| !matches!(job.state.as_str(), "ready" | "cancelled" | "failed"));
            if open {
                let _ = self.cancel(&child);
            }
        }
    }

    /// The library entry the replacement of `target` takes the place of: its
    /// current version, or the file adopted where it is when Mynou did not
    /// know it. An upgrade already on its way is returned as pending.
    fn replacement_parent(&self, target: &Target) -> Result<Parent> {
        if let Some(exclusion) = self.excluded(&target.request)? {
            return Err(exclusions::refusal(&exclusion));
        }
        let media = target.request.media_key();
        // Read before the journal lock: the profile names the baseline.
        let config = self.configuration_for_request(&target.request)?;
        let (profile_name, _) = config.selection.profile(&target.request.kind)?;
        let mut store = lock(&self.store)?;
        if let Some(pending) = store.pending_for(&media)? {
            drop(store);
            // One that failed after its download imports it now.
            if self.downloaded(&pending)
                && let Ok(retried) = self.retry(&pending.id)
            {
                return Ok(Parent::Retried(retried));
            }
            return Ok(Parent::Pending(pending));
        }
        if let Some(job) = store.current_media_job(&media)?
            && super::imported(&job)
        {
            let holds = job
                .imports
                .iter()
                .any(|import| names_file(Path::new(import), &target.path));
            if !holds || job.shared_file.is_some() || !store.is_library_tip(&job.id)? {
                return Err("The library keeps another file for this title".into());
            }
            drop(store);
            // A new version that failed after its download, such as one whose
            // import found the library busy, imports what it already holds
            // instead of a search and a download of another one.
            if let Some(child) = self.failed_download(&job)?
                && let Ok(retried) = self.retry(&child.id)
            {
                return Ok(Parent::Retried(retried));
            }
            return Ok(Parent::Current(job));
        }
        if !super::regular_file(&target.path) {
            return Err("The file is no longer there".into());
        }
        // The file stays where it is: adopting it records it, nothing more.
        let title = target
            .release_title
            .clone()
            .or_else(|| Some(target.path.file_stem()?.to_string_lossy().into_owned()))
            .ok_or("The file has no name")?;
        let release = RecordedRelease {
            source_id: None,
            size_bytes: None,
            title: store::bounded_note(&title),
            profile: profile_name.into(),
        };
        let mut request = target.request.clone();
        request.source_path = Some(target.path.to_string_lossy().into_owned());
        let (job, _) = store.adopt(request, release, true)?;
        Ok(Parent::Current(job))
    }

    /// The newest new version of `parent` that failed after its download
    /// (see [`Engine::downloaded`]), of a release still not refused for the
    /// title.
    fn failed_download(&self, parent: &Job) -> Result<Option<Job>> {
        let media = parent.request.media_key();
        let mut newest: Option<Job> = None;
        let mut after = None;
        for _ in 0..MAX_MEDIA_PAGES {
            let (jobs, next) = lock(&self.store)?.media_page(&media, after.take(), 200)?;
            for job in jobs {
                if job.upgrade_parent.as_deref() == Some(parent.id.as_str())
                    && newest
                        .as_ref()
                        .is_none_or(|found| job.created_at >= found.created_at)
                    && job.release.as_ref().is_some_and(|release| {
                        !integrations::refused(&parent.rejected_releases, &release.title)
                    })
                    && self.downloaded(&job)
                {
                    newest = Some(job);
                }
            }
            after = next;
            if after.is_none() {
                break;
            }
        }
        Ok(newest)
    }

    /// Whether `job`, a new version of a library entry that failed, can go
    /// on from what it holds when queued again: it failed for a reason other
    /// than its release, which was not refused for the title, and the
    /// transfer it downloads to, if any, is still in the download client.
    pub(crate) fn resumable(&self, job: &Job) -> bool {
        job.state == "failed"
            && job.upgrade_parent.is_some()
            && job.shared_upgrade.is_none()
            && job.imports.is_empty()
            && job.release.as_ref().is_some_and(|release| {
                !integrations::refused(&job.rejected_releases, &release.title)
            })
            && job.download_id.as_deref().is_none_or(|id| {
                self.native_client()
                    .and_then(|client| client.contains(id))
                    .unwrap_or(false)
            })
    }

    /// Whether `job` can go on from what it holds ([`Engine::resumable`]) and
    /// its download was complete and verified: queued again, it imports that
    /// download without fetching it again.
    fn downloaded(&self, job: &Job) -> bool {
        job.download_id.is_some() && !job.files.is_empty() && self.resumable(job)
    }

    /// Searches for the release that replaces the file of `parent` and
    /// records its download.
    fn replace_one(&self, parent: &Job, deadline: Instant) -> Result<Job> {
        let config = self.configuration_for(parent)?;
        let (_, profile) = config.selection.profile(&parent.request.kind)?;
        let mut request = bare(&parent.request);
        integrations::learn_original_language(&config, &mut request);
        let current = floor(profile, parent, &request);
        let selected = integrations::select_replacement_before(
            &config,
            &request,
            Replacing {
                floor: &current,
                release: parent
                    .release
                    .as_ref()
                    .map(|release| release.title.as_str()),
                url: parent.acquisition_url.as_deref(),
            },
            &parent.rejected_releases,
            deadline,
        )?;
        request.source_url = Some(selected.url);
        let release = RecordedRelease {
            source_id: selected.source_id,
            size_bytes: selected.size_bytes,
            title: selected.title,
            profile: selected.profile,
        };
        lock(&self.store)?.submit_replacement(&parent.id, request, release)
    }
}

enum Parent {
    Current(Job),
    Pending(Job),
    /// A new version that had failed after its download, queued again.
    Retried(Job),
}

fn queued(list: &mut Replacements, id: u64, child: &Job, detail: &str) {
    if let Some(entry) = list.get(id) {
        entry.replacement_id = Some(child.id.clone());
        entry.release_title = child.release.as_ref().map(|release| release.title.clone());
    }
    list.settle(id, QUEUED, Some(detail.into()));
}

fn target(request: Request, file: &File, release_title: &Option<String>, grouped: bool) -> Target {
    Target {
        request,
        path: file.path.clone(),
        job_id: file.job_id.clone(),
        release_title: release_title.clone(),
        grouped,
    }
}

fn skip(file: &File, reason: &str) -> Value {
    let mut value = file_json(file);
    value.insert("reason", reason);
    value
}

fn skip_path(path: &Path, reason: &str) -> Value {
    let mut value = Value::object();
    value.insert("path", path.to_string_lossy().into_owned());
    value.insert("reason", reason);
    value
}

fn target_json(target: &Target) -> Value {
    let request = &target.request;
    let mut value = Value::object();
    value.insert("path", target.path.to_string_lossy().into_owned());
    value.insert(
        "name",
        target
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    value.insert(
        "job_id",
        target.job_id.clone().map_or(Value::Null, Value::String),
    );
    value.insert("kind", request.kind.clone());
    value.insert(
        "tmdb_id",
        request
            .tmdb_id
            .map_or(Value::Null, |id| Value::Number(id as f64)),
    );
    value.insert("title", request.title.clone());
    value.insert("year", request.year);
    value.insert("season", request.season);
    value.insert("episode", request.episode);
    value
}

/// An entry, with what became of its new version when `child` is given.
fn entry_json(entry: &Entry, child: Option<&Job>) -> Value {
    let mut value = target_json(&entry.target);
    value.insert("id", Value::Number(entry.id as f64));
    let (mut status, mut detail) = (entry.status, entry.detail.clone());
    if let Some(child) = child
        && entry.status == QUEUED
    {
        value.insert("replacement_state", child.state.clone());
        match child.state.as_str() {
            "ready" => {
                status = "replaced";
                detail = Some("The new version took its place".into());
            }
            "failed" => {
                status = FAILED;
                detail = child.last_error.clone().or(detail);
            }
            "cancelled" => status = CANCELLED,
            _ => {}
        }
    }
    value.insert("status", status);
    value.insert("detail", detail.map_or(Value::Null, Value::String));
    value.insert("damage", entry.damage.clone().unwrap_or(Value::Null));
    value.insert(
        "parent_job_id",
        entry.parent_id.clone().map_or(Value::Null, Value::String),
    );
    value.insert(
        "replacement_job_id",
        entry
            .replacement_id
            .clone()
            .map_or(Value::Null, Value::String),
    );
    value.insert(
        "release_title",
        entry.release_title.as_deref().map_or(Value::Null, |title| {
            Value::String(integrations::report_text(title, 2_048))
        }),
    );
    value.insert("updated_at", Value::Number(entry.updated_at as f64));
    value
}

/// `after=ID&limit=N`: the entries after the entry `ID`.
fn page(query: &str) -> Result<(u64, usize)> {
    if query.len() > 256 {
        return Err("Replacements: the page query is too large".into());
    }
    let (mut after, mut limit) = (0, 50);
    for field in query.split('&').filter(|field| !field.is_empty()) {
        match field.split_once('=') {
            Some(("after", value)) => {
                after = value
                    .parse()
                    .map_err(|_| "Replacements: invalid page cursor")?;
            }
            Some(("limit", value)) => {
                limit = value
                    .parse()
                    .ok()
                    .filter(|n| (1..=200).contains(n) && !value.starts_with('0'))
                    .ok_or("Replacements: page limit must be 1 to 200")?;
            }
            _ => return Err("Replacements: unknown page query field".into()),
        }
    }
    Ok((after, limit))
}

/// Whether a path the library recorded names the file found on disk. Two
/// paths can differ in their bytes and still name one file: a volume that
/// ignores Unicode normalization finds a name written with a decomposed
/// accent under its composed form, and a hard link is a second name.
fn names_file(recorded: &Path, found: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if recorded == found {
        return true;
    }
    let recorded = std::fs::symlink_metadata(recorded);
    let found = std::fs::symlink_metadata(found);
    match (recorded, found) {
        (Ok(recorded), Ok(found)) => {
            recorded.is_file() && recorded.dev() == found.dev() && recorded.ino() == found.ino()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Item> {
        Item::from_json(&crate::json::parse(text).unwrap())
    }

    #[test]
    fn items_name_one_file_or_a_whole_season() {
        assert!(matches!(
            parse(r#"{"job_id":"0123456789abcdef0123456789abcdef"}"#),
            Ok(Item::Job(_))
        ));
        assert!(parse(r#"{"job_id":"0123456789abcdef0123456789abcdef","tmdb_id":1}"#).is_err());
        let Ok(Item::Title { title, single, .. }) =
            parse(r#"{"kind":"episode","tmdb_id":42,"season":1,"episode":3}"#)
        else {
            panic!("episode");
        };
        assert_eq!(
            (title.kind.as_str(), title.season, single),
            ("series", Some(1), Some(3))
        );
        let Ok(Item::Title { title, single, .. }) =
            parse(r#"{"kind":"season","tmdb_id":42,"season":2}"#)
        else {
            panic!("season");
        };
        assert_eq!((title.season, single), (Some(2), None));
        assert!(parse(r#"{"kind":"episode","tmdb_id":42,"season":1}"#).is_err());
        assert!(parse(r#"{"kind":"movie","tmdb_id":42,"season":1}"#).is_err());
        assert!(parse(r#"{"kind":"season","tmdb_id":42,"season":1,"path":"/x.mkv"}"#).is_err());
        assert!(parse(r#"{"kind":"movie","tmdb_id":42,"other":1}"#).is_err());
        assert!(parse(r#"{"kind":"trailer","tmdb_id":42}"#).is_err());
    }

    #[test]
    fn a_recorded_path_names_the_same_file_under_another_name() {
        let name = format!("mynou-replace-names-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let kept = folder.join("kept.bin");
        let linked = folder.join("linked.bin");
        let other = folder.join("other.bin");
        std::fs::write(&kept, b"kept").unwrap();
        std::fs::write(&other, b"kept").unwrap();
        std::fs::hard_link(&kept, &linked).unwrap();
        assert!(names_file(&kept, &kept));
        assert!(names_file(&kept, &linked));
        assert!(!names_file(&kept, &other));
        assert!(!names_file(&kept, &folder.join("missing.bin")));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn replacement_pages_follow_entry_ids() {
        assert_eq!(page("").unwrap(), (0, 50));
        assert_eq!(page("after=7&limit=20").unwrap(), (7, 20));
        assert!(page("after=x").is_err());
        assert!(page("limit=500").is_err());
    }
}
