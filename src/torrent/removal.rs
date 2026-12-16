//! Deleting the files of a removed transfer that was added to a folder.
//!
//! Such a folder is the user's: it may hold anything, and other transfers may
//! seed the same files. Only files the torrent lists go, and of those only the
//! ones known to be the torrent's (`check::Known`), at a path that no
//! transfer that stays uses, and out of the library. The folders this leaves
//! empty go too, below the folder the torrent was added to. No link is
//! followed, and deleting again what an interruption left is safe.
use super::*;
use std::{fmt, os::unix::fs::MetadataExt};

/// Where a transfer added to a folder has its files.
struct Place {
    base: PathBuf,
    /// Each file's path and length, padding left out.
    files: Vec<(PathBuf, u64)>,
}

/// A file of the transfer being removed.
struct Listed {
    /// Its path from the download folder.
    relative: PathBuf,
    length: u64,
    /// Its place in the metadata.
    index: usize,
}

/// Where each transfer has its files, `None` in a folder of its own. Neither
/// ever changes for a transfer, so each is read once, at the first deletion.
#[derive(Default)]
pub(super) struct Places(BTreeMap<String, Option<Place>>);

/// The files a removal found, and what became of them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Outcome {
    pub deleted: usize,
    /// Kept: another transfer uses them.
    pub shared: usize,
    /// Kept: they are in the library.
    pub library: usize,
    /// Kept: nothing says that they are the torrent's.
    pub unknown: usize,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} deleted", self.deleted)?;
        for (kept, why) in [
            (self.shared, "another transfer uses"),
            (self.library, "in the library"),
            (self.unknown, "not known to be the torrent's"),
        ] {
            if kept > 0 {
                write!(f, ", {kept} kept ({why})")?;
            }
        }
        Ok(())
    }
}

/// The entry at `path`, as the devices and inodes of its folder and of the
/// file. A file system may take two spellings of a name, in another case or
/// Unicode form, for one entry; a hard link in another folder is another one.
fn entry(path: &Path) -> Option<[u64; 4]> {
    let file = fs::symlink_metadata(path).ok()?;
    let folder = fs::metadata(path.parent()?).ok()?;
    Some([folder.dev(), folder.ino(), file.dev(), file.ino()])
}

/// Whether `relative`, below `root`, is in one of `folders`, each a device
/// and inode.
fn inside(root: &Path, relative: &Path, folders: &[(u64, u64)]) -> bool {
    let held = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|found| folders.contains(&(found.dev(), found.ino())))
    };
    let mut path = root.to_path_buf();
    !folders.is_empty()
        && (held(&path)
            || relative.components().any(|part| {
                path.push(part);
                held(&path)
            }))
}

impl Places {
    /// Where transfer `id` has its files, if it was added to a folder.
    fn of(
        &mut self,
        config: &DownloadConfig,
        jobs: &BTreeMap<String, Job>,
        id: &str,
    ) -> Result<Option<&Place>> {
        if !self.0.contains_key(id) {
            let place = |job: &Job| {
                let (folder, meta) = (job.check.folder.as_ref()?, job.meta.as_ref()?);
                let base = config.data_dir.join(folder);
                let files = meta.files.iter().filter(|file| !file.padding);
                let files = files.map(|file| (base.join(&file.path), file.length));
                Some(Place {
                    files: files.collect(),
                    base,
                })
            };
            let found = match jobs.get(id) {
                Some(job) => place(job),
                None if check::load_folder(config, id)?.is_none() => None,
                None => place(&load_job(config, id)?),
            };
            self.0.insert(id.to_owned(), found);
        }
        Ok(self.0.get(id).and_then(Option::as_ref))
    }

    /// Forgets a transfer that was removed.
    pub(super) fn forget(&mut self, id: &str) {
        self.0.remove(id);
    }

    /// Which of `files`, by position, a transfer other than `id` uses, and the
    /// folders that other transfers were added to. One that is being removed
    /// with its files too does not count.
    fn used(
        &mut self,
        (config, index): (&DownloadConfig, &Mutex<index::TransferIndex>),
        jobs: &BTreeMap<String, Job>,
        id: &str,
        files: &[Listed],
    ) -> Result<(BTreeSet<usize>, BTreeSet<PathBuf>)> {
        let mut bases = BTreeSet::new();
        let mut paths = BTreeMap::new();
        let mut entries: BTreeMap<_, Vec<usize>> = BTreeMap::new();
        let mut lengths = BTreeSet::new();
        for (at, file) in files.iter().enumerate() {
            let path = config.data_dir.join(&file.relative);
            let entry = entry(&path);
            if let Some(entry) = entry {
                entries.entry(entry).or_default().push(at);
            }
            paths.insert(path, (at, entry));
            lengths.insert(file.length);
        }
        let mut used = BTreeSet::new();
        // The file at a path, and the same one under another spelling, which
        // is as long when its length is known.
        let mut hold = |path: &Path, length: Option<u64>| {
            let known = paths.get(path);
            let entry = match known {
                Some((_, entry)) => *entry,
                None if length.is_none_or(|length| lengths.contains(&length)) => entry(path),
                None => None,
            };
            used.extend(known.map(|(at, _)| *at));
            used.extend(
                entry
                    .and_then(|entry| entries.get(&entry))
                    .into_iter()
                    .flatten(),
            );
        };
        let locked = || {
            let index = index.lock();
            index.map_err(|_| "Native transfer index lock is poisoned".to_owned())
        };
        let mut after: Option<String> = None;
        loop {
            let (ids, next, _, _) =
                locked()?.page(after.as_deref(), crate::inventory::MAX_PAGE_ROWS)?;
            for other in ids.iter().filter(|other| *other != id) {
                let leaving = |job: &Job| job.removing == Some(true);
                if jobs.get(other).is_some_and(leaving) {
                    continue;
                }
                match self.of(config, jobs, other) {
                    Ok(None) => {}
                    Ok(Some(place)) => {
                        bases.insert(place.base.clone());
                        for (path, length) in &place.files {
                            hold(path, Some(*length));
                        }
                    }
                    // Its own state is damaged: the catalog lists its files
                    // too, where they were when it was last loaded.
                    Err(error) => {
                        let record = locked()?.get(other).ok().flatten();
                        let listed = record.map(|record| record.status.files);
                        // Not so if the download folder changed since, which
                        // only the name of a folder below it can tell.
                        let folder = check::folder_text(config, other).ok().flatten();
                        let folder = folder.filter(|folder| !folder.is_empty());
                        let base = folder.map(|folder| config.data_dir.join(folder));
                        let here = |files: &Vec<PathBuf>| {
                            let below = |file: &PathBuf| {
                                base.as_ref().is_some_and(|base| file.starts_with(base))
                            };
                            !files.is_empty() && files.iter().all(below)
                        };
                        let Some(listed) = listed.filter(here) else {
                            return Err(format!(
                                "No file was deleted: what transfer {other} uses is unknown ({error})"
                            ));
                        };
                        for path in &listed {
                            hold(path, None);
                        }
                    }
                }
            }
            match next {
                Some(next) => after = Some(next),
                None => return Ok((used, bases)),
            }
        }
    }

    /// Deletes the files of `job`, a transfer added to a folder that is being
    /// removed. `jobs` holds the other loaded transfers; the caller keeps it
    /// locked, so none is added over these files meanwhile. A transfer being
    /// removed with its files too does not keep them. An error leaves what it
    /// could not delete for another removal.
    pub(super) fn delete(
        &mut self,
        (config, index): (&DownloadConfig, &Mutex<index::TransferIndex>),
        jobs: &BTreeMap<String, Job>,
        mode: &ClientMode,
        job: &Job,
    ) -> Result<Outcome> {
        let _call = storage::enter(Root::Downloads);
        let id = &job.status.id;
        let (Some(folder), Some(meta)) = (&job.check.folder, &job.meta) else {
            return Err("This transfer was not added to a folder".into());
        };
        // On a disk that is not there, every file would look deleted.
        if !fs::symlink_metadata(&config.data_dir).is_ok_and(|found| found.is_dir()) {
            return Err("The download folder is not there, so no file was deleted".into());
        }
        let files: Vec<Listed> = meta
            .files
            .iter()
            .enumerate()
            .filter(|(_, file)| !file.padding)
            .map(|(index, file)| Listed {
                relative: folder.join(&file.path),
                length: file.length,
                index,
            })
            .collect();
        let (used, bases) = self.used((config, index), jobs, id, &files)?;
        let library: Vec<(u64, u64)> = mode
            .library
            .iter()
            .filter_map(|root| fs::metadata(root).ok())
            .map(|root| (root.dev(), root.ino()))
            .collect();
        let base = config.data_dir.join(folder);
        let mut known = check::Known::of(config, id, meta, &base);
        let mut outcome = Outcome::default();
        let mut doomed = Vec::new();
        let mut failure = None;
        let mut folders = BTreeSet::new();
        for (at, file) in files.iter().enumerate() {
            let relative = file.relative.as_path();
            let parents = relative.ancestors().skip(1);
            folders.extend(parents.take_while(|parent| *parent != folder));
            // A link or a special file on the way is not the torrent's.
            let Ok(path) = confined(&config.data_dir, relative) else {
                outcome.unknown += 1;
                continue;
            };
            let found = match fs::symlink_metadata(&path) {
                Ok(found) => found,
                Err(error) => {
                    if !gone(&error) {
                        failure.get_or_insert(error);
                    }
                    continue;
                }
            };
            if used.contains(&at) {
                outcome.shared += 1;
            } else if inside(&config.data_dir, relative, &library) {
                outcome.library += 1;
            } else if known.holds(file.index, &found) {
                doomed.push((relative, check::Stamp::of(&found)));
            } else {
                outcome.unknown += 1;
            }
        }
        // Only now: a file may be known by a piece it shares with another.
        // Reading pieces takes a while, so each must still be the one judged.
        for (relative, judged) in doomed {
            let Ok(path) = confined(&config.data_dir, relative) else {
                outcome.unknown += 1;
                continue;
            };
            let result = match fs::symlink_metadata(&path) {
                Ok(now) if check::Stamp::of(&now) != judged => {
                    outcome.unknown += 1;
                    continue;
                }
                Ok(_) => fs::remove_file(path),
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => outcome.deleted += 1,
                Err(error) if gone(&error) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        // The deepest first. One that still holds anything is not removed.
        for relative in folders.into_iter().rev() {
            if let Ok(path) = confined(&config.data_dir, relative)
                && !bases.contains(&path)
                && !inside(&config.data_dir, relative, &library)
            {
                let _ = fs::remove_dir(path);
            }
        }
        match failure {
            None => Ok(outcome),
            Some(error) => Err(format!("Could not delete all its files: {error}")),
        }
    }
}

/// Whether nothing is at a path, or can be, as at one too long.
fn gone(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidFilename, NotADirectory, NotFound};
    matches!(error.kind(), NotFound | NotADirectory | InvalidFilename)
}
