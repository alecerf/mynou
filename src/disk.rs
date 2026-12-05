//! Free space on the disks Mynou writes media to, and their kind.
//!
//! The standard library cannot tell how much room a disk has left, or which
//! file system it uses, so this module asks the system with `fstatfs`. It is
//! the only call outside the standard library, and the only `unsafe` code
//! besides the SHA instructions.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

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

/// Why writing `size` more bytes to the disk holding `folder` must wait: it
/// would leave less than `minimum` free there. `place` names the folder in
/// the message. A disk whose free space cannot be read holds nothing back:
/// a write that still finds it full waits all the same.
pub fn short(folder: &Path, size: u64, minimum: u64, place: &str) -> Option<String> {
    let free = free_bytes(folder).ok()?;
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
    fn the_file_system_of_an_open_file_is_named_by_the_system() {
        // macOS starts from an APFS volume; its devices are on devfs.
        assert!(apfs(&File::open("/").unwrap()).unwrap());
        assert!(!apfs(&File::open("/dev").unwrap()).unwrap());
    }

    #[test]
    fn a_write_waits_only_when_it_would_leave_less_than_the_minimum() {
        let folder = std::env::temp_dir();
        assert!(short(&folder, 0, 0, "here").is_none());
        let message = short(&folder, 1, u64::MAX, "in the library").unwrap();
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
