//! Free space on the disks Mynou writes media to, and their kind.
//!
//! The standard library cannot tell how much room a disk has left, or which
//! file system it uses, so this module asks the system with `fstatfs`. It is
//! the only call outside the standard library, and the only `unsafe` code
//! besides the SHA instructions.

use crate::storage::{self, Root};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// What every error that waits for disk space starts with. A job with such
/// an error spends no attempt, and a transfer with it is not failed.
pub const WAITING: &str = "Waiting for disk space";

/// Seconds before a job that waits for disk space looks for room again.
pub const RETRY_SECS: u64 = 300;

/// The start of macOS's `struct statfs` with 64-bit inodes (`sys/mount.h`),
/// with room to spare for the rest: only the block size, the blocks an
/// unprivileged process may use and the file system's type name are read.
/// The system's structure takes 2168 bytes.
#[repr(C)]
struct StatFs {
    bsize: u32,
    _iosize: i32,
    _blocks: u64,
    _bfree: u64,
    bavail: u64,
    _files: u64,
    _ffree: u64,
    _fsid: [i32; 2],
    _owner: u32,
    _type: u32,
    _flags: u32,
    _fssubtype: u32,
    fstypename: [u8; 16],
    _rest: [u8; 4008],
}

unsafe extern "C" {
    fn fstatfs(descriptor: i32, stats: *mut StatFs) -> i32;
}

/// Bytes free for Mynou on the disk holding `path`, or on the disk of its
/// nearest existing folder: a library folder may not exist yet.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let existing = path
        .ancestors()
        .find(|folder| folder.exists())
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let stats = stats(&File::open(existing)?)?;
    Ok(stats.bavail.saturating_mul(u64::from(stats.bsize)))
}

/// How old a reading of free space shown by the API or checked by the
/// transfer manager may be.
pub(crate) const FREE_FRESH: Duration = Duration::from_secs(5);
/// How long a caller waits for a reading of free space before it goes on
/// with the last one, or none.
const PROBE_WAIT: Duration = Duration::from_secs(1);
/// Folders whose last reading is kept; beyond, idle ones are forgotten.
const PROBES_KEPT: usize = 32;

/// The free space last read on the disk of a folder.
#[derive(Default)]
struct Probe {
    bytes: Option<u64>,
    read_at: Option<Instant>,
    /// When the reading in flight started.
    running: Option<Instant>,
}

/// Readings by folder. Never held across a reading.
static PROBES: Mutex<BTreeMap<PathBuf, Probe>> = Mutex::new(BTreeMap::new());
/// Signalled when a reading ends.
static READ: Condvar = Condvar::new();

/// Bytes free for Mynou on the disk holding `path`, read `fresh` ago at
/// most, or `None` while unknown. The disk is read on a thread of its own,
/// noted as a call on `root`: a disk that does not answer holds that thread
/// only. A caller waits for it `PROBE_WAIT` at most, then goes on with the
/// last reading; while a reading has not returned, none other starts, and
/// later callers do not wait for it.
pub(crate) fn free_bytes_within(path: &Path, root: Root, fresh: Duration) -> Option<u64> {
    let called = Instant::now();
    let mut probes = PROBES.lock().ok()?;
    if !probes.contains_key(path) {
        if probes.len() >= PROBES_KEPT {
            probes.retain(|_, probe| probe.running.is_some());
        }
        probes.insert(path.to_path_buf(), Probe::default());
    }
    loop {
        let probe = probes.get_mut(path)?;
        let read_at = probe.read_at;
        if read_at.is_some_and(|at| at >= called || at.elapsed() < fresh) {
            return probe.bytes;
        }
        let started = match probe.running {
            Some(started) => started,
            None => {
                let started = Instant::now();
                probe.running = Some(started);
                let folder = path.to_path_buf();
                let spawned = thread::Builder::new().spawn(move || {
                    let bytes = storage::during(root, || free_bytes(&folder)).ok();
                    if let Ok(mut probes) = PROBES.lock()
                        && let Some(probe) = probes.get_mut(&folder)
                    {
                        probe.bytes = bytes;
                        probe.read_at = Some(Instant::now());
                        probe.running = None;
                    }
                    READ.notify_all();
                });
                if spawned.is_err() {
                    probe.running = None;
                    return probe.bytes;
                }
                started
            }
        };
        // A reading that outlasted `PROBE_WAIT` holds no one any more.
        let until = started + PROBE_WAIT;
        let now = Instant::now();
        if now >= until {
            return probe.bytes;
        }
        probes = READ.wait_timeout(probes, until - now).ok()?.0;
    }
}

/// Whether a reading of the free space of `path` has not returned yet.
#[cfg(test)]
pub(crate) fn reading(path: &Path) -> bool {
    PROBES
        .lock()
        .unwrap()
        .get(path)
        .is_some_and(|probe| probe.running.is_some())
}

/// Whether `file` is on an APFS volume. Asking the volume of the open file
/// itself also finds the data volume behind firmlinks such as /Users.
pub fn apfs(file: &File) -> io::Result<bool> {
    Ok(stats(file)?.fstypename.starts_with(b"apfs\0"))
}

fn stats(file: &File) -> io::Result<StatFs> {
    let mut stats = StatFs {
        bsize: 0,
        _iosize: 0,
        _blocks: 0,
        _bfree: 0,
        bavail: 0,
        _files: 0,
        _ffree: 0,
        _fsid: [0; 2],
        _owner: 0,
        _type: 0,
        _flags: 0,
        _fssubtype: 0,
        fstypename: [0; 16],
        _rest: [0; 4008],
    };
    // SAFETY: `stats` is writable and larger than the system's structure, and
    // `file` keeps the descriptor open for the whole call.
    if unsafe { fstatfs(file.as_raw_fd(), &mut stats) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stats)
}

/// Whether a write failed because its disk is full.
pub fn full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// The error of a write that found its disk full; `place` names the folder.
pub fn full_message(place: &str, error: &io::Error) -> String {
    format!("{WAITING}: the disk {place} is full ({error})")
}

/// Whether an error says to wait for disk space rather than fail.
pub fn waits(error: &str) -> bool {
    error.starts_with(WAITING)
}

/// Why writing `size` more bytes to the disk holding `folder`, under `root`,
/// must wait: it would leave less than `minimum` free there. `place` names
/// the folder in the message. A disk whose free space cannot be read, or
/// does not answer in time, holds nothing back: a write that still finds it
/// full waits all the same.
pub(crate) fn short(
    folder: &Path,
    root: Root,
    size: u64,
    minimum: u64,
    place: &str,
) -> Option<String> {
    let free = free_bytes_within(folder, root, Duration::ZERO)?;
    (free < size.saturating_add(minimum)).then(|| {
        let needed = if size == 0 {
            String::new()
        } else {
            format!(", {} to write", gigabytes(size))
        };
        format!(
            "{WAITING}: {} free {place}{needed}, {} kept free",
            gigabytes(free),
            gigabytes(minimum)
        )
    })
}

/// A size in decimal gigabytes, the unit of the setting.
fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_free_space_of_a_folder_and_of_a_folder_still_to_create() {
        let folder = std::env::temp_dir();
        let free = free_bytes(&folder).unwrap();
        assert!(free > 0);
        let later = folder.join("mynou-not-created").join("films");
        assert!(free_bytes(&later).unwrap() > 0);
    }

    #[test]
    fn a_disk_that_does_not_answer_holds_no_caller() {
        use crate::storage::tests::{Directory, release, until};
        // Opening a FIFO for reading blocks until a writer comes, as a call
        // on a volume that does not answer.
        let directory = Directory::new("disk-probe");
        let fifo = directory.0.join("volume");
        crate::store::open_tests::fifo(&fifo);
        let started = Instant::now();
        assert_eq!(free_bytes_within(&fifo, Root::State, FREE_FRESH), None);
        let waited = started.elapsed();
        assert!(
            waited >= PROBE_WAIT && waited < PROBE_WAIT * 3,
            "{waited:?}"
        );
        // The reading is noted as a call on its root while it waits.
        assert!(reading(&fifo));
        let blocked = storage::blocked_after(PROBE_WAIT / 2);
        assert!(blocked.iter().any(|b| b.root == Root::State), "{blocked:?}");
        // A later caller does not wait for it, and starts no other reading.
        let started = Instant::now();
        assert_eq!(free_bytes_within(&fifo, Root::State, Duration::ZERO), None);
        assert!(started.elapsed() < PROBE_WAIT / 2);
        let writer = release(&fifo);
        until(|| !reading(&fifo));
        drop(writer);
        // A disk that answers is read at once.
        let folder = std::env::temp_dir();
        let free = free_bytes_within(&folder, Root::State, Duration::ZERO);
        assert!(free.is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn the_file_system_of_an_open_file_is_named_by_the_system() {
        // macOS starts from an APFS volume; its devices are on devfs.
        assert!(apfs(&File::open("/").unwrap()).unwrap());
        assert!(!apfs(&File::open("/dev").unwrap()).unwrap());
    }

    #[test]
    fn a_write_waits_only_when_it_would_leave_less_than_the_minimum() {
        let folder = std::env::temp_dir();
        assert!(short(&folder, Root::Library, 0, 0, "here").is_none());
        let message = short(&folder, Root::Library, 1, u64::MAX, "in the library").unwrap();
        assert!(waits(&message), "{message}");
        let expected = "free in the library, 0.0 GB to write";
        assert!(message.contains(expected), "{message}");
        assert!(!waits("Could not write media file"));
    }

    #[test]
    fn only_a_full_disk_or_quota_counts_as_full() {
        assert!(full(&io::Error::from(io::ErrorKind::StorageFull)));
        assert!(full(&io::Error::from(io::ErrorKind::QuotaExceeded)));
        assert!(full(&io::Error::from_raw_os_error(28)));
        assert!(!full(&io::Error::from(io::ErrorKind::PermissionDenied)));
        let error = io::Error::from_raw_os_error(28);
        assert!(waits(&full_message("of the library", &error)));
    }
}
