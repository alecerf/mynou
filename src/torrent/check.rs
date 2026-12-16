//! Torrents added over data that may already be on disk, checked where they
//! are, as a torrent client does.
//!
//! A check hashes the files in place and only reads them. It saves what it
//! found in a checkpoint: each file's size, modification time and inode, the
//! pieces found valid, and how far it went. A check that stops continues where
//! it was, and while the files still match the checkpoint, loading the
//! transfer again trusts it instead of hashing the data. Completed downloads
//! write the same checkpoint, so a seed that is loaded again hashes nothing.
use super::*;

/// How often a running check saves how far it went.
const SAVE_EVERY: Duration = Duration::from_secs(30);
/// How often a running check shows its progress.
const SHOW_EVERY: Duration = Duration::from_secs(1);
/// Times a check starts again because files changed under it, before it fails.
const RESTARTS: usize = 3;
const MAX_CHECKPOINT: u64 = 16 * 1024 * 1024;
/// Bytes of a folder name, relative to the download folder.
const MAX_FOLDER: usize = 1024;
/// Held until checked, then paused.
const HOLD: &[u8] = b"hold\n";
/// Held until checked, then seeding if complete and paused otherwise.
const UNTIL_COMPLETE: &[u8] = b"complete\n";
/// Why a transfer with missing pieces does not download them.
const WAITING: &str = "Some pieces are missing; they download once downloads are on";
/// The state file that keeps a torrent added to a folder seeding only.
const SEED_ONLY: &str = "seedonly";
/// The state file that names the files a transfer's downloads made in the
/// folder it was added to.
const MADE: &str = "made";
/// Bytes a removal reads, at most, of files that changed since their check.
const MAX_READ_AGAIN: u64 = 256 * 1024 * 1024;
/// Why a torrent added to seed only does not download its missing pieces.
pub(super) const SEED_ONLY_MISSING: &str =
    "Some pieces are missing; this torrent only seeds, so they never download";

/// Where a transfer's files are and what is known of them.
#[derive(Default)]
pub(super) struct State {
    /// The folder, relative to the download folder, that a torrent was added
    /// to; `None` keeps the files in the transfer's own folder.
    pub folder: Option<PathBuf>,
    /// Added paused: checked, then paused, without announcing or meeting a
    /// peer before it is resumed.
    pub held: bool,
    /// Held only until checked: a complete torrent then seeds, and one with
    /// a missing piece stays paused, so it never downloads or writes.
    pub until_complete: bool,
    /// Added to seed only what is already here: its missing pieces never
    /// download, even once it is resumed or checked again.
    pub seed_only: bool,
    /// Its pieces are known from a check, or a checkpoint that still matches.
    pub checked: bool,
    /// A check runs now.
    pub checking: bool,
}

/// A file as a check found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    length: u64,
    seconds: i64,
    nanos: i64,
    device: u64,
    inode: u64,
}

impl Stamp {
    pub(super) fn of(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            length: metadata.len(),
            seconds: metadata.mtime(),
            nanos: metadata.mtime_nsec(),
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// What a check found, and how far it went.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Checkpoint {
    /// One per metadata file: `None` for padding and for a missing file.
    stamps: Vec<Option<Stamp>>,
    /// The first piece not checked yet.
    next: usize,
    have: Vec<bool>,
}

impl Checkpoint {
    fn new(meta: &Meta, stamps: Vec<Option<Stamp>>) -> Self {
        Self {
            stamps,
            next: 0,
            have: vec![false; meta.count()],
        }
    }

    fn finished(&self) -> bool {
        self.next >= self.have.len()
    }

    fn complete(&self) -> bool {
        self.finished() && self.have.iter().all(|have| *have)
    }

    fn encode(&self) -> Vec<u8> {
        let files = self
            .stamps
            .iter()
            .map(|stamp| {
                Value::List(stamp.map_or_else(Vec::new, |stamp| {
                    vec![
                        Value::Int(stamp.length as i64),
                        Value::Int(stamp.seconds),
                        Value::Int(stamp.nanos),
                        Value::Int(stamp.device as i64),
                        Value::Int(stamp.inode as i64),
                    ]
                }))
            })
            .collect();
        let mut bits = vec![0u8; self.have.len().div_ceil(8)];
        for (index, _) in self.have.iter().enumerate().filter(|(_, have)| **have) {
            bits[index / 8] |= 0x80 >> (index % 8);
        }
        crate::bencode::encode(&Value::Dict(BTreeMap::from([
            (b"files".to_vec(), Value::List(files)),
            (b"have".to_vec(), Value::Bytes(bits)),
            (b"next".to_vec(), Value::Int(self.next as i64)),
            (b"pieces".to_vec(), Value::Int(self.have.len() as i64)),
        ])))
    }

    /// A checkpoint of this metadata's geometry, or `None`.
    fn decode(bytes: &[u8], meta: &Meta) -> Option<Self> {
        let Value::Dict(fields) = crate::bencode::parse(bytes).ok()? else {
            return None;
        };
        let int = |key: &[u8]| match fields.get(key) {
            Some(Value::Int(number)) => usize::try_from(*number).ok(),
            _ => None,
        };
        let pieces = int(b"pieces")?;
        let next = int(b"next")?;
        let Some(Value::Bytes(bits)) = fields.get(b"have".as_slice()) else {
            return None;
        };
        let Some(Value::List(files)) = fields.get(b"files".as_slice()) else {
            return None;
        };
        if pieces != meta.count()
            || next > pieces
            || bits.len() != pieces.div_ceil(8)
            || files.len() != meta.files.len()
        {
            return None;
        }
        let stamps = files
            .iter()
            .map(|file| match file {
                Value::List(parts) => match parts.as_slice() {
                    [] => Some(None),
                    [
                        Value::Int(length),
                        Value::Int(seconds),
                        Value::Int(nanos),
                        Value::Int(device),
                        Value::Int(inode),
                    ] => Some(Some(Stamp {
                        length: u64::try_from(*length).ok()?,
                        seconds: *seconds,
                        nanos: *nanos,
                        device: *device as u64,
                        inode: *inode as u64,
                    })),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            stamps,
            next,
            have: (0..pieces)
                .map(|index| bits[index / 8] & (0x80 >> (index % 8)) != 0)
                .collect(),
        })
    }
}

/// Each file of the torrent as it is now under `base`.
fn stamps(meta: &Meta, base: &Path) -> Result<Vec<Option<Stamp>>> {
    let _call = storage::enter(Root::Downloads);
    meta.files
        .iter()
        .map(|file| -> Result<Option<Stamp>> {
            if file.padding {
                return Ok(None);
            }
            let path = confined(base, &file.path)?;
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => Ok(Some(Stamp::of(&metadata))),
                Ok(_) => Err("Links and special files are not allowed in downloads".into()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err("Could not inspect media file".into()),
            }
        })
        .collect()
}

/// Pieces that touch a missing file, or one of the wrong size: they are not
/// valid, and are not read.
fn absent(meta: &Meta, stamps: &[Option<Stamp>]) -> Vec<bool> {
    let count = meta.count();
    let piece = meta.piece_length as u64;
    let mut absent = vec![false; count];
    for (file, stamp) in meta.files.iter().zip(stamps) {
        if file.padding
            || file.length == 0
            || matches!(stamp, Some(stamp) if stamp.length == file.length)
        {
            continue;
        }
        let first = (file.offset / piece) as usize;
        let last = ((file.offset + file.length - 1) / piece) as usize;
        for flag in &mut absent[first.min(count)..(last + 1).min(count)] {
            *flag = true;
        }
    }
    absent
}

fn checkpoint_path(config: &DownloadConfig, id: &str) -> PathBuf {
    config.state_dir.join(format!("{id}.check"))
}

/// The saved checkpoint, as written, if there is one.
fn saved(config: &DownloadConfig, id: &str) -> Option<Vec<u8>> {
    read_state(&checkpoint_path(config, id))
}

/// A state file of a check, as written, if there is one.
fn read_state(path: &Path) -> Option<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    private_state_file(&metadata).ok()?;
    if metadata.len() > MAX_CHECKPOINT {
        return None;
    }
    let mut bytes = Vec::new();
    crate::store::open_inspected(path, &metadata)
        .ok()?
        .take(MAX_CHECKPOINT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

fn load(config: &DownloadConfig, id: &str, meta: &Meta) -> Option<Checkpoint> {
    Checkpoint::decode(&saved(config, id)?, meta)
}

/// The device and inode of each file that is not empty, as the last check or
/// completed download of the transfer found them: what tells hard links of
/// one file apart from copies. Read from the state folder only, never from
/// the files; empty without a checkpoint.
pub(super) fn identities(config: &DownloadConfig, id: &str) -> Vec<(u64, u64)> {
    let parsed = saved(config, id).and_then(|bytes| crate::bencode::parse(&bytes).ok());
    let Some(Value::Dict(fields)) = parsed else {
        return Vec::new();
    };
    let Some(Value::List(files)) = fields.get(b"files".as_slice()) else {
        return Vec::new();
    };
    let mut found: Vec<(u64, u64)> = files
        .iter()
        .filter_map(|file| match file {
            Value::List(parts) => match parts.as_slice() {
                [
                    Value::Int(length),
                    Value::Int(_),
                    Value::Int(_),
                    Value::Int(device),
                    Value::Int(inode),
                ] if *length > 0 && *inode != 0 => Some((*device as u64, *inode as u64)),
                _ => None,
            },
            _ => None,
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// The files that a transfer's downloads made, by metadata index, with the
/// inode each had then; none when that is not known.
fn made(config: &DownloadConfig, id: &str) -> BTreeMap<usize, u64> {
    let bytes = read_state(&config.state_dir.join(format!("{id}.{MADE}")));
    let parsed = bytes.and_then(|bytes| crate::bencode::parse(&bytes).ok());
    let Some(Value::List(files)) = parsed else {
        return BTreeMap::new();
    };
    files
        .iter()
        .filter_map(|file| match file {
            Value::List(parts) => match parts.as_slice() {
                [Value::Int(index), Value::Int(inode)] => {
                    Some((usize::try_from(*index).ok()?, *inode as u64))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Remembers the files a download just made in the folder a torrent was added
/// to, each a metadata index and an inode: no check can tell them from the
/// user's files before they hold a piece.
pub(super) fn record_made(
    config: &DownloadConfig,
    id: &str,
    files: &BTreeMap<usize, u64>,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let mut known = made(config, id);
    known.extend(files);
    let files = known
        .into_iter()
        .map(|(index, inode)| Value::List(vec![Value::Int(index as i64), Value::Int(inode as i64)]))
        .collect();
    atomic_write(
        &config.state_dir.join(format!("{id}.{MADE}")),
        &crate::bencode::encode(&Value::List(files)),
    )
}

/// What tells whether a file under one of the torrent's names is the
/// torrent's, so that a removal may delete it.
pub(super) struct Known<'a> {
    meta: &'a Meta,
    base: &'a Path,
    point: Option<Checkpoint>,
    made: BTreeMap<usize, u64>,
    /// Bytes it may still read.
    unread: u64,
}

impl<'a> Known<'a> {
    pub(super) fn of(config: &DownloadConfig, id: &str, meta: &'a Meta, base: &'a Path) -> Self {
        Self {
            meta,
            base,
            point: load(config, id, meta),
            made: made(config, id),
            unread: MAX_READ_AGAIN,
        }
    }

    /// Whether the file `found` under the name of file `index` is the
    /// torrent's: the last check found a valid piece in it or, when no check
    /// knows a piece of it, a download that did not complete yet made it. One
    /// that changed since that check must still hold such a piece. Nothing
    /// says so of a file not checked yet, of another length, or with no valid
    /// piece: it may be anything under the same name. An empty file holds
    /// nothing to lose.
    pub(super) fn holds(&mut self, index: usize, found: &fs::Metadata) -> bool {
        let now = Stamp::of(found);
        if !found.is_file() || now.length == 0 {
            return found.is_file();
        }
        let file = &self.meta.files[index];
        if now.length != file.length {
            return false;
        }
        let made = self.made.get(&index) == Some(&now.inode);
        let Some(point) = &self.point else {
            return made;
        };
        let piece = self.meta.piece_length as u64;
        let end = file.offset + file.length;
        let pieces = (file.offset / piece) as usize..=((end - 1) / piece) as usize;
        let valid = |index: &usize| point.have.get(*index) == Some(&true);
        // One piece that holds only bytes of this file says enough. One that
        // it shares may hold just a few of them: it counts only when there is
        // no other, and each must be there.
        let whole = |index: &usize| {
            let start = *index as u64 * piece;
            start >= file.offset && start + self.meta.piece_size(*index) as u64 <= end
        };
        let shared = !pieces.clone().any(|index| whole(&index));
        let known: Vec<usize> = pieces
            .filter(|index| valid(index) && (shared || whole(index)))
            .collect();
        let (Some(first), Some(last)) = (known.first(), known.last()) else {
            return made;
        };
        // The device is left out: a disk may have another number once it is
        // mounted again.
        let same = |then: &Stamp| {
            Stamp {
                device: now.device,
                ..*then
            } == now
        };
        if matches!(point.stamps.get(index), Some(Some(then)) if same(then)) {
            return true;
        }
        let mut spent = false;
        let mut on_disk = |index: usize| {
            let size = self.meta.piece_size(index) as u64;
            let Some(left) = self.unread.checked_sub(size) else {
                spent = true;
                return false;
            };
            self.unread = left;
            piece_on_disk(self.meta, self.base, index)
        };
        let mut read = BTreeSet::from([*first, known[known.len() / 2], *last]).into_iter();
        let found = if shared {
            read.all(&mut on_disk)
        } else {
            read.any(&mut on_disk)
        };
        found || (spent && made)
    }
}

/// Saves what a check found. Once every piece is valid, the files are known by
/// them and no longer by who made them.
fn save(config: &DownloadConfig, id: &str, point: &Checkpoint) -> Result<()> {
    atomic_write(&checkpoint_path(config, id), &point.encode())?;
    if point.complete() {
        forget_made(config, id)?;
    }
    Ok(())
}

/// Forgets which files the transfer's downloads made.
fn forget_made(config: &DownloadConfig, id: &str) -> Result<()> {
    match fs::remove_file(config.state_dir.join(format!("{id}.{MADE}"))) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Could not forget the files the download made".into()),
    }
}

/// Forgets what checks found, so the next one reads every piece.
pub(super) fn forget_checkpoint(config: &DownloadConfig, id: &str) -> Result<()> {
    match fs::remove_file(checkpoint_path(config, id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Could not forget the checked pieces".into()),
    }
}

/// The saved checkpoint, if the files still match it.
fn trusted(config: &DownloadConfig, id: &str, meta: &Meta, base: &Path) -> Option<Checkpoint> {
    let point = load(config, id, meta)?;
    (stamps(meta, base).ok()? == point.stamps).then_some(point)
}

/// Remembers a transfer that just completed, so that loading it again does
/// not hash its data. Without it, the transfer is only verified again.
pub(super) fn record_complete(config: &DownloadConfig, id: &str, meta: &Meta, base: &Path) {
    let result = stamps(meta, base).and_then(|stamps| {
        save(
            config,
            id,
            &Checkpoint {
                stamps,
                next: meta.count(),
                have: vec![true; meta.count()],
            },
        )
    });
    if let Err(error) = result {
        crate::warn!("Could not remember the verified pieces of {id}: {error}");
    }
}

/// Publishes what a check found: a complete torrent is ready to seed.
fn apply(job: &mut Job, meta: &Meta, base: &Path, point: &Checkpoint) {
    let held = point.have.iter().filter(|have| **have).count();
    let verified = point
        .have
        .iter()
        .enumerate()
        .filter(|(_, have)| **have)
        .map(|(index, _)| verified_piece_bytes(meta, index))
        .sum();
    job.counters.verified.store(verified, Ordering::Relaxed);
    job.check.checked = true;
    job.status.files = meta
        .files
        .iter()
        .filter(|file| !file.padding)
        .map(|file| base.join(&file.path))
        .collect();
    let complete = held == point.have.len();
    job.status.ready = complete;
    job.status.selected_ready = complete;
    job.status.progress = if point.have.is_empty() {
        1.0
    } else {
        held as f64 / point.have.len() as f64
    };
    if complete {
        job.status.available_files = job.status.files.clone();
        job.status.message = "Files checked and complete".into();
    } else {
        job.status.available_files.clear();
        job.status.message = "Files checked; some pieces are missing".into();
    }
}

/// Trusts what a check or a completed download found while the files still
/// match it: loading the transfer then hashes nothing. A torrent added to a
/// folder without a matching checkpoint waits for its check instead.
pub(super) fn restore(config: &DownloadConfig, job: &mut Job, saved: &DownloadStatus) {
    if job.cross_seed.is_some() {
        return;
    }
    let Some(meta) = job.meta.clone() else {
        return;
    };
    let base = job_base(config, job);
    let point = trusted(config, &job.status.id, &meta, &base);
    if job.check.folder.is_some() {
        job.needs_rehash = false;
        match point.filter(Checkpoint::finished) {
            Some(point) => {
                apply(job, &meta, &base, &point);
                if !job.status.ready && job.check.seed_only {
                    job.status.message = SEED_ONLY_MISSING.into();
                }
            }
            None => {
                job.status.ready = false;
                job.status.selected_ready = false;
                job.status.available_files.clear();
                job.status.progress = 0.0;
                job.status.message = "Waiting to be checked".into();
            }
        }
    } else if job.needs_rehash && saved.ready && point.is_some_and(|point| point.complete()) {
        job.needs_rehash = false;
        job.check.checked = true;
        job.status.ready = true;
        job.status.selected_ready = true;
        job.status.progress = 1.0;
        job.status.available_files = saved.available_files.clone();
        job.status.message = "Download verified and available".into();
        job.counters.verified.store(
            meta.files
                .iter()
                .filter(|file| !file.padding)
                .map(|file| file.length)
                .sum(),
            Ordering::Relaxed,
        );
    }
    if job.paused || job.control.user_paused {
        job.status.message = "Download paused".into();
    }
}

/// Whether the transfer may download its missing pieces: in a client that
/// downloads, unless it was added to seed only.
pub(super) fn fetches(job: &Job, fetch: bool) -> bool {
    fetch && !job.check.seed_only
}

/// Whether the transfer's next run is a check: a torrent added to a folder
/// until its pieces are known, and, in a client that does not download, a
/// complete transfer whose checkpoint no longer matches its files.
pub(super) fn due(job: &Job, fetch: bool) -> bool {
    let fetch = fetches(job, fetch);
    job.meta.is_some()
        && job.cross_seed.is_none()
        && (job.check.held
            || (!job.check.checked && (job.check.folder.is_some() || (!fetch && job.needs_rehash))))
}

/// Waits so that a check reads at most `limit` bytes per second; zero does
/// not limit it.
fn pace(limit: u64, read: u64, started: Instant, stop: &AtomicBool) {
    if limit == 0 {
        return;
    }
    let due = Duration::from_secs_f64(read as f64 / limit as f64);
    while !stop.load(Ordering::Acquire) {
        let elapsed = started.elapsed();
        if elapsed >= due {
            break;
        }
        thread::sleep((due - elapsed).min(Duration::from_millis(100)));
    }
}

/// Saves how far a check went while it still owns the transfer: a recheck or
/// a removal forgets the checkpoint, and an old check must not write it back.
fn keep(
    (config, jobs, stop, id): (&DownloadConfig, &Jobs, &AtomicBool, &str),
    point: &Checkpoint,
    progress: Option<f64>,
) -> Result<()> {
    let mut map = jobs
        .lock()
        .map_err(|_| "BitTorrent state lock is poisoned")?;
    let job = map.get_mut(id).ok_or("Download no longer exists")?;
    if !std::ptr::eq(&*job.cancel, stop) || job.removing.is_some() {
        return Err("Check interrupted".into());
    }
    if let Some(progress) = progress {
        job.status.progress = progress;
        job.status.message = format!("Checking files: {:.0}%", progress * 100.0);
    } else {
        save(config, id, point)?;
    }
    Ok(())
}

/// Checks a transfer's files where they are, reading each piece once and
/// writing nothing, then publishes what it found.
pub(super) fn run(
    (config, jobs, stop, id): (&DownloadConfig, &Jobs, &AtomicBool, &str),
    policy: &PolicyRuntime,
) -> Result<()> {
    let context = (config, jobs, stop, id);
    let (meta, base) = {
        let map = jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        let job = map.get(id).ok_or("Download no longer exists")?;
        (
            job.meta.clone().ok_or("Missing torrent metadata")?,
            job_base(config, job),
        )
    };
    let count = meta.count();
    let mut point = match trusted(config, id, &meta, &base) {
        Some(point) => point,
        None => Checkpoint::new(&meta, stamps(&meta, &base)?),
    };
    let started = Instant::now();
    let mut read = 0u64;
    let mut restarts = 0;
    let mut saved = Instant::now();
    let mut shown = Instant::now();
    loop {
        let absent = absent(&meta, &point.stamps);
        let mut changed = false;
        while point.next < count && !changed {
            if stop.load(Ordering::Acquire) {
                // What was checked so far is kept for the next run.
                let _ = keep(context, &point, None);
                return Err("Check interrupted".into());
            }
            let index = point.next;
            point.have[index] = !absent[index]
                && (meta.pieces[index].is_some() || meta.v2_pieces[index].is_some())
                && {
                    read = read.saturating_add(meta.piece_size(index) as u64);
                    piece_on_disk(&meta, &base, index)
                };
            point.next += 1;
            pace(policy.tuning.check_limit_bps(), read, started, stop);
            if shown.elapsed() >= SHOW_EVERY {
                keep(context, &point, Some(point.next as f64 / count as f64))?;
                shown = Instant::now();
            }
            if saved.elapsed() >= SAVE_EVERY {
                changed = stamps(&meta, &base)? != point.stamps;
                if !changed {
                    keep(context, &point, None)?;
                }
                saved = Instant::now();
            }
        }
        let now = stamps(&meta, &base)?;
        if now == point.stamps {
            break;
        }
        restarts += 1;
        if restarts > RESTARTS {
            return Err("The files kept changing while they were checked".into());
        }
        point = Checkpoint::new(&meta, now);
    }
    keep(context, &point, None)?;
    finish(context, policy, &meta, &base, &point)
}

fn finish(
    (config, jobs, stop, id): (&DownloadConfig, &Jobs, &AtomicBool, &str),
    policy: &PolicyRuntime,
    meta: &Meta,
    base: &Path,
    point: &Checkpoint,
) -> Result<()> {
    let mut map = jobs
        .lock()
        .map_err(|_| "BitTorrent state lock is poisoned")?;
    let job = map.get_mut(id).ok_or("Download no longer exists")?;
    if stop.load(Ordering::Acquire) || !std::ptr::eq(&*job.cancel, stop) {
        return Err("Check interrupted".into());
    }
    apply(job, meta, base, point);
    if !job.status.ready {
        job.status.message = if fetches(job, policy.mode.fetch) {
            "Files checked; downloading the missing pieces"
        } else if job.check.seed_only {
            SEED_ONLY_MISSING
        } else {
            WAITING
        }
        .into();
    }
    if job.check.held && job.check.until_complete && job.status.ready {
        // Complete: it seeds as if it had been added to seed.
        release(config, job)?;
    } else if job.check.held {
        // Paused first: an interruption leaves a paused transfer.
        let mut control = snapshot_control(job);
        control.user_paused = true;
        commit_control(config, job, control)?;
        release(config, job)?;
        job.cancel.store(true, Ordering::Release);
        job.status.message = if job.status.ready {
            "Files checked and complete; paused"
        } else {
            "Files checked, some pieces are missing; paused"
        }
        .into();
    }
    persist_index(job)
}

/// Names Mynou gives its own transfer folders: an info hash.
fn reserved(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The folder a torrent is added to, relative to the download folder. Plain
/// names only, so its files stay inside the download folder; the first may
/// not look like an info hash, which names Mynou's own transfer folders.
pub(super) fn parse_folder(config: &DownloadConfig, text: &str) -> Result<PathBuf> {
    if text.len() > MAX_FOLDER {
        return Err("The folder name is too long".into());
    }
    if text.starts_with('/') {
        return Err("The folder must be relative to the download folder".into());
    }
    let mut folder = PathBuf::new();
    for part in text.split('/').filter(|part| !part.is_empty()) {
        if part == "." || part == ".." || part.len() > 255 || part.chars().any(char::is_control) {
            return Err("The folder may only hold plain folder names".into());
        }
        folder.push(part);
    }
    if folder
        .components()
        .next()
        .and_then(|part| part.as_os_str().to_str())
        .is_some_and(reserved)
    {
        return Err("Folders named like an info hash are kept for Mynou's own transfers".into());
    }
    // Refuses links and special files on the way.
    let base = confined(&config.data_dir, &folder)?;
    if base.starts_with(&config.state_dir) || config.state_dir.starts_with(&base) {
        return Err("This folder holds Mynou's transfer state".into());
    }
    Ok(folder)
}

/// The folder a transfer was added to, if it was.
pub(super) fn load_folder(config: &DownloadConfig, id: &str) -> Result<Option<PathBuf>> {
    let text = folder_text(config, id)?;
    text.map(|text| parse_folder(config, &text)).transpose()
}

/// The folder a transfer was added to, as written: it may be gone, or a link.
pub(super) fn folder_text(config: &DownloadConfig, id: &str) -> Result<Option<String>> {
    let path = config.state_dir.join(format!("{id}.folder"));
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Could not inspect the transfer folder".into()),
    };
    private_state_file(&metadata)?;
    let mut text = String::new();
    crate::store::open_inspected(&path, &metadata)
        .and_then(|file| {
            file.take(MAX_FOLDER as u64 + 1)
                .read_to_string(&mut text)
                .map_err(|error| error.to_string())
        })
        .map_err(|_| "Could not read the transfer folder")?;
    Ok(Some(text))
}

/// Whether the transfer waits for its check before it runs: `Some(true)`
/// when it then seeds only if complete, `Some(false)` when it then pauses.
pub(super) fn held(config: &DownloadConfig, id: &str) -> Result<Option<bool>> {
    let path = config.state_dir.join(format!("{id}.hold"));
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Could not inspect the transfer state".into()),
    };
    private_state_file(&metadata)?;
    let mut marker = Vec::new();
    crate::store::open_inspected(&path, &metadata)
        .and_then(|file| {
            file.take(UNTIL_COMPLETE.len() as u64 + 1)
                .read_to_end(&mut marker)
                .map_err(|error| error.to_string())
        })
        .map_err(|_| "Could not read the transfer state")?;
    // Any other marker pauses it once checked.
    Ok(Some(marker == UNTIL_COMPLETE))
}

/// Whether a torrent was added to seed only what is already here.
pub(super) fn seed_only(config: &DownloadConfig, id: &str) -> Result<bool> {
    match fs::symlink_metadata(config.state_dir.join(format!("{id}.{SEED_ONLY}"))) {
        Ok(metadata) => private_state_file(&metadata).map(|()| true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("Could not inspect the transfer state".into()),
    }
}

/// Lets a transfer added paused run as any other. One added to seed only
/// still never downloads.
pub(super) fn release(config: &DownloadConfig, job: &mut Job) -> Result<()> {
    if !job.check.held {
        return Ok(());
    }
    match fs::remove_file(config.state_dir.join(format!("{}.hold", job.status.id))) {
        Ok(()) => crate::store::sync_directory(&config.state_dir)
            .map_err(|_| "Could not synchronize the transfer state")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Could not resume the transfer".into()),
    }
    job.check.held = false;
    job.check.until_complete = false;
    Ok(())
}

impl Client {
    /// Adds a torrent as a torrent client does, over data that may already be
    /// on disk. Its files are looked for in `folder`, relative to the download
    /// folder (`folder/<torrent name>/…`), and checked where they are. A
    /// complete torrent then seeds; one with missing or damaged pieces
    /// downloads only those, once downloads are on. Added `paused`, it is
    /// checked, then stays paused without announcing or meeting a peer until
    /// it is resumed.
    ///
    /// Such a torrent belongs to no request: Mynou never imports or moves its
    /// files, deletes them only when asked to with the transfer, and never
    /// writes into a file that has other hard links. The torrent waits in the
    /// queue: this returns before its check.
    pub fn add(&self, metadata: &[u8], folder: &str, paused: bool) -> Result<DownloadStatus> {
        self.add_held(metadata, folder, paused.then_some(HOLD), false)
    }

    /// Adds a torrent as [`Client::add`] does, to seed only if its check
    /// finds every piece. Until then it announces nothing and meets no peer;
    /// with a missing piece it stays paused, so it never downloads or writes.
    /// `seed_only` keeps it so for good: its missing pieces never download,
    /// even once it is resumed or checked again.
    pub fn add_if_complete(
        &self,
        metadata: &[u8],
        folder: &str,
        seed_only: bool,
    ) -> Result<DownloadStatus> {
        self.add_held(metadata, folder, Some(UNTIL_COMPLETE), seed_only)
    }

    fn add_held(
        &self,
        metadata: &[u8],
        folder: &str,
        hold: Option<&[u8]>,
        seed_only: bool,
    ) -> Result<DownloadStatus> {
        let meta = Meta::parse(metadata)?;
        let v1 = meta
            .v1
            .ok_or("Only torrents with v1 piece hashes can be added to a folder")?;
        let folder = parse_folder(&self.config, folder)?;
        let name = meta
            .files
            .iter()
            .find(|file| !file.padding)
            .and_then(|file| file.path.components().next())
            .and_then(|part| part.as_os_str().to_str())
            .ok_or("The torrent lists no file")?;
        if folder.as_os_str().is_empty() && reserved(name) {
            return Err("Add a torrent named like an info hash to a folder".into());
        }
        let text = folder.to_str().ok_or("The folder is not valid UTF-8")?;
        let id = match meta.v2 {
            Some(hash) => hex(&hash),
            None => hex(&v1),
        };
        let jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        let existing = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .alias(meta.v1, meta.v2)?;
        if existing.is_some() || jobs.contains_key(&id) {
            return Err("This torrent is already in the client".into());
        }
        let order = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .next_order()?;
        let control = TorrentControl::new(id.clone(), order)?;
        let state = |suffix: &str| self.config.state_dir.join(format!("{id}.{suffix}"));
        // A checkpoint left by an earlier transfer of this torrent is not trusted.
        forget_checkpoint(&self.config, &id)?;
        // Nor are the files it made: they are the user's since it was removed.
        forget_made(&self.config, &id)?;
        atomic_write(&state("control"), &control.encode()?)?;
        atomic_write(&state("torrent"), &meta.encoded)?;
        atomic_write(&state("folder"), text.as_bytes())?;
        if let Some(hold) = hold {
            atomic_write(&state("hold"), hold)?;
        }
        // Written before the transfer is listed, so it never runs without it;
        // one left by an earlier transfer of this torrent is not kept.
        if seed_only {
            atomic_write(&state(SEED_ONLY), b"seed only\n")?;
        } else {
            match fs::remove_file(state(SEED_ONLY)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("Could not reset the transfer state".into()),
            }
        }
        // Built from its state files, as when it is loaded again; the manager
        // loads it from the queue when the working set has room.
        let mut job = load_job(&self.config, &id)?;
        job.fresh = true;
        job.index = Some(self.index.clone());
        job.status.message = match hold {
            None => "Waiting to be checked",
            Some(HOLD) => "Waiting to be checked, then paused",
            Some(_) => "Waiting to be checked, then seeded if complete",
        }
        .into();
        persist_index(&job)?;
        drop(jobs);
        if let Some(manager) = &self.manager {
            manager.thread().unpark();
        }
        Ok(job.status.clone())
    }

    /// Checks a transfer's files again from the first piece, as after it was
    /// added. Until the check ends, it does not seed.
    pub fn recheck(&self, id: &str) -> Result<DownloadStatus> {
        let gate = cross_seed::gate(self, id)?;
        let _admission = gate
            .as_ref()
            .map(|gate| {
                gate.lock()
                    .map_err(|_| "Cross-seed activity lock is poisoned")
            })
            .transpose()?;
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        let job = jobs.get_mut(id).ok_or("Unknown download")?;
        if job.removing.is_some() {
            return Err("This transfer is being removed".into());
        }
        if job.cross_seed.is_some() {
            cross_seed::retire_proof(job);
        } else {
            if job.meta.is_none() {
                return Err("This transfer has no metadata to check yet".into());
            }
            forget_checkpoint(&self.config, id)?;
            settle_seed_clock(job);
            job.cancel.store(true, Ordering::Release);
            job.cancel = Arc::new(AtomicBool::new(false));
            job.check.checked = false;
            // A transfer of a request is verified again by its download.
            job.needs_rehash = job.check.folder.is_none();
            job.status.ready = false;
            job.status.selected_ready = false;
            job.status.available_files.clear();
            job.status.progress = 0.0;
            job.counters.verified.store(0, Ordering::Relaxed);
            job.status.message = "Waiting to be checked".into();
        }
        persist_index(job)?;
        if let Some(manager) = &self.manager {
            manager.thread().unpark();
        }
        Ok(job.status.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(pieces: usize) -> Meta {
        let info = Value::Dict(BTreeMap::from([
            (b"name".to_vec(), Value::Bytes(b"fixture.bin".to_vec())),
            (b"length".to_vec(), Value::Int((pieces * BLOCK) as i64)),
            (b"piece length".to_vec(), Value::Int(BLOCK as i64)),
            (b"pieces".to_vec(), Value::Bytes(vec![7; pieces * 20])),
        ]));
        Meta::parse(&crate::bencode::encode(&Value::Dict(BTreeMap::from([(
            b"info".to_vec(),
            info,
        )]))))
        .unwrap()
    }

    fn config(root: &Path) -> DownloadConfig {
        DownloadConfig {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            listen_port: 0,
            seed: true,
            dht: false,
            pex: false,
            max_active: 1,
            max_seeding: 0,
            max_peers: 1,
            min_free_bytes: 0,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "mynou-check-{name}-{}-{}",
            std::process::id(),
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn checkpoints_round_trip_and_refuse_another_geometry() {
        let meta = meta(10);
        let stamp = Stamp {
            length: 10 * BLOCK as u64,
            seconds: 1_700_000_000,
            nanos: 123,
            device: u64::MAX,
            inode: 42,
        };
        let mut point = Checkpoint::new(&meta, vec![Some(stamp)]);
        point.next = 7;
        point.have[0] = true;
        point.have[6] = true;
        let decoded = Checkpoint::decode(&point.encode(), &meta).unwrap();
        assert_eq!(decoded, point);
        assert!(!decoded.finished());
        point.next = 10;
        assert!(point.finished() && !point.complete());
        let missing = Checkpoint::new(&meta, vec![None]);
        assert_eq!(
            Checkpoint::decode(&missing.encode(), &meta).unwrap(),
            missing
        );
        assert!(Checkpoint::decode(&point.encode(), &self::meta(11)).is_none());
        assert!(Checkpoint::decode(b"de", &meta).is_none());
    }

    #[test]
    fn pieces_of_missing_or_resized_files_are_not_read() {
        let meta = meta(4);
        let whole = Stamp {
            length: 4 * BLOCK as u64,
            seconds: 0,
            nanos: 0,
            device: 1,
            inode: 1,
        };
        assert_eq!(absent(&meta, &[Some(whole)]), vec![false; 4]);
        assert_eq!(absent(&meta, &[None]), vec![true; 4]);
        let short = Stamp { length: 1, ..whole };
        assert_eq!(absent(&meta, &[Some(short)]), vec![true; 4]);
    }

    #[test]
    fn a_checkpoint_is_trusted_only_while_its_files_are_unchanged() {
        let root = scratch("trust");
        let config = config(&root);
        let meta = meta(2);
        let base = config.data_dir.join("folder");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&config.state_dir).unwrap();
        let id = "ab".repeat(20);
        assert!(trusted(&config, &id, &meta, &base).is_none());
        fs::write(base.join("fixture.bin"), vec![0; 2 * BLOCK]).unwrap();
        record_complete(&config, &id, &meta, &base);
        assert!(trusted(&config, &id, &meta, &base).unwrap().complete());
        // A rewrite gets a new modification time.
        thread::sleep(Duration::from_millis(20));
        fs::write(base.join("fixture.bin"), vec![1; 2 * BLOCK]).unwrap();
        assert!(trusted(&config, &id, &meta, &base).is_none());
        forget_checkpoint(&config, &id).unwrap();
        forget_checkpoint(&config, &id).unwrap();
        assert!(load(&config, &id, &meta).is_none());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn folders_stay_inside_the_download_folder() {
        let root = scratch("folders");
        let config = config(&root);
        fs::create_dir_all(&config.data_dir).unwrap();
        assert_eq!(parse_folder(&config, "").unwrap(), PathBuf::new());
        assert_eq!(
            parse_folder(&config, "films/2024/").unwrap(),
            Path::new("films").join("2024")
        );
        assert_eq!(
            parse_folder(&config, "a//b").unwrap(),
            Path::new("a").join("b")
        );
        for refused in [
            "/absolute",
            "../outside",
            "a/../../outside",
            "a/./b",
            "..",
            "bad\nname",
        ] {
            assert!(parse_folder(&config, refused).is_err(), "{refused:?}");
        }
        assert!(parse_folder(&config, &"ab".repeat(20)).is_err());
        assert!(parse_folder(&config, &format!("{}/inside", "cd".repeat(32))).is_err());
        assert!(parse_folder(&config, &format!("inside/{}", "cd".repeat(20))).is_ok());
        assert!(parse_folder(&config, &"x".repeat(MAX_FOLDER + 1)).is_err());
        std::os::unix::fs::symlink(&root, config.data_dir.join("link")).unwrap();
        assert!(parse_folder(&config, "link").is_err());
        assert!(parse_folder(&config, "link/below").is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
