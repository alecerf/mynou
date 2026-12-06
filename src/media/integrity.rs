//! Damage a container parse alone can miss.
//!
//! A video file whose blocks were never written, or were lost in a copy,
//! often keeps the right size and reads back as runs of zero bytes. Compressed
//! video never holds 64 KiB of zeros in a row, so one such block is enough to
//! call the file damaged.
//!
//! A check reads the first block and [`SAMPLES`] more spread evenly up to the
//! last full block: at most `(SAMPLES + 1) * BLOCK` bytes (about 4 MiB) in as
//! many seeks, whatever the file's size, then parses the container as
//! [`super::analyze`] does. On a hard disk that is well under a second a file.
//! The file is opened read-only and never changed.
//!
//! The container parse also covers a file shorter than its container declares:
//! an element or box that runs past the end of the file refuses the parse.
use super::analyze;
use crate::Result;
use crate::json::Value;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Size of one sampled block.
pub const BLOCK: u64 = 64 * 1024;
/// Blocks sampled besides the first one.
pub const SAMPLES: u64 = 64;

/// What a check found wrong with a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damage {
    /// Blocks read.
    pub sampled: u32,
    /// Blocks read that hold only zero bytes.
    pub zero_blocks: u32,
    /// Offset of the first of them.
    pub first_zero_offset: Option<u64>,
    /// Why the container cannot be read, when it cannot.
    pub container_error: Option<String>,
    /// The error the disk returned while sampling, when it did.
    pub read_error: Option<String>,
}

impl Damage {
    /// `zero_blocks`, `read_error` or `unreadable_container`, by the strongest sign.
    pub fn kind(&self) -> &'static str {
        if self.zero_blocks > 0 {
            "zero_blocks"
        } else if self.read_error.is_some() {
            "read_error"
        } else {
            "unreadable_container"
        }
    }

    /// One plain sentence for the owner.
    pub fn reason(&self) -> String {
        let mut parts = Vec::new();
        if let Some(offset) = self.first_zero_offset {
            parts.push(format!(
                "{} of {} sampled 64 KiB blocks hold only zero bytes, the first at {:.1} MiB",
                self.zero_blocks,
                self.sampled,
                offset as f64 / 1_048_576.0
            ));
        }
        if let Some(error) = &self.read_error {
            parts.push(format!("the disk refused a read: {error}"));
        }
        if let Some(error) = &self.container_error {
            parts.push(format!("the container cannot be read: {error}"));
        }
        let mut reason = parts.join("; ");
        if let Some(first) = reason.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        reason
    }

    pub fn to_json(&self) -> Value {
        let mut value = Value::object();
        value.insert("kind", self.kind());
        value.insert("reason", self.reason());
        value.insert("sampled_blocks", self.sampled);
        value.insert("zero_blocks", self.zero_blocks);
        value.insert(
            "first_zero_offset",
            self.first_zero_offset
                .map(|offset| Value::Number(offset as f64))
                .unwrap_or(Value::Null),
        );
        value.insert(
            "container_error",
            self.container_error
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        value.insert(
            "read_error",
            self.read_error
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        value
    }
}

/// Where the blocks of a file of `len` bytes are read: the first block, then
/// [`SAMPLES`] offsets aligned to [`BLOCK`] and spread up to the last full
/// block, which ends the file.
pub fn offsets(len: u64) -> Vec<u64> {
    if len <= BLOCK {
        return vec![0];
    }
    let last = len - BLOCK;
    let mut offsets = vec![0];
    for sample in 1..=SAMPLES {
        let at = (u128::from(last) * u128::from(sample) / u128::from(SAMPLES)) as u64;
        let at = if at == last { last } else { at - at % BLOCK };
        if offsets.last().is_none_or(|previous| *previous < at) {
            offsets.push(at);
        }
    }
    offsets
}

/// Checks the file at `path`. `Ok(None)` is a sound file and an error one
/// that could not be checked, such as a missing file or a refused open.
pub fn check(path: &Path) -> Result<Option<Damage>> {
    let file = File::open(path).map_err(|e| format!("Cannot open media: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("File metadata: {e}"))?;
    if !meta.is_file() {
        return Err("The media must be a regular file".into());
    }
    let len = meta.len();
    let mut damage = Damage {
        sampled: 0,
        zero_blocks: 0,
        first_zero_offset: None,
        container_error: None,
        read_error: None,
    };
    let mut block = vec![0; BLOCK as usize];
    for offset in offsets(len) {
        let size = (len - offset).min(BLOCK) as usize;
        if size == 0 {
            break;
        }
        if let Err(error) = file.read_exact_at(&mut block[..size], offset) {
            // A file that went away, or a disk that left, is not damage.
            std::fs::metadata(path).map_err(|e| format!("File metadata: {e}"))?;
            damage.read_error = Some(error.to_string());
            break;
        }
        damage.sampled += 1;
        if block[..size].iter().all(|byte| *byte == 0) {
            damage.zero_blocks += 1;
            damage.first_zero_offset.get_or_insert(offset);
        }
    }
    drop(file);
    if damage.read_error.is_none()
        && let Err(error) = analyze(path)
    {
        if error.starts_with("Cannot open media") || error.starts_with("File metadata") {
            return Err(error);
        }
        damage.container_error = Some(error);
    }
    let sound =
        damage.zero_blocks == 0 && damage.read_error.is_none() && damage.container_error.is_none();
    Ok((!sound).then_some(damage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(name: &str, data: &[u8]) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mynou-integrity-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            let path = dir.join(name);
            fs::write(&path, data).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(parent) = self.0.parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
    }

    /// Bytes no compressed stream would be confused with zeros: never a zero.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % 255) as u8 + 1
            })
            .collect()
    }

    fn element(id: u32, data: &[u8]) -> Vec<u8> {
        let id_bytes = id.to_be_bytes();
        let start = id_bytes.iter().position(|byte| *byte != 0).unwrap();
        let mut result = id_bytes[start..].to_vec();
        result.push(0x01);
        result.extend_from_slice(&(data.len() as u64).to_be_bytes()[1..]);
        result.extend_from_slice(data);
        result
    }

    /// A Matroska file of about 6 MiB: header, tracks, then one cluster.
    fn matroska() -> Vec<u8> {
        let ebml = element(0x1a45dfa3, &element(0x4282, b"matroska"));
        let info = element(0x1549a966, &element(0x2ad7b1, &[0x0f, 0x42, 0x40]));
        let video = element(
            0xae,
            &[
                element(0xd7, &[1]),
                element(0x83, &[1]),
                element(0x86, b"V_MPEG4/ISO/AVC"),
                element(
                    0xe0,
                    &[
                        element(0xb0, &1_280_u16.to_be_bytes()),
                        element(0xba, &720_u16.to_be_bytes()),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        let tracks = element(0x1654ae6b, &video);
        let cluster = element(0x1f43b675, &noise(6 << 20));
        [ebml, element(0x18538067, &[info, tracks, cluster].concat())].concat()
    }

    fn mp4_box(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        [
            &((data.len() + 8) as u32).to_be_bytes(),
            kind.as_slice(),
            data,
        ]
        .concat()
    }

    /// The bundled sample with about 6 MiB more media data after it.
    fn mp4() -> Vec<u8> {
        [
            include_bytes!("../../tests/fixtures/demo.mp4").as_slice(),
            &mp4_box(b"mdat", &noise(6 << 20)),
        ]
        .concat()
    }

    fn zero(data: &mut [u8], from: usize, len: usize) {
        data[from..from + len].fill(0);
    }

    #[test]
    fn samples_are_bounded_aligned_and_reach_the_end() {
        assert_eq!(offsets(10), vec![0]);
        assert_eq!(offsets(BLOCK), vec![0]);
        let small = offsets(3 * BLOCK);
        assert_eq!(small.first(), Some(&0));
        assert_eq!(small.last(), Some(&(2 * BLOCK)));
        let large = 50 * 1024 * 1024 * 1024 + 12_345;
        let spread = offsets(large);
        assert_eq!(spread.len() as u64, SAMPLES + 1);
        assert_eq!(spread.last(), Some(&(large - BLOCK)));
        assert!(spread.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            spread[..spread.len() - 1]
                .iter()
                .all(|offset| offset.is_multiple_of(BLOCK))
        );
    }

    #[test]
    fn sound_matroska_and_mp4_pass() {
        for (name, data) in [("sound.mkv", matroska()), ("sound.mp4", mp4())] {
            let fixture = Fixture::new(name, &data);
            assert_eq!(check(&fixture.0).unwrap(), None, "{name}");
        }
    }

    #[test]
    fn a_zeroed_header_is_damage() {
        // The first megabyte is gone: no container and zero blocks.
        let mut data = matroska();
        zero(&mut data, 0, 1 << 20);
        let fixture = Fixture::new("start.mkv", &data);
        let damage = check(&fixture.0).unwrap().expect("damaged");
        assert_eq!(damage.kind(), "zero_blocks");
        assert_eq!(damage.first_zero_offset, Some(0));
        assert!(
            damage
                .container_error
                .as_deref()
                .is_some_and(|error| error.starts_with("Unsupported media format"))
        );
        // Only the segment's size is gone: the blocks look fine, the parse does not.
        let mut data = matroska();
        let segment = data
            .windows(4)
            .position(|bytes| bytes == [0x18, 0x53, 0x80, 0x67])
            .unwrap();
        zero(&mut data, segment + 4, 8);
        let fixture = Fixture::new("element.mkv", &data);
        let damage = check(&fixture.0).unwrap().expect("damaged");
        assert_eq!(damage.kind(), "unreadable_container");
        assert_eq!(damage.zero_blocks, 0);
        assert!(damage.reason().starts_with("The container cannot be read"));
        // The same for MP4: its first box is gone.
        let mut data = mp4();
        zero(&mut data, 0, 16);
        let fixture = Fixture::new("start.mp4", &data);
        let damage = check(&fixture.0).unwrap().expect("damaged");
        assert_eq!(damage.kind(), "unreadable_container");
    }

    #[test]
    fn zeroed_blocks_in_the_middle_are_damage() {
        for (name, mut data) in [("middle.mkv", matroska()), ("middle.mp4", mp4())] {
            // A whole megabyte in the middle, aligned the way a lost piece would be.
            let middle = data.len() / 2 / (1 << 20) * (1 << 20);
            zero(&mut data, middle, 1 << 20);
            let fixture = Fixture::new(name, &data);
            let damage = check(&fixture.0).unwrap().expect(name);
            assert_eq!(damage.kind(), "zero_blocks", "{name}");
            assert!(damage.zero_blocks >= 1, "{name}");
            assert_eq!(damage.container_error, None, "{name}");
            let first = damage.first_zero_offset.unwrap();
            assert!(first >= middle as u64 && first < (middle + (1 << 20)) as u64);
            assert!(damage.reason().contains("hold only zero bytes"), "{name}");
            assert_eq!(
                damage.to_json().get("kind").and_then(Value::as_str),
                Some("zero_blocks")
            );
        }
        // Zeros at the very end, as a download that never finished leaves them.
        let mut data = matroska();
        let len = data.len();
        zero(&mut data, len - BLOCK as usize, BLOCK as usize);
        let fixture = Fixture::new("tail.mkv", &data);
        assert_eq!(check(&fixture.0).unwrap().unwrap().kind(), "zero_blocks");
    }

    #[test]
    fn a_missing_file_is_not_damage() {
        let fixture = Fixture::new("gone.mkv", b"");
        fs::remove_file(&fixture.0).unwrap();
        assert!(check(&fixture.0).is_err());
    }

    #[test]
    fn checking_leaves_the_file_unchanged() {
        let mut data = matroska();
        zero(&mut data, 2 << 20, 1 << 20);
        let fixture = Fixture::new("kept.mkv", &data);
        let before = fs::metadata(&fixture.0).unwrap().modified().unwrap();
        assert!(check(&fixture.0).unwrap().is_some());
        assert_eq!(fs::read(&fixture.0).unwrap(), data);
        assert_eq!(
            fs::metadata(&fixture.0).unwrap().modified().unwrap(),
            before
        );
    }
}
