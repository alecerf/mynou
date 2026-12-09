//! Owned library versions and controlled upgrades. Network I/O never holds the journal lock.
mod check;
mod files;
mod groups;
mod replace;
mod seasons;
mod titles;
#[cfg(test)]
mod tunnel_tests;
use crate::{
    Result,
    config::{Config, Source},
    engine::{Engine, lock, public_job},
    integrations::{self, FeedEntry, WatchCandidate},
    json::Value,
    media,
    numbering::{EpisodeNumber, SourceNumber},
    selection::{Assessment, Profile},
    store::{self, Job, RecordedRelease, Request, Store, reject_symlinks},
};
pub(crate) use check::Check;
pub use groups::GroupRequest;
pub(crate) use replace::Replacements;
pub(crate) use seasons::{PASS_EVERY as SEASON_PASS_EVERY, SeasonPass};
use std::{
    fs,
    path::{Component, Path},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
pub use titles::TitleQuery;
pub(crate) use titles::Titles;

pub(crate) fn import_exists(job: &Job) -> bool {
    !job.imports.is_empty() && job.imports.iter().all(|file| regular_file(Path::new(file)))
}

/// Whether `path` is a regular file reached without a symbolic link.
fn regular_file(path: &Path) -> bool {
    reject_symlinks(path).is_ok()
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// Whether `job` is a current version with its files: ready, with imports.
fn imported(job: &Job) -> bool {
    job.state == "ready" && !job.imports.is_empty()
}

/// The code that starts the error of a replacement whose download was
/// damaged too: its release is refused for the title.
pub(crate) const DAMAGED_DOWNLOAD: &str = "damaged_download";

/// Starts the background work of the library check and of replacements,
/// each on its own thread, one file at a time.
pub(crate) fn start_damage_work(
    engine: &std::sync::Arc<Engine>,
    handles: &mut Vec<std::thread::JoinHandle<()>>,
) {
    if engine.read_only {
        return;
    }
    let steps: [fn(&Engine) -> Result<bool>; 2] =
        [Engine::library_check_step, Engine::replacement_step];
    for step in steps {
        let engine = engine.clone();
        handles.push(std::thread::spawn(move || {
            while !engine.stopped.load(Ordering::Acquire) {
                match step(&engine) {
                    Ok(true) => {}
                    Ok(false) => engine.wait(1_000),
                    Err(error) => {
                        crate::error!("Damaged files: {error}");
                        engine.wait(5_000);
                    }
                }
            }
        }));
    }
}

/// Whether `job` is a file another program put in the library, adopted
/// where it was: its only import is the file its request names.
pub(crate) fn adopted(job: &Job) -> bool {
    let [file] = job.imports.as_slice() else {
        return false;
    };
    job.upgrade_parent.is_none() && job.request.source_path.as_ref() == Some(file)
}

/// How `profile` judges the current version `parent`: the assessment of its
/// recorded release, or `None` without one.
pub(crate) fn assess_current(profile: &Profile, parent: &Job) -> Option<Assessment> {
    let recorded = parent.release.as_ref()?;
    Some(profile.assess_with_runtime(
        &recorded.title,
        &parent.request.title,
        recorded.size_bytes,
        Some(1),
        parent.request.runtime_minutes,
        parent.request.original_language.as_deref(),
    ))
}

/// Whether a release assessed as `candidate` replaces the current version
/// `parent`, assessed as `current`. An adopted file gives way only to a
/// better quality, as in the program it came from
/// ([`Profile::is_quality_upgrade`]).
pub(crate) fn upgrades(
    parent: &Job,
    profile: &Profile,
    current: &Assessment,
    candidate: &Assessment,
    candidate_title: &str,
) -> bool {
    let Some(recorded) = &parent.release else {
        return false;
    };
    if adopted(parent) {
        profile.is_quality_upgrade(candidate, current, candidate_title, &recorded.title)
    } else {
        profile.is_upgrade(candidate, current, candidate_title, &recorded.title)
    }
}

/// Whether one of `entries` names the film or episode of `job`. It needs no
/// lock and reads no disk, so a large library is checked against every new
/// release cheaply: [`upgrade_candidate`] runs only for the titles it names.
pub(crate) fn offered(job: &Job, entries: &[&FeedEntry]) -> bool {
    entries
        .iter()
        .any(|entry| integrations::release_identity_matches(&job.request, &entry.release.title))
}

/// The best of `entries`, the new releases of one source, that would replace
/// the current version `parent`: it passes the gates of an indexer search for
/// the title and its profile, was never refused for the title, and is an
/// upgrade ([`upgrades`]). Feeds use it, and so does any IRC announcement
/// that joins a feed.
pub(crate) fn upgrade_candidate(
    config: &Config,
    parent: &Job,
    entries: &[&FeedEntry],
    source: &Source,
) -> Option<WatchCandidate> {
    let (_, profile) = config.selection.profile(&parent.request.kind).ok()?;
    let current = assess_current(profile, parent)?;
    let mut request = parent.request.clone();
    request.source_path = None;
    request.source_url = None;
    entries
        .iter()
        .filter(|entry| !integrations::refused(&parent.rejected_releases, &entry.release.title))
        .filter_map(|entry| integrations::assess_feed_entry(config, &request, entry, source))
        .filter(|candidate| {
            upgrades(
                parent,
                profile,
                &current,
                &candidate.assessment,
                &candidate.title,
            )
        })
        .reduce(|best, next| if next.beats(&best) { next } else { best })
}

/// Files one adoption call may describe.
pub const MAX_ADOPTIONS: usize = 100;
const FIELDS: [&str; 4] = ["request", "path", "release_title", "monitored"];

/// A file another program put in the library, to adopt as the current
/// version of its film or episode.
#[derive(Clone, Debug, PartialEq)]
pub struct Adoption {
    /// The film or episode, with its TMDB identity (its series' for an
    /// episode) and no source.
    pub request: Request,
    /// The file, in a folder inside the library folder of its kind.
    pub path: String,
    /// The release the file came from, or a name that tells its quality the
    /// way a release name does: the baseline later upgrades must beat.
    pub release_title: String,
    /// Whether better versions are looked for; true when not given.
    pub monitored: bool,
}

impl Adoption {
    pub fn from_json(value: &Value) -> Result<Self> {
        let fields = value
            .as_object()
            .ok_or("Adoption: each entry must be a JSON object")?;
        if fields.keys().any(|key| !FIELDS.contains(&key.as_str())) {
            return Err("Adoption: unknown entry field".into());
        }
        let Some(request) = value.get("request") else {
            return Err("Adoption: request is required".into());
        };
        let request = Request::from_json(request)?;
        if !matches!(request.kind.as_str(), "movie" | "episode") {
            return Err("Adoption: only a film or an episode can be adopted".into());
        }
        if request.tmdb_id.is_none() {
            return Err("Adoption: the request needs the title's TMDB identity".into());
        }
        if request.source_path.is_some() || request.source_url.is_some() {
            return Err("Adoption: the request takes no source; path names the file".into());
        }
        if request.kind == "episode" && request.episode == 0 {
            return Err("Adoption: an episode needs its number".into());
        }
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("Adoption: {key} must be a string"))
        };
        let monitored = match value.get("monitored") {
            None => true,
            Some(flag) => flag.as_bool().ok_or("Adoption: monitored is a boolean")?,
        };
        Ok(Self {
            path: text("path")?,
            release_title: text("release_title")?,
            monitored,
            request,
        })
    }

    /// The entries of one adoption call: 1 to [`MAX_ADOPTIONS`].
    pub fn list(value: Option<&Value>) -> Result<Vec<Self>> {
        let entries = value
            .and_then(Value::as_array)
            .ok_or("Adoption: entries must be an array")?;
        if entries.is_empty() || entries.len() > MAX_ADOPTIONS {
            return Err(format!("Adoption: 1 to {MAX_ADOPTIONS} entries per call"));
        }
        entries.iter().map(Self::from_json).collect()
    }
}

/// Why `path` cannot be adopted: it must be a regular video file in a folder
/// inside `root` where an upgrade can take its place, named by plain
/// components and reached without a symbolic link. Its content is checked
/// apart, by [`sound_video`].
fn adoptable_file(root: &Path, path: &Path) -> Result<()> {
    let folder = path.parent().unwrap_or(root);
    if !path.is_absolute()
        || folder == root
        || !folder.starts_with(root)
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(format!(
            "Adoption: the file must be in a folder inside {}",
            root.display()
        ));
    }
    if reject_symlinks(path).is_err() {
        return Err("Adoption: the path goes through a symbolic link".into());
    }
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err("Adoption: the file is missing or not a regular file".into());
    }
    if !crate::organizer::is_video(path) {
        return Err("Adoption: the file is not a video file".into());
    }
    Ok(())
}

/// The damage found in the video file at `path`, or `None` once it reads as
/// a sound file with a video stream (see [`media::integrity`]).
fn sound_video(path: &Path) -> Result<Option<media::integrity::Damage>> {
    if let Some(damage) = media::integrity::check(path)? {
        return Ok(Some(damage));
    }
    if media::analyze(path)?.video_streams.is_empty() {
        return Err("Adoption: the file has no video stream".into());
    }
    Ok(None)
}

impl Engine {
    /// Adopts files another program put in the library, each as the current
    /// version of its film or episode, so that a better release can replace
    /// it as it replaces a version Mynou imported. Nothing is copied, moved or
    /// deleted here. Without `apply` the report only tells what would happen.
    pub fn adopt(&self, entries: &[Adoption], apply: bool) -> Result<Value> {
        if apply && self.read_only {
            return Err("Read-only preview cannot adopt files".into());
        }
        let mut newly_adopted = 0_u32;
        let mut items = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let mut item = Value::object();
            item.insert("index", index as u32);
            item.insert("media_key", entry.request.media_key());
            match self.adopt_entry(entry, apply, &mut item) {
                Ok(fresh) => newly_adopted += u32::from(fresh),
                Err(error) => {
                    item.insert("action", "refused");
                    item.insert("reason", integrations::report_text(&error, 1_024));
                }
            }
            items.push(item);
        }
        let mut value = Value::object();
        value.insert("apply", apply);
        value.insert("adopted", newly_adopted);
        value.insert("entries", Value::Array(items));
        Ok(value)
    }

    /// Checks one adoption and, with `apply`, records it; tells in `item`
    /// the baseline it sets and whether the file was newly adopted.
    fn adopt_entry(&self, entry: &Adoption, apply: bool, item: &mut Value) -> Result<bool> {
        let mut request = entry.request.clone();
        request.source_path = Some(entry.path.clone());
        request.validate()?;
        let config = self.configuration_for_request(&request)?;
        let path = Path::new(&entry.path);
        let root = if request.kind == "movie" {
            &config.movies_root
        } else {
            &config.series_root
        };
        adoptable_file(root, path)?;
        // An upgrade replaces the whole file: one that holds other episodes
        // too would take them with it.
        let number = SourceNumber::SeasonEpisode(EpisodeNumber {
            season: request.season,
            episode: request.episode,
        });
        if request.kind == "episode" && !number.matches_file(path, request.year, &request.title) {
            return Err("Adoption: the file name must name this episode and no other".into());
        }
        let title = &entry.release_title;
        if title.is_empty() || title.len() > 2_048 || title.chars().any(char::is_control) {
            return Err("Adoption: release_title must hold 1 to 2048 bytes, no controls".into());
        }
        if !integrations::release_identity_matches(&request, title) {
            return Err("Adoption: release_title does not name this film or episode".into());
        }
        let (name, profile) = config.selection.profile(&request.kind)?;
        let release = RecordedRelease {
            source_id: None,
            size_bytes: None,
            title: title.clone(),
            profile: name.into(),
        };
        release.validate()?;
        // A damaged file is never adopted: it stays where it is, untouched,
        // for a replacement to take its place.
        if let Some(damage) = sound_video(path)? {
            item.insert("action", "damaged");
            item.insert("reason", damage.reason());
            item.insert("damage", damage.to_json());
            if let Ok(Some(job)) = lock(&self.store)?.check_adoption(&request) {
                item.insert("job_id", job.id);
            }
            return Ok(false);
        }
        let baseline = profile.assess_with_runtime(
            title,
            &request.title,
            None,
            Some(1),
            request.runtime_minutes,
            request.original_language.as_deref(),
        );
        let (job, action) = if apply {
            let (job, fresh) = lock(&self.store)?.adopt(request, release, entry.monitored)?;
            let action = if fresh { "adopted" } else { "already_adopted" };
            (Some(job), action)
        } else {
            match lock(&self.store)?.check_adoption(&request)? {
                Some(job) => (Some(job), "already_adopted"),
                None => (None, "adoptable"),
            }
        };
        item.insert("action", action);
        if let Some(job) = job {
            item.insert("job_id", job.id);
        }
        item.insert("profile", name);
        item.insert("baseline_assessment", baseline.to_json());
        item.insert("cutoff_reached", profile.cutoff_reached(&baseline));
        Ok(action == "adopted")
    }
}

/// Shared-group entries listed in one report; more set `limited`.
const MAX_SHARED_ENTRIES: usize = 200;

fn entry(job: &Job, action: &str) -> Value {
    let mut value = Value::object();
    value.insert("job_id", job.id.clone());
    value.insert("media_key", job.request.media_key());
    value.insert("action", action);
    value
}

/// Library entries with their upgrade state. A pending upgrade is found by
/// its media identity, never by scanning the other jobs.
pub fn describe(store: &mut Store, current: &[Job]) -> Result<Value> {
    let mut entries = Vec::with_capacity(current.len());
    for job in current {
        let mut value = public_job(job);
        value.insert("media_key", job.request.media_key());
        value.insert(
            "baseline_required",
            job.release.is_none() && job.shared_file.is_none(),
        );
        value.insert("group_upgrade_required", job.shared_file.is_some());
        value.insert(
            "group_baseline_required",
            job.shared_file.is_some() && job.release.is_none(),
        );
        value.insert("imports_present", import_exists(job));
        value.insert("adopted", adopted(job));
        value.insert(
            "pending_upgrade_id",
            store
                .pending_for(&job.request.media_key())?
                .map_or(Value::Null, |child| child.id.into()),
        );
        entries.push(value);
    }
    Ok(Value::Array(entries))
}

/// One page of the library, in the shape of every other paged list.
pub fn describe_page(store: &mut Store, after: Option<&str>, limit: usize) -> Result<Value> {
    let page = store.library_page(after, limit)?;
    let mut value = Value::object();
    value.insert("library", describe(store, &page.jobs)?);
    value.insert("next", page.next.map_or(Value::Null, Value::String));
    value.insert("total", Value::Number(page.total as f64));
    value.insert("sequence", Value::String(page.sequence.to_string()));
    Ok(value)
}

/// One library page, filtered on the server when the query has a filter.
pub fn describe_query(store: &mut Store, query: &crate::store::JobQuery) -> Result<Value> {
    if query.filter.is_empty() {
        return describe_page(store, query.after.as_deref(), query.limit);
    }
    let (page, scanned) = store.search(&query.filter, true, query.after.as_deref(), query.limit)?;
    let mut value = Value::object();
    value.insert("library", describe(store, &page.jobs)?);
    value.insert("next", page.next.map_or(Value::Null, Value::String));
    value.insert("total", Value::Number(page.total as f64));
    value.insert("sequence", Value::String(page.sequence.to_string()));
    value.insert("scanned", Value::Number(scanned as f64));
    Ok(value)
}

fn report(apply: bool, entries: Vec<Value>, queued: u32, limited: bool, counts: [u32; 3]) -> Value {
    let mut skipped = Value::object();
    skipped.insert("unmonitored", counts[0]);
    skipped.insert("baseline_required", counts[1]);
    skipped.insert("unsupported_kind", counts[2]);
    let mut value = Value::object();
    value.insert("apply", apply);
    value.insert("checked", entries.len() as u32);
    value.insert("queued", queued);
    value.insert("entries", Value::Array(entries));
    value.insert("limited", limited);
    value.insert("skipped", skipped);
    value
}

/// A fresh installation has no owned imports and needs no preview storage.
pub fn empty_preview() -> Value {
    report(false, Vec::new(), 0, false, [0; 3])
}

pub fn validate_baseline(
    config: &crate::config::Config,
    job: &Job,
    title: &str,
) -> Result<RecordedRelease> {
    if job.shared_file.is_some() {
        return Err(
            "Shared-file owners require a group baseline; individual baselines are blocked".into(),
        );
    }
    if title.is_empty() || title.len() > 2_048 || title.chars().any(char::is_control) {
        return Err("Baseline: release title must contain 1 to 2048 bytes without controls".into());
    }
    if !matches!(job.request.kind.as_str(), "movie" | "episode")
        || !integrations::release_identity_matches(&job.request, title)
    {
        return Err("Baseline: release title does not match this movie or episode".into());
    }
    if !import_exists(job) {
        return Err("Baseline: imported files are missing or unsafe".into());
    }
    for file in &job.imports {
        if media::analyze(Path::new(file))?.video_streams.is_empty() {
            return Err("Baseline: movie or episode has no declared video stream".into());
        }
    }
    let (profile, _) = config.selection.profile(&job.request.kind)?;
    // A legacy baseline may describe a quality outside today's allowed profile.
    Ok(RecordedRelease {
        source_id: None,
        size_bytes: None,
        title: title.into(),
        profile: profile.into(),
    })
}

/// A film or episode as people name it: `Film (2024)`, `Show S01E02`.
fn media_label(request: &store::Request) -> String {
    if request.kind == "movie" {
        if request.year > 0 {
            format!("{} ({})", request.title, request.year)
        } else {
            request.title.clone()
        }
    } else {
        format!(
            "{} S{:02}E{:02}",
            request.title, request.season, request.episode
        )
    }
}

/// Earlier versions one listing returns at most, and the time it may spend.
const MAX_EARLIER: usize = 500;
const EARLIER_BUDGET: Duration = Duration::from_secs(5);

impl Engine {
    /// Earlier versions still on disk: ready imports that a later version of
    /// the same film or episode replaced. An upgrade deletes the version it
    /// replaces; what is left here is a deletion that failed or a version from
    /// before upgrades replaced files.
    pub fn earlier_versions(&self) -> Result<Value> {
        let started = Instant::now();
        let mut entries = Vec::new();
        let mut total = 0_u64;
        let mut limited = false;
        let mut after: Option<String> = None;
        'pages: loop {
            let page = lock(&self.store)?.page(after.as_deref(), 200)?;
            for job in &page.jobs {
                if job.state != "ready" || job.imports.is_empty() || job.shared_file.is_some() {
                    continue;
                }
                let current = {
                    let mut store = lock(&self.store)?;
                    if store.is_library_tip(&job.id)? {
                        continue;
                    }
                    store.current_media_job(&job.request.media_key())?
                };
                let Some(current) = current.filter(|current| {
                    current.id != job.id && current.state == "ready" && import_exists(current)
                }) else {
                    continue;
                };
                let files = crate::organizer::earlier_files(job, &current, &self.config());
                if files.is_empty() {
                    continue;
                }
                if entries.len() == MAX_EARLIER {
                    limited = true;
                    break 'pages;
                }
                let bytes: u64 = files.iter().map(|(_, length)| length).sum();
                total += bytes;
                let mut value = public_job(job);
                value.insert("media_key", job.request.media_key());
                value.insert("replaced_by", current.id.clone());
                value.insert(
                    "replaced_by_release",
                    current
                        .release
                        .as_ref()
                        .map_or(Value::Null, |release| release.title.clone().into()),
                );
                value.insert(
                    "earlier_files",
                    Value::Array(
                        files
                            .into_iter()
                            .map(|(path, length)| {
                                let mut file = Value::object();
                                file.insert("path", path);
                                file.insert("bytes", Value::Number(length as f64));
                                file
                            })
                            .collect(),
                    ),
                );
                value.insert("bytes", Value::Number(bytes as f64));
                entries.push(value);
            }
            after = page.next;
            if after.is_none() {
                break;
            }
            if started.elapsed() > EARLIER_BUDGET {
                limited = true;
                break;
            }
        }
        let mut value = Value::object();
        value.insert("earlier", Value::Array(entries));
        value.insert("bytes", Value::Number(total as f64));
        value.insert("limited", limited);
        Ok(value)
    }

    /// Deletes the files of an earlier version, never those of the version
    /// that replaced it, then asks Plex to look again.
    pub fn delete_earlier_version(&self, id: &str) -> Result<Value> {
        if self.read_only {
            return Err("Read-only preview cannot delete files".into());
        }
        let config = self.config().clone();
        let (job, freed) = lock(&self.store)?.delete_earlier_version(id, |job, current| {
            crate::organizer::delete_earlier_files(job, current, &config)
        })?;
        if self.config().plex.enabled {
            // Plex marks the file unavailable until it scans the folder again.
            let _ = integrations::refresh(&self.configuration_for(&job)?, &job.request);
        }
        // The status page stops telling about a kept file once it is gone.
        if let Ok(mut kept) = self.earlier_kept.lock()
            && kept.as_ref().is_some_and(|(kept, _)| kept == id)
        {
            *kept = None;
        }
        let mut value = public_job(&job);
        value.insert("freed_bytes", Value::Number(freed as f64));
        Ok(value)
    }

    /// Deletes what is left of the version an upgrade just replaced, now that
    /// the upgrade is the current version on disk (and in Plex, when Plex is
    /// on): the upgrade took the place of a file of the same name, so only a
    /// file of another name, such as another extension, remains. A failure
    /// keeps the upgrade and leaves the earlier version in Storage.
    pub(crate) fn replace_earlier(&self, parent: &str) {
        if self.read_only {
            return;
        }
        if let Err(error) = self.delete_earlier_version(parent) {
            let title = lock(&self.store)
                .ok()
                .and_then(|mut store| store.get(parent).ok().flatten())
                .map(|job| media_label(&job.request))
                .unwrap_or_else(|| "a title".into());
            if let Ok(mut kept) = self.earlier_kept.lock() {
                *kept = Some((
                    parent.to_owned(),
                    integrations::report_text(
                        &format!(
                            "The upgrade of {title} is in place, but its earlier file was kept ({error}). Storage can delete it."
                        ),
                        1024,
                    ),
                ));
            }
        }
    }

    /// Returns a page of owned ready versions; an unfinished child cannot
    /// replace its parent.
    pub fn library(&self, after: Option<&str>, limit: usize) -> Result<Value> {
        describe_page(&mut *lock(&self.store)?, after, limit)
    }

    /// A library page, filtered on the server by `q` and `state`.
    pub fn library_query(&self, query: &crate::store::JobQuery) -> Result<Value> {
        describe_query(&mut *lock(&self.store)?, query)
    }

    pub fn set_monitored(&self, id: &str, enabled: bool) -> Result<Job> {
        lock(&self.store)?.set_monitored(id, enabled)
    }

    /// Establishes an explicit release-name baseline for a legacy owned import.
    pub fn set_baseline(&self, id: &str, title: &str) -> Result<Job> {
        let job = lock(&self.store)?.get(id)?.ok_or("Unknown library entry")?;
        let release = validate_baseline(&self.configuration_for(&job)?, &job, title)?;
        lock(&self.store)?.set_baseline(id, release)
    }

    /// Manual checks ignore the polling interval. Preview never writes the journal.
    pub fn check_upgrades(&self, apply: bool) -> Result<Value> {
        self.scan_upgrades(apply, true)
    }

    pub(crate) fn check_due_upgrades(&self) -> Result<Value> {
        self.scan_upgrades(true, false)
    }

    fn scan_upgrades(&self, apply: bool, force: bool) -> Result<Value> {
        let settings = self.config();
        if apply && self.read_only {
            return Err("Read-only preview cannot apply upgrades".into());
        }
        let _guard = self
            .upgrade_lock
            .try_lock()
            .map_err(|_| "An upgrade check is already in progress")?;
        let at = store::now();
        let started = Instant::now();
        let max_checks = settings.monitoring.max_checks;
        // Counters and the oldest-check index replace preparatory inventory scans.
        let (counts, window, shared) = {
            let mut store = lock(&self.store)?;
            let counts = store.monitoring_counts()?;
            let window = store.monitoring_due(
                at,
                settings.monitoring.interval_secs,
                force,
                max_checks + 1,
            )?;
            let shared = store.monitored_shared(MAX_SHARED_ENTRIES)?;
            (counts, window, shared)
        };
        let [
            eligible_total,
            unmonitored,
            baseline_required,
            unsupported,
            shared_total,
        ] = counts;
        let oldest_checked = window.jobs.first().map(|job| job.monitor_checked_at);
        let window_limited = window.jobs.len() > max_checks || window.next.is_some();
        let mut limited = window_limited || shared_total > shared.len() as u64;
        let mut entries = shared
            .iter()
            .map(|job| entry(job, "shared_group_upgrade_required"))
            .collect::<Vec<_>>();
        let eligible = window.jobs;
        let mut queued = 0_u32;
        let mut completed = true;
        // Series seasons searched for a pack in this pass.
        let mut seasons = std::collections::BTreeSet::new();
        let deadline = started + Duration::from_secs(90);
        let excluded = self.exclusion_set()?;
        for job in eligible.into_iter().take(settings.monitoring.max_checks) {
            if self.stopped.load(Ordering::Acquire) || started.elapsed() >= Duration::from_secs(90)
            {
                limited = true;
                completed = false;
                break;
            }
            if apply {
                let mut store = lock(&self.store)?;
                if store.get(&job.id)?.as_ref() != Some(&job) || !store.is_library_tip(&job.id)? {
                    entries.push(entry(&job, "entry_changed"));
                    continue;
                }
                // Resource/durability failures must reach the caller, rather
                // than pretending the record was changed by another operator.
                store.record_monitor_check(&job.id, at)?;
            }
            // An excluded title keeps the file it has: it is not upgraded.
            if excluded.job(&job).is_some() {
                entries.push(entry(&job, "excluded"));
                continue;
            }
            let media_key = job.request.media_key();
            if let Some(pending) = lock(&self.store)?.pending_for(&media_key)? {
                let mut item = entry(&job, "upgrade_pending");
                item.insert("upgrade_job_id", pending.id.clone());
                entries.push(item);
                continue;
            }
            if !import_exists(&job) {
                entries.push(entry(&job, "imports_missing"));
                continue;
            }
            // A season pack may upgrade the whole season at once; the episodes
            // it does not upgrade are searched one by one.
            if apply
                && job.request.kind == "episode"
                && settings.series_packs_enabled
                && settings.downloads_enabled
                && seasons.insert((job.request.tmdb_id, job.request.season))
                && let Ok(count) = self.monitor_season_pack(&job, deadline)
                && count > 0
            {
                queued += count;
                if let Some(pending) = lock(&self.store)?.pending_for(&media_key)? {
                    let mut item = entry(&job, "season_pack_queued");
                    item.insert("upgrade_job_id", pending.id.clone());
                    entries.push(item);
                    continue;
                }
            }
            let config = self.configuration_for(&job)?;
            let (_, profile) = config.selection.profile(&job.request.kind)?;
            let recorded = job.release.as_ref().ok_or("Missing release baseline")?;
            let mut request = job.request.clone();
            request.source_path = None;
            request.source_url = None;
            // The file and the candidates are judged with the same original
            // language, kept on the title once learnt.
            integrations::learn_original_language(&config, &mut request);
            if apply
                && job.request.original_language.is_none()
                && let Some(language) = &request.original_language
            {
                lock(&self.store)?.record_original_language(&job.id, language)?;
            }
            let baseline = profile.assess_with_runtime(
                &recorded.title,
                &request.title,
                recorded.size_bytes,
                Some(1),
                request.runtime_minutes,
                request.original_language.as_deref(),
            );
            let selected = match integrations::select_upgrade_before(
                &config,
                &request,
                (&baseline, &recorded.title),
                adopted(&job),
                &job.rejected_releases,
                started + Duration::from_secs(90),
            ) {
                Ok(selected) => selected,
                Err(_) => {
                    if profile.cutoff_reached(&baseline) {
                        entries.push(entry(&job, "cutoff_reached"));
                    } else {
                        completed = false;
                        entries.push(entry(&job, "search_unavailable"));
                    }
                    continue;
                }
            };
            let title = integrations::report_text(&selected.title, 2_048);
            let mut item = entry(&job, "no_improvement");
            item.insert("current_assessment", baseline.to_json());
            item.insert("candidate_id", selected.id);
            item.insert("candidate_title", title);
            item.insert("candidate_assessment", selected.assessment.to_json());
            if !upgrades(
                &job,
                profile,
                &baseline,
                &selected.assessment,
                &selected.title,
            ) {
                if profile.cutoff_reached(&baseline) {
                    item.insert("action", "cutoff_reached");
                }
                entries.push(item);
                continue;
            }
            if job.acquisition_url.as_deref() == Some(&selected.url)
                || job.request.source_url.as_deref() == Some(&selected.url)
            {
                item.insert("action", "same_acquisition");
                entries.push(item);
                continue;
            }
            if !apply {
                item.insert("action", "upgrade_available");
                entries.push(item);
                continue;
            }
            request.source_url = Some(selected.url);
            let release = RecordedRelease {
                source_id: selected.source_id,
                size_bytes: selected.size_bytes,
                title: selected.title,
                profile: selected.profile,
            };
            let mut store = lock(&self.store)?;
            let before = store.counts()?.jobs;
            match store.submit_upgrade(&job.id, request, release) {
                Ok(child) => {
                    let created = store.counts()?.jobs > before;
                    queued += u32::from(created);
                    item.insert(
                        "action",
                        if created {
                            "queued"
                        } else {
                            "candidate_already_recorded"
                        },
                    );
                    item.insert("upgrade_job_id", child.id);
                    item.insert("upgrade_state", child.state);
                }
                Err(error)
                    if matches!(
                        error.as_str(),
                        "upgrade source URL is already owned by an unrelated request"
                            | "an upgrade requires a monitored current library import with a release baseline"
                            | "an upgrade for this media is already pending"
                            | "an upgrade must use a different acquisition URL"
                    ) =>
                {
                    // A concurrent control, another source identity, or an obsolete
                    // parent must never cause a second upgrade or leak its URL.
                    item.insert("action", "entry_changed");
                }
                Err(error) => return Err(error),
            }
            entries.push(item);
        }
        if apply
            && !force
            && settings.monitoring.enabled
            && completed
            && !self.stopped.load(Ordering::Acquire)
            && started.elapsed() < Duration::from_secs(90)
        {
            lock(&self.store)?.finish_library_pass(store::now())?;
        }
        let mut value = report(
            apply,
            entries,
            queued,
            limited,
            [unmonitored, baseline_required, unsupported].map(|n| n.min(u32::MAX as u64) as u32),
        );
        value.insert("eligible_total", eligible_total.to_string());
        value.insert("window_limited", window_limited);
        value.insert(
            "oldest_checked_at",
            oldest_checked.map_or(Value::Null, |at| Value::String(at.to_string())),
        );
        value.insert(
            "monitoring_interval_secs",
            settings.monitoring.interval_secs.to_string(),
        );
        let mut totals = Value::object();
        for (name, count) in [
            "eligible",
            "unmonitored",
            "baseline_required",
            "unsupported_kind",
            "shared_group",
        ]
        .into_iter()
        .zip(counts)
        {
            totals.insert(name, count.to_string());
        }
        value.insert("inventory_counts", totals);
        Ok(value)
    }
}
