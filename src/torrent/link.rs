//! Cross-seeds placed as hard links of a complete transfer's files, then
//! added as torrents over files already on disk. Nothing is ever copied, and
//! Mynou never writes into a file that has other hard links.
use super::*;
use std::{ffi::OsString, os::unix::fs::MetadataExt};

/// Why a cross-seed is not linked: a hard link needs one disk.
pub const LINK_OTHER_DISK: &str = "The cross-seed folder is on another disk than its source";
/// Why a cross-seed is not linked: another file is already at one of its paths.
pub const LINK_TAKEN: &str = "Another file is already where a cross-seed file goes";

/// A file of the cross-seed: the source's file and where its link goes.
struct Link {
    from: PathBuf,
    to: PathBuf,
}

/// A link made by this placement, removed again if the torrent is not added.
struct Made {
    path: PathBuf,
    from: PathBuf,
    device: u64,
    inode: u64,
}

impl Client {
    /// Places a cross-seed of a complete transfer in `folder`, relative to
    /// the download folder, as hard links of the source's files
    /// (`folder/<torrent name>/…`), then adds it to seed once its check finds
    /// every piece; with a missing piece it stays paused. `mapping` names the
    /// source file, by metadata index, of each of the cross-seed's files in
    /// order: only an empty file may have none, and it is left out.
    /// `seed_only` adds it as [`Client::add_if_complete`] does: it then never
    /// downloads, even once it is resumed or checked again.
    ///
    /// A source on another disk is refused, never copied. A path that already
    /// holds a link of its source file is kept, and any other file there
    /// refuses the placement. If the torrent cannot be added, the links made
    /// here are removed again; the source's files are never changed.
    pub fn link_cross_seed(
        &self,
        source_id: &str,
        metadata: &[u8],
        mapping: &[Option<usize>],
        folder: &str,
        seed_only: bool,
    ) -> Result<DownloadStatus> {
        let meta = Meta::parse(metadata)?;
        let relative = check::parse_folder(&self.config, folder)?;
        if relative.as_os_str().is_empty() {
            return Err("A cross-seed is linked into a folder of the download folder".into());
        }
        let known = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .alias(meta.v1, meta.v2)?;
        if known.is_some() {
            return Err("This torrent is already in the client".into());
        }
        let links = self.links(source_id, &meta, mapping)?;
        let made = place(&self.config.data_dir.join(&relative), &links)?;
        self.add_if_complete(metadata, folder, seed_only)
            .inspect_err(|_| unplace(&made))
    }

    /// Each file of the cross-seed with the source's file it links.
    fn links(&self, source_id: &str, meta: &Meta, mapping: &[Option<usize>]) -> Result<Vec<Link>> {
        let (original, root) = {
            let mut jobs = self
                .jobs
                .lock()
                .map_err(|_| "BitTorrent state lock is poisoned")?;
            self.load(&mut jobs, source_id)?;
            let source = jobs
                .get(source_id)
                .ok_or("Unknown cross-seed source transfer")?;
            if !source.status.ready
                || source.failed
                || source.removing.is_some()
                || source.cross_seed.is_some()
            {
                return Err("Cross-seed source must be a fully verified ordinary transfer".into());
            }
            let original = source.meta.clone().ok_or("Missing source metadata")?;
            (original, job_base(&self.config, source))
        };
        let files: Vec<_> = meta.files.iter().filter(|file| !file.padding).collect();
        if files.len() != mapping.len() {
            return Err("The mapping must name a source file for each file".into());
        }
        let mut used = BTreeSet::new();
        let mut links = Vec::new();
        for (file, pick) in files.into_iter().zip(mapping) {
            let Some(index) = *pick else {
                if file.length == 0 {
                    continue;
                }
                return Err("Every file of a linked cross-seed must be one of its source".into());
            };
            let from = original
                .files
                .get(index)
                .filter(|from| !from.padding && from.length == file.length)
                .ok_or("A mapped source file has another length")?;
            if !used.insert(index) {
                return Err("Two files of the cross-seed map to one source file".into());
            }
            links.push(Link {
                from: confined(&root, &from.path)?,
                to: file.path.clone(),
            });
        }
        if links.is_empty() {
            return Err("The cross-seed shares no file with its source".into());
        }
        Ok(links)
    }

    /// The names directly in `folder`, relative to the download folder, that
    /// hold a file of a transfer.
    pub fn held_names(&self, folder: &str) -> Result<BTreeSet<OsString>> {
        let base = self.config.data_dir.join(folder);
        let mut names = BTreeSet::new();
        let mut after: Option<String> = None;
        loop {
            let mut index = self
                .index
                .lock()
                .map_err(|_| "Native transfer index lock is poisoned")?;
            let (ids, next, _, _) = index.page(after.as_deref(), 200)?;
            for id in ids {
                let Some(record) = index.get(&id)? else {
                    continue;
                };
                for file in &record.status.files {
                    let first = file
                        .strip_prefix(&base)
                        .ok()
                        .and_then(|rest| rest.components().next());
                    if let Some(first) = first {
                        names.insert(first.as_os_str().to_owned());
                    }
                }
            }
            match next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        Ok(names)
    }
}

/// Makes each link below `base`, on the disk of the source's files. Every
/// source and path is inspected before the first link: a source on another
/// disk or a path that holds another file refuses the whole placement.
fn place(base: &Path, links: &[Link]) -> Result<Vec<Made>> {
    prepare_base(base, false)?;
    let Ok(folder) = fs::symlink_metadata(base) else {
        return Err("Could not inspect the cross-seed folder".into());
    };
    let mut planned = Vec::with_capacity(links.len());
    for link in links {
        let Ok(source) = fs::symlink_metadata(&link.from) else {
            return Err("Could not inspect the source's file".into());
        };
        if !source.is_file() {
            return Err("The source's file is not a regular file".into());
        }
        if source.dev() != folder.dev() {
            return Err(LINK_OTHER_DISK.into());
        }
        let path = confined(base, &link.to)?;
        match fs::symlink_metadata(&path) {
            // A link of the same file is already there.
            Ok(found) if (found.dev(), found.ino()) == (source.dev(), source.ino()) => {}
            Ok(_) => return Err(LINK_TAKEN.into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                planned.push((link, source));
            }
            Err(_) => return Err("Could not inspect the cross-seed folder".into()),
        }
    }
    let mut made = Vec::with_capacity(planned.len());
    for (link, source) in planned {
        match hard_link(base, link) {
            Ok(path) => made.push(Made {
                path,
                from: link.from.clone(),
                device: source.dev(),
                inode: source.ino(),
            }),
            Err(error) => {
                unplace(&made);
                return Err(error);
            }
        }
    }
    Ok(made)
}

/// Links one file below `base`, creating its folders.
fn hard_link(base: &Path, link: &Link) -> Result<PathBuf> {
    let parent = confined(base, &link.to)?
        .parent()
        .map(Path::to_path_buf)
        .ok_or("A cross-seed file has no folder")?;
    fs::create_dir_all(&parent).map_err(|_| "Could not create the cross-seed folder")?;
    // Checked again: no folder on the way may have become a link.
    let path = confined(base, &link.to)?;
    match fs::hard_link(&link.from, &path) {
        Ok(()) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            Err(LINK_OTHER_DISK.into())
        }
        Err(_) => Err("Could not link the cross-seed's file".into()),
    }
}

/// Removes the links a placement made, each only while it is still a link of
/// its source and the source still holds the same file: no data goes away.
fn unplace(made: &[Made]) {
    let same = |path: &Path, link: &Made| {
        fs::symlink_metadata(path)
            .is_ok_and(|found| found.dev() == link.device && found.ino() == link.inode)
    };
    for link in made.iter().rev() {
        if same(&link.path, link) && same(&link.from, link) {
            let _ = fs::remove_file(&link.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "mynou-link-{name}-{}-{}",
            std::process::id(),
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn link(from: &Path, to: &str) -> Link {
        Link {
            from: from.to_path_buf(),
            to: PathBuf::from(to),
        }
    }

    #[test]
    fn links_are_made_all_or_none_and_removed_only_while_their_source_holds_the_file() {
        let root = scratch("place");
        let video = root.join("source/video.bin");
        let notes = root.join("source/notes.txt");
        fs::create_dir_all(root.join("source")).unwrap();
        fs::write(&video, b"video bytes").unwrap();
        fs::write(&notes, b"notes").unwrap();
        let base = root.join("linked");
        let links = [
            link(&video, "Name/video.bin"),
            link(&notes, "Name/notes.txt"),
        ];
        let made = place(&base, &links).unwrap();
        assert_eq!(made.len(), 2);
        let identity = |path: &Path| {
            let file = fs::metadata(path).unwrap();
            (file.dev(), file.ino())
        };
        assert_eq!(identity(&base.join("Name/video.bin")), identity(&video));
        // Links already there are kept and not made again.
        assert!(place(&base, &links).unwrap().is_empty());
        // Another file at one path refuses the placement before any link.
        fs::create_dir_all(base.join("Other")).unwrap();
        fs::write(base.join("Other/notes.txt"), b"other").unwrap();
        let other = [
            link(&video, "Other/video.bin"),
            link(&notes, "Other/notes.txt"),
        ];
        assert_eq!(place(&base, &other).err().as_deref(), Some(LINK_TAKEN));
        assert!(!base.join("Other/video.bin").exists());
        // Removing a placement keeps every source file.
        unplace(&made);
        assert!(!base.join("Name/video.bin").exists());
        assert_eq!(fs::read(&video).unwrap(), b"video bytes");
        // A link whose source no longer holds its file is never removed.
        let made = place(&base, &links).unwrap();
        fs::remove_file(&notes).unwrap();
        unplace(&made);
        assert_eq!(fs::read(base.join("Name/notes.txt")).unwrap(), b"notes");
        assert!(!base.join("Name/video.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
