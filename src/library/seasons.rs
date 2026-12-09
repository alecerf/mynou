//! Season folders Mynou named unlike the other season folders of their
//! series. Before 0.45.1 every new season folder was `Season NN`, so a
//! series another program keeps as `Season 1` to `Season 5` can hold a
//! `Season 06` of Mynou's. A pass, a few minutes after the start and then
//! every few hours, renames such a folder like the others
//! ([`organizer::season_folder_rename`]) when it safely can:
//!
//! - every entry of the folder is a regular file that a ready library entry
//!   records as its import or subtitle, so no folder of the owner is touched;
//! - no transfer keeps data in it and no request takes its file from it;
//! - no import, replacement, library check or request of it is under way,
//!   and no import can start meanwhile (the import gate and the library
//!   lock are held throughout);
//! - the new name is free, and the folder lies directly in the folder of a
//!   series in the series root, reached without a symbolic link.
//!
//! The rename is one `rename` in the series folder, and every request that
//! names a path in the folder is updated in one store change; when that
//! fails the folder takes its name back. Plex is then asked to scan, as
//! after an import. Otherwise the folder keeps its name and the log says
//! why, once.
use crate::{
    config::Config,
    engine::{Engine, lock, try_lock},
    integrations, organizer,
    storage::{self, Root},
    store::{self, Job, Store, reject_symlinks},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{TryLockError, atomic::Ordering},
    time::{Duration, Instant},
};

/// The first pass after the start: imports a stop interrupted go first.
const FIRST_PASS: Duration = Duration::from_secs(5 * 60);
/// How often the library is looked through again.
pub(crate) const PASS_EVERY: Duration = Duration::from_secs(6 * 3600);
/// How soon a folder kept for work under way is tried again.
const BUSY_RETRY: Duration = Duration::from_secs(10 * 60);
/// Library entries one pass reads at most.
const MAX_ENTRIES: usize = 200_000;
/// Pages of 200 jobs read to find those naming a folder.
const MAX_JOB_PAGES: usize = 1_000;
/// Entries a season folder holds at most to be renamed.
const MAX_FOLDER_ENTRIES: usize = 1_000;

/// When the season folders are looked through next, and why each folder
/// last kept its name, so the log tells it once.
#[derive(Default)]
pub(crate) struct SeasonPass {
    next: Option<Instant>,
    kept: BTreeMap<PathBuf, String>,
}

/// What became of a season folder named unlike the others of its series.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    /// Renamed: its new name.
    Renamed(String),
    /// Unchanged: why, and whether only work under way kept it.
    Kept { reason: String, busy: bool },
    /// The rename was undone, or could not be: what failed.
    Failed(String),
}

fn kept(reason: impl Into<String>) -> Outcome {
    Outcome::Kept {
        reason: reason.into(),
        busy: false,
    }
}

fn busy(reason: impl Into<String>) -> Outcome {
    Outcome::Kept {
        reason: reason.into(),
        busy: true,
    }
}

/// `Series/Season 06`, for the log.
fn shown(folder: &Path) -> String {
    let name = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    };
    format!("{}/{}", name(folder.parent()), name(Some(folder)))
}

/// Whether `job` names a path below `folder`: an import, a subtitle, a
/// downloaded file, its source or its shared file.
fn names_below(job: &Job, folder: &Path) -> bool {
    let below = |path: &str| Path::new(path).starts_with(folder);
    job.imports
        .iter()
        .chain(&job.subtitles)
        .chain(&job.files)
        .any(|path| below(path))
        || job.request.source_path.as_deref().is_some_and(below)
        || job
            .shared_file
            .as_ref()
            .is_some_and(|file| below(&file.import_path))
}

/// Whether `a` and `b`, two copies of a job, have the same state and lease
/// and name the same paths.
fn same_paths(a: &Job, b: &Job) -> bool {
    a.state == b.state
        && a.lease_id == b.lease_id
        && a.imports == b.imports
        && a.subtitles == b.subtitles
        && a.files == b.files
        && a.request.source_path == b.request.source_path
        && a.shared_file == b.shared_file
}

/// `job` with its imports and subtitles below `from` moved below `to`.
fn moved(job: &Job, from: &Path, to: &Path) -> Job {
    let mut job = job.clone();
    for path in job.imports.iter_mut().chain(job.subtitles.iter_mut()) {
        if let Some(new) = organizer::moved_path(Path::new(path), from, to) {
            *path = new.to_string_lossy().into_owned();
        }
    }
    job
}

/// The names of the entries of the season folder `folder`, when it may be
/// renamed `to`: it lies directly in a series folder of `root`, reached
/// without a symbolic link, apart from the download folders, `to` is free
/// and every entry is a regular file.
fn season_folder_entries(
    config: &Config,
    root: &Path,
    folder: &Path,
    to: &Path,
) -> std::result::Result<BTreeSet<String>, String> {
    if folder.parent().and_then(Path::parent) != Some(root) {
        return Err("it is not a season folder of a series in the series folder".into());
    }
    let downloads = &config.downloads;
    if [&downloads.data_dir, &downloads.state_dir]
        .iter()
        .any(|other| folder.starts_with(other) || other.starts_with(folder))
    {
        return Err("it overlaps the download folder, where transfers keep their data".into());
    }
    let _call = storage::enter(Root::Library);
    if reject_symlinks(folder).is_err() {
        return Err("its path goes through a symbolic link".into());
    }
    if !fs::symlink_metadata(folder).is_ok_and(|metadata| metadata.is_dir()) {
        return Err("it is no longer a folder".into());
    }
    match fs::symlink_metadata(to) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Err(format!("{} already exists", shown(to))),
        Err(error) => return Err(format!("{} cannot be read: {error}", shown(to))),
    }
    let entries = fs::read_dir(folder).map_err(|error| format!("it cannot be read: {error}"))?;
    let mut names = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("it cannot be read: {error}"))?;
        if names.len() == MAX_FOLDER_ENTRIES {
            return Err(format!("it holds more than {MAX_FOLDER_ENTRIES} files"));
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "it holds a file whose name is not UTF-8".to_owned())?;
        // The entry's own type: a symbolic link is not a regular file.
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            return Err(format!("it holds {name}, which is not a regular file"));
        }
        names.insert(name);
    }
    Ok(names)
}

impl Engine {
    /// Runs the season folder pass when it is due: a few minutes after the
    /// start, then every few hours, or sooner when work under way kept a
    /// folder.
    pub(crate) fn season_folders_if_due(&self) {
        if self.read_only {
            return;
        }
        {
            let Ok(mut pass) = lock(&self.season_pass) else {
                return;
            };
            match pass.next {
                None => {
                    pass.next = Some(Instant::now() + FIRST_PASS);
                    self.passes.wake("season_folders", FIRST_PASS);
                    return;
                }
                Some(at) if at > Instant::now() => return,
                Some(_) => {}
            }
        }
        self.passes.begin("season_folders");
        let (busy, ok) = match self.season_folder_pass() {
            Ok(outcomes) => (
                outcomes
                    .values()
                    .any(|outcome| matches!(outcome, Outcome::Kept { busy: true, .. })),
                true,
            ),
            Err(error) => {
                crate::warn!("Library: the season folders were not looked through: {error}");
                (true, false)
            }
        };
        let wait = if busy { BUSY_RETRY } else { PASS_EVERY };
        if let Ok(mut pass) = lock(&self.season_pass) {
            pass.next = Some(Instant::now() + wait);
        }
        self.passes.end("season_folders", ok, wait);
    }

    /// Renames each season folder Mynou named unlike the other season
    /// folders of its series, when it safely can, and logs what became of
    /// each one.
    pub(crate) fn season_folder_pass(&self) -> crate::Result<BTreeMap<PathBuf, Outcome>> {
        let config = self.config();
        let root = config.series_root.clone();
        let mut outcomes = BTreeMap::new();
        for folder in self.padded_season_folders(&root)? {
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            let rename =
                storage::during(Root::Library, || organizer::season_folder_rename(&folder));
            let outcome = match rename {
                Ok(None) => continue,
                Ok(Some(name)) => self.rename_season_folder(&config, &root, &folder, &name),
                Err(reason) => kept(reason),
            };
            self.log_season_folder(&folder, &outcome);
            outcomes.insert(folder, outcome);
        }
        Ok(outcomes)
    }

    /// The folders, directly in a series folder of `root`, that hold an
    /// import of a current library entry and bear the name Mynou gave every
    /// new season folder before 0.45.1, `Season 06`.
    fn padded_season_folders(&self, root: &Path) -> crate::Result<BTreeSet<PathBuf>> {
        let mut folders = BTreeSet::new();
        let mut after: Option<String> = None;
        let mut read = 0;
        loop {
            let page = lock(&self.store)?.library_page(after.as_deref(), 200)?;
            for job in &page.jobs {
                let season = job.request.season;
                if job.request.kind != "episode" || season == 0 {
                    continue;
                }
                let name = organizer::padded_season_name(season);
                for file in &job.imports {
                    if let Some(folder) = Path::new(file).parent()
                        && folder.file_name() == Some(OsStr::new(&name))
                        && folder.parent().and_then(Path::parent) == Some(root)
                    {
                        folders.insert(folder.to_path_buf());
                    }
                }
            }
            read += page.jobs.len();
            after = page.next;
            if after.is_none() || read >= MAX_ENTRIES || self.stopped.load(Ordering::Acquire) {
                return Ok(folders);
            }
        }
    }

    fn log_season_folder(&self, folder: &Path, outcome: &Outcome) {
        let shown = shown(folder);
        let Ok(mut pass) = lock(&self.season_pass) else {
            return;
        };
        match outcome {
            Outcome::Renamed(name) => {
                pass.kept.remove(folder);
                crate::info!("Library: renamed {shown} to {name} like its other season folders");
            }
            Outcome::Kept { reason, .. } => {
                if pass.kept.insert(folder.to_path_buf(), reason.clone()) != Some(reason.clone()) {
                    crate::info!("Library: {shown} keeps its name: {reason}");
                }
            }
            Outcome::Failed(error) => {
                if pass.kept.insert(folder.to_path_buf(), error.clone()) != Some(error.clone()) {
                    crate::error!("Library: renaming {shown} failed: {error}");
                }
            }
        }
    }

    /// Renames the season folder `folder` of the series folder `root` to
    /// `name`, then asks Plex to scan the series.
    pub(crate) fn rename_season_folder(
        &self,
        config: &Config,
        root: &Path,
        folder: &Path,
        name: &str,
    ) -> Outcome {
        let job = match self.move_season_folder(config, root, folder, name) {
            Ok(job) => job,
            Err(outcome) => return outcome,
        };
        if config.plex.enabled {
            let scan = self
                .configuration_for(&job)
                .and_then(|config| integrations::refresh(&config, &job.request));
            if let Err(error) = scan {
                crate::warn!(
                    "Library: Plex was not asked to scan the series of {}: {error}",
                    shown(folder)
                );
            }
        }
        Outcome::Renamed(name.to_owned())
    }

    /// Renames `folder` to `name` and records it, when every condition of
    /// the pass holds. Returns a ready library entry of the folder.
    fn move_season_folder(
        &self,
        config: &Config,
        root: &Path,
        folder: &Path,
        name: &str,
    ) -> std::result::Result<Job, Outcome> {
        let to = folder.with_file_name(name);
        let failed = |error: String| Outcome::Failed(error);
        // Asked before any lock: a client that does not answer holds none.
        match self.transfer_files_below(folder) {
            Ok(false) => {}
            Ok(true) => return Err(kept("a transfer keeps its data in it")),
            Err(error) => return Err(busy(format!("the transfers cannot be read: {error}"))),
        }
        // An import chooses its folder before it takes the library lock:
        // the gate keeps it out from that choice until its job records its
        // files.
        let _gate = match self.import_gate.try_write() {
            Ok(gate) => gate,
            Err(TryLockError::WouldBlock) => return Err(busy("an import is in progress")),
            Err(TryLockError::Poisoned(_)) => return Err(failed("Internal lock poisoned".into())),
        };
        let _lock = match organizer::try_import_lock(root) {
            Ok(Some(lock)) => lock,
            Ok(None) => return Err(busy("an import is in progress")),
            Err(error) => return Err(kept(format!("the library lock cannot be taken: {error}"))),
        };
        let entries = season_folder_entries(config, root, folder, &to).map_err(kept)?;
        let jobs = self.jobs_below(folder, None)?;
        let ready: Vec<&Job> = jobs.iter().filter(|job| job.state == "ready").collect();
        if let Some(job) = jobs.iter().find(|job| job.shared_file.is_some()) {
            return Err(kept(format!(
                "it holds a file several episodes share, whose place job {} records",
                job.id
            )));
        }
        let below = |path: &str| Path::new(path).starts_with(folder);
        if let Some(job) = jobs.iter().find(|job| {
            job.files.iter().any(|file| below(file))
                || job.request.source_path.as_deref().is_some_and(below)
        }) {
            return Err(kept(format!("job {} takes its file from it", job.id)));
        }
        if jobs.len() > store::MAX_MOVED_JOBS {
            return Err(kept("too many requests name it"));
        }
        if let Some(job) = jobs.iter().find(|job| {
            job.lease_id.is_some()
                || !matches!(job.state.as_str(), "ready" | "failed" | "cancelled")
        }) {
            return Err(busy(format!("job {} of it is under way", job.id)));
        }
        for entry in &entries {
            let path = folder.join(entry);
            let tracked = ready.iter().any(|job| {
                job.imports
                    .iter()
                    .chain(&job.subtitles)
                    .any(|file| Path::new(file) == path)
            });
            if !tracked {
                return Err(kept(format!(
                    "it holds {entry}, which Mynou does not track"
                )));
            }
        }
        let Some(&first) = ready.first() else {
            return Err(kept("no library entry has its files in it"));
        };
        let series: BTreeSet<u64> = jobs.iter().filter_map(|job| job.request.tmdb_id).collect();
        if lock(&self.replacements)
            .map_err(failed)?
            .busy_with(folder, &series)
        {
            return Err(busy("a replacement of the series is under way"));
        }
        // From here on nothing else changes the requests or the check.
        let mut store = lock(&self.store).map_err(failed)?;
        if !store.writable() {
            return Err(kept("the job store saves no change until Mynou restarts"));
        }
        // Read again while nothing changes them: the same jobs, as they were.
        let again = self.jobs_below(folder, Some(&mut store))?;
        if again.len() != jobs.len()
            || !again
                .iter()
                .zip(&jobs)
                .all(|(again, job)| again.id == job.id && same_paths(again, job))
        {
            return Err(busy("its requests changed while it was looked at"));
        }
        let mut check = lock(&self.library_check).map_err(failed)?;
        if check.reads_below(folder) {
            return Err(busy("the library check has files in it to read"));
        }
        if season_folder_entries(config, root, folder, &to).map_err(kept)? != entries {
            return Err(busy("its files changed while it was looked at"));
        }
        // Imports found before the rename are found after it.
        let found: Vec<Job> = ready
            .iter()
            .filter(|job| organizer::check_retained_imports(job, config).is_ok())
            .map(|job| moved(job, folder, &to))
            .collect();
        let ids: Vec<String> = jobs.iter().map(|job| job.id.clone()).collect();
        let message = format!(
            "season folder {} renamed {name}",
            folder.file_name().unwrap_or_default().to_string_lossy()
        );
        organizer::rename_folder(folder, &to, || {
            for job in &found {
                organizer::check_retained_imports(job, config)
                    .map_err(|error| format!("job {}: {error}", job.id))?;
            }
            store
                .move_library_folder(&ids, folder, &to, &message)
                .map(drop)
        })
        .map_err(failed)?;
        check.moved(folder, &to);
        drop(check);
        drop(store);
        if let Ok(mut replacements) = lock(&self.replacements) {
            replacements.moved(folder, &to);
        }
        // Built again from the store, which changed, at the next answer.
        if let Ok(Some(mut titles)) = try_lock(&self.library_titles) {
            *titles = Default::default();
        }
        Ok(moved(first, folder, &to))
    }

    /// Every job that names a path below `folder`, all jobs read page by
    /// page: from `held`, the store already locked, or else each page under
    /// the store's lock.
    fn jobs_below(
        &self,
        folder: &Path,
        mut held: Option<&mut Store>,
    ) -> std::result::Result<Vec<Job>, Outcome> {
        let mut found = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_JOB_PAGES {
            if self.stopped.load(Ordering::Acquire) {
                return Err(busy("Mynou is stopping"));
            }
            let page = match held.as_deref_mut() {
                Some(store) => store.page(after.as_deref(), 200),
                None => lock(&self.store).and_then(|mut store| store.page(after.as_deref(), 200)),
            }
            .map_err(|error| kept(format!("the requests cannot be read: {error}")))?;
            found.extend(page.jobs.into_iter().filter(|job| names_below(job, folder)));
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(found),
            }
        }
        Err(kept("there are too many requests to read them all"))
    }
}

#[cfg(test)]
#[path = "seasons_tests.rs"]
mod tests;
