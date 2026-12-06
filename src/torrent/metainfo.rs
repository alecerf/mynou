use crate::{
    Result,
    bencode::Value,
    crypto::{Sha1, Sha256, sha1, sha256},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

pub const BLOCK: usize = 16 * 1024;
/// The largest piece taken: the largest power of two that libtorrent 1.2
/// accepts and the largest piece qBittorrent creates. A download holds a piece
/// in memory until it is verified, and one this size fills the worker memory
/// budget of a download alone; every other path reads a piece in parts.
pub const MAX_PIECE: usize = 128 * 1024 * 1024;
pub const MAX_META: usize = 8 * 1024 * 1024;
const MAX_PATH: usize = 4096;
const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct PathBudget {
    bytes: usize,
    prefix: usize,
}

impl PathBudget {
    fn check(&self, path: &Path) -> Result<usize> {
        let length = self.prefix + path.as_os_str().len();
        if length > MAX_PATH {
            return Err("Torrent complete path exceeds limits".into());
        }
        Ok(length)
    }

    fn add(&mut self, path: &Path) -> Result<()> {
        self.bytes += self.check(path)?;
        if self.bytes > MAX_PATH_BYTES {
            return Err("Torrent expanded paths exceed limits".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct MediaFile {
    pub path: PathBuf,
    pub offset: u64,
    pub length: u64,
    pub padding: bool,
    pub root: Option<[u8; 32]>,
}

#[derive(Clone, Debug)]
pub struct Meta {
    pub info: Vec<u8>,
    pub encoded: Vec<u8>,
    pub v1: Option<[u8; 20]>,
    pub v2: Option<[u8; 32]>,
    pub private: bool,
    pub piece_length: usize,
    pub pieces: Vec<Option<[u8; 20]>>,
    pub v2_pieces: Vec<Option<[u8; 32]>>,
    pub files: Vec<MediaFile>,
    pub total: u64,
    pub trackers: Vec<String>,
}

fn dict(v: &Value) -> Result<&BTreeMap<Vec<u8>, Value>> {
    if let Value::Dict(v) = v {
        Ok(v)
    } else {
        Err("Expected a torrent dictionary".into())
    }
}
pub fn bytes(v: &Value) -> Result<&[u8]> {
    if let Value::Bytes(v) = v {
        Ok(v)
    } else {
        Err("Expected torrent bytes".into())
    }
}
pub fn integer(v: &Value) -> Result<i64> {
    if let Value::Int(v) = v {
        Ok(*v)
    } else {
        Err("Expected a torrent integer".into())
    }
}
fn required<'a>(d: &'a BTreeMap<Vec<u8>, Value>, key: &[u8]) -> Result<&'a Value> {
    d.get(key)
        .ok_or_else(|| "Missing torrent metadata field".into())
}
fn positive(v: &Value) -> Result<u64> {
    u64::try_from(integer(v)?).map_err(|_| "Negative torrent length".into())
}
fn component(v: &[u8]) -> Result<String> {
    let s = std::str::from_utf8(v).map_err(|_| "Torrent file name is not valid UTF-8")?;
    if s.is_empty() || s == "." || s == ".." || s.contains(['/', '\\', '\0', ':']) || s.len() > 255
    {
        return Err("Torrent path is not allowed".into());
    }
    Ok(s.to_owned())
}
pub fn confined(base: &Path, path: &Path) -> Result<PathBuf> {
    if path
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("Torrent path is not allowed".into());
    }
    let mut current = base.to_path_buf();
    for part in path.components() {
        current.push(part);
        if let Ok(m) = std::fs::symlink_metadata(&current)
            && (m.file_type().is_symlink() || (!m.is_dir() && !m.is_file()))
        {
            return Err("Links and special files are not allowed in downloads".into());
        }
    }
    Ok(current)
}

// Extract the original info dictionary bytes: re-encoding would change noncanonical hashes.
pub fn raw_info(input: &[u8]) -> Result<Vec<u8>> {
    if input.len() > MAX_META {
        return Err("Torrent metadata is too large".into());
    }
    crate::bencode::parse_info_raw(input)
}

impl Meta {
    pub fn parse(encoded: &[u8]) -> Result<Self> {
        let info = raw_info(encoded)?;
        Self::from_info(info, encoded.to_vec())
    }
    pub fn from_info(info: Vec<u8>, encoded: Vec<u8>) -> Result<Self> {
        if info.len() > MAX_META {
            return Err("Torrent metadata is too large".into());
        }
        let root = crate::bencode::parse(&encoded)?;
        let top = dict(&root)?;
        let value = crate::bencode::parse(&info)?;
        let d = dict(&value)?;
        let name = component(bytes(required(d, b"name")?)?)?;
        let piece_length = usize::try_from(positive(required(d, b"piece length")?)?)
            .map_err(|_| "Piece length exceeds limits")?;
        if !(BLOCK..=MAX_PIECE).contains(&piece_length) || !piece_length.is_power_of_two() {
            return Err("Torrent piece length is not allowed".into());
        }
        let private = match d
            .get(b"private".as_slice())
            .map(integer)
            .transpose()?
            .unwrap_or(0)
        {
            0 => false,
            1 => true,
            _ => return Err("Invalid torrent private flag".into()),
        };
        let v2 = d
            .get(b"meta version".as_slice())
            .map(integer)
            .transpose()?
            .map(|v| {
                if v == 2 {
                    Ok(sha256(&info))
                } else {
                    Err("Unknown torrent version")
                }
            })
            .transpose()?;
        let mut files = Vec::new();
        let mut paths = PathBudget::default();
        let mut v1_hashes = Vec::new();
        let mut total = 0u64;
        let v1 = if let Some(p) = d.get(b"pieces".as_slice()) {
            let p = bytes(p)?;
            if p.len() % 20 != 0 {
                return Err("Invalid v1 hash list".into());
            }
            for h in p.as_chunks::<20>().0 {
                let mut a = [0; 20];
                a.copy_from_slice(h);
                v1_hashes.push(Some(a));
            }
            if let Some(list) = d.get(b"files".as_slice()) {
                let Value::List(list) = list else {
                    return Err("Invalid torrent file list".into());
                };
                if list.len() > 100_000 {
                    return Err("Too many torrent files".into());
                }
                for entry in list {
                    let e = dict(entry)?;
                    let length = positive(required(e, b"length")?)?;
                    let Value::List(parts) = required(e, b"path")? else {
                        return Err("Invalid torrent path".into());
                    };
                    if parts.is_empty() || parts.len() > 64 {
                        return Err("Invalid torrent path".into());
                    }
                    let mut path = PathBuf::from(&name);
                    for part in parts {
                        path.push(component(bytes(part)?)?);
                        paths.check(&path)?;
                    }
                    paths.add(&path)?;
                    let padding = e
                        .get(b"attr".as_slice())
                        .map(bytes)
                        .transpose()?
                        .is_some_and(|v| v.contains(&b'p'));
                    files.push(MediaFile {
                        path,
                        offset: total,
                        length,
                        padding,
                        root: None,
                    });
                    total = total
                        .checked_add(length)
                        .ok_or("Torrent size exceeds limits")?;
                }
            } else {
                total = positive(required(d, b"length")?)?;
                paths.add(Path::new(&name))?;
                files.push(MediaFile {
                    path: PathBuf::from(&name),
                    offset: 0,
                    length: total,
                    padding: false,
                    root: None,
                });
            }
            if total.div_ceil(piece_length as u64) != v1_hashes.len() as u64 {
                return Err("V1 piece count mismatch".into());
            }
            Some(sha1(&info))
        } else {
            None
        };
        let mut v2_files = Vec::new();
        if v2.is_some() {
            fn walk(
                node: &Value,
                path: &Path,
                out: &mut Vec<MediaFile>,
                offset: &mut u64,
                piece: usize,
                depth: usize,
                paths: &mut PathBudget,
            ) -> Result<()> {
                if depth > 64 {
                    return Err("V2 file tree exceeds limits".into());
                }
                paths.check(path)?;
                let d = dict(node)?;
                if let Some(leaf) = d.get(b"".as_slice()) {
                    if out.len() >= 100_000 {
                        return Err("V2 file tree exceeds limits".into());
                    }
                    if d.len() != 1 {
                        return Err("Ambiguous v2 file tree".into());
                    }
                    let leaf = dict(leaf)?;
                    let length = positive(required(leaf, b"length")?)?;
                    let root = if length == 0 {
                        None
                    } else {
                        let root = bytes(required(leaf, b"pieces root")?)?;
                        if root.len() != 32 {
                            return Err("Invalid v2 Merkle root".into());
                        }
                        let mut hash = [0; 32];
                        hash.copy_from_slice(root);
                        Some(hash)
                    };
                    let padding = leaf
                        .get(b"attr".as_slice())
                        .map(bytes)
                        .transpose()?
                        .is_some_and(|v| v.contains(&b'p'));
                    paths.add(path)?;
                    out.push(MediaFile {
                        path: path.to_path_buf(),
                        offset: *offset,
                        length,
                        padding,
                        root,
                    });
                    *offset = offset
                        .checked_add(length.div_ceil(piece as u64) * piece as u64)
                        .ok_or("Torrent size exceeds limits")?;
                } else {
                    for (part, child) in d {
                        walk(
                            child,
                            &path.join(component(part)?),
                            out,
                            offset,
                            piece,
                            depth + 1,
                            paths,
                        )?;
                    }
                }
                Ok(())
            }
            let mut offset = 0;
            // Reserve the root name before any expanded leaf path is copied.
            paths.prefix = name.len() + 1;
            walk(
                required(d, b"file tree")?,
                Path::new(""),
                &mut v2_files,
                &mut offset,
                piece_length,
                0,
                &mut paths,
            )?;
            let single = v2_files.len() == 1 && v2_files[0].path == Path::new(&name);
            if !single {
                for f in &mut v2_files {
                    f.path = Path::new(&name).join(&f.path);
                }
            }
            if v1.is_none() {
                files = v2_files.clone();
                total = files.iter().map(|f| f.offset + f.length).max().unwrap_or(0);
            } else {
                if files.iter().filter(|f| !f.padding).count() != v2_files.len() {
                    return Err("Incompatible hybrid file lists".into());
                }
                for (a, b) in files.iter_mut().filter(|f| !f.padding).zip(&v2_files) {
                    if a.path != b.path || a.length != b.length || a.offset != b.offset {
                        return Err("Incompatible hybrid file position".into());
                    }
                    a.root = b.root;
                }
            }
        }
        if v1.is_none() && v2.is_none() {
            return Err("Torrent has neither a v1 nor a v2 hash".into());
        }
        if total > 16 * 1024 * 1024 * 1024 * 1024u64 {
            return Err("Torrent size exceeds limits".into());
        }
        let mut unique = std::collections::BTreeSet::new();
        for f in &files {
            if !unique.insert(f.path.clone()) {
                return Err("Duplicate torrent path".into());
            }
        }
        let count = total.div_ceil(piece_length as u64) as usize;
        if count > 1_048_576 {
            return Err("Too many torrent pieces".into());
        }
        let mut v2_pieces = vec![None; count];
        let layers = top.get(b"piece layers".as_slice()).map(dict).transpose()?;
        for f in &v2_files {
            let Some(root) = f.root else { continue };
            let start = (f.offset / piece_length as u64) as usize;
            let n = f.length.div_ceil(piece_length as u64) as usize;
            if n == 1 {
                v2_pieces[start] = Some(root);
            } else if let Some(layer) = layers.and_then(|l| l.get(root.as_slice())) {
                let layer = bytes(layer)?;
                if layer.len() != n * 32 {
                    return Err("V2 piece layer mismatch".into());
                }
                let mut hashes = Vec::with_capacity(n);
                for h in layer.as_chunks::<32>().0 {
                    let mut a = [0; 32];
                    a.copy_from_slice(h);
                    hashes.push(a);
                }
                if merkle_hashes(&hashes, zero_hash(piece_length / BLOCK)) != root {
                    return Err("V2 piece layer has not been authenticated".into());
                }
                for (i, h) in hashes.into_iter().enumerate() {
                    v2_pieces[start + i] = Some(h);
                }
            }
        }
        if v1_hashes.is_empty() {
            v1_hashes.resize(count, None);
        }
        let mut trackers = Vec::new();
        let mut seen = BTreeSet::new();
        let mut add_tracker = |tracker: &str| -> Result<()> {
            if !seen.contains(tracker) {
                if trackers.len() == 256 {
                    return Err("Too many torrent trackers".into());
                }
                seen.insert(tracker.to_owned());
                trackers.push(tracker.to_owned());
            }
            Ok(())
        };
        if let Some(t) = top.get(b"announce".as_slice())
            && let Ok(t) = std::str::from_utf8(bytes(t)?)
        {
            add_tracker(t)?;
        }
        if let Some(Value::List(tiers)) = top.get(b"announce-list".as_slice()) {
            for tier in tiers {
                if let Value::List(urls) = tier {
                    for u in urls {
                        if let Ok(u) = std::str::from_utf8(bytes(u)?) {
                            add_tracker(u)?;
                        }
                    }
                }
            }
        }
        Ok(Self {
            info,
            encoded,
            v1,
            v2,
            private,
            piece_length,
            pieces: v1_hashes,
            v2_pieces,
            files,
            total,
            trackers,
        })
    }
    pub fn count(&self) -> usize {
        self.pieces.len()
    }
    pub fn piece_size(&self, index: usize) -> usize {
        if self.v1.is_none() {
            return self
                .v2_file(index)
                .map(|f| {
                    f.length
                        .saturating_sub(index as u64 * self.piece_length as u64 - f.offset)
                        .min(self.piece_length as u64) as usize
                })
                .unwrap_or(0);
        }
        (self
            .total
            .saturating_sub(index as u64 * self.piece_length as u64))
        .min(self.piece_length as u64) as usize
    }
    pub fn wire_piece_size(&self, index: usize, v2_wire: bool) -> usize {
        if v2_wire {
            self.v2_file(index)
                .map(|f| {
                    f.length
                        .saturating_sub(index as u64 * self.piece_length as u64 - f.offset)
                        .min(self.piece_length as u64) as usize
                })
                .unwrap_or(0)
        } else {
            self.piece_size(index)
        }
    }
    pub fn v2_file(&self, piece: usize) -> Option<&MediaFile> {
        let offset = piece as u64 * self.piece_length as u64;
        self.files
            .iter()
            .find(|f| !f.padding && f.offset <= offset && offset < f.offset + f.length)
    }
    pub fn verify(&self, piece: usize, data: &[u8]) -> bool {
        let mut hash = self.hasher(piece);
        hash.update(data);
        hash.verify()
    }
    /// Hashes piece `piece` as it is read, so that it is verified without
    /// being held whole.
    pub fn hasher(&self, piece: usize) -> PieceHash<'_> {
        let file = self.v2.and_then(|_| self.v2_file(piece));
        let v2 = file.map(|f| {
            let length = f
                .length
                .saturating_sub(piece as u64 * self.piece_length as u64 - f.offset)
                .min(self.piece_length as u64) as usize;
            let blocks = if f.length <= self.piece_length as u64 {
                length.div_ceil(BLOCK).next_power_of_two()
            } else {
                self.piece_length / BLOCK
            };
            (BlockHashes::new(length), blocks)
        });
        let v1 = self.pieces.get(piece).copied().flatten();
        PieceHash {
            meta: self,
            piece,
            length: self.piece_size(piece),
            fed: 0,
            v1: v1.map(|expected| (Sha1::new(), expected)),
            v2,
        }
    }
}

/// One piece hashed as it is read, in order and in parts of any size: it
/// verifies exactly as `Meta::verify` does with the whole piece.
pub struct PieceHash<'a> {
    meta: &'a Meta,
    piece: usize,
    length: usize,
    fed: usize,
    v1: Option<(Sha1, [u8; 20])>,
    /// The hashes of the piece's v2 file blocks, and how many blocks its
    /// Merkle tree pads them to.
    v2: Option<(BlockHashes, usize)>,
}

impl PieceHash<'_> {
    pub fn update(&mut self, data: &[u8]) {
        self.fed = self.fed.saturating_add(data.len());
        if let Some((hash, _)) = &mut self.v1 {
            hash.update(data);
        }
        if let Some((hashes, _)) = &mut self.v2 {
            hashes.update(data);
        }
    }
    /// Whether the bytes fed are the whole piece and match its hashes.
    pub fn verify(self) -> bool {
        if self.fed != self.length {
            return false;
        }
        if let Some((hash, expected)) = self.v1
            && hash.finalize() != expected
        {
            return false;
        }
        if self.meta.v2.is_some() {
            let Some((hashes, blocks)) = self.v2 else {
                return self.meta.pieces[self.piece].is_some();
            };
            let actual = hashes.root(blocks);
            if let Some(expected) = self.meta.v2_pieces[self.piece] {
                if actual != expected {
                    return false;
                }
            } else if self.meta.v1.is_none() {
                return false;
            }
        }
        true
    }
}

/// The SHA-256 hashes of the 16 KiB blocks of the first `length` bytes fed,
/// the last block possibly short; later bytes are ignored.
pub struct BlockHashes {
    length: usize,
    fed: usize,
    block: Sha256,
    hashes: Vec<[u8; 32]>,
}

impl BlockHashes {
    pub fn new(length: usize) -> Self {
        Self {
            length,
            fed: 0,
            block: Sha256::new(),
            hashes: Vec::with_capacity(length.div_ceil(BLOCK)),
        }
    }
    pub fn update(&mut self, data: &[u8]) {
        let mut data = &data[..data.len().min(self.length - self.fed)];
        while !data.is_empty() {
            let (now, rest) = data.split_at(data.len().min(BLOCK - self.fed % BLOCK));
            self.block.update(now);
            self.fed += now.len();
            if self.fed.is_multiple_of(BLOCK) {
                let block = std::mem::take(&mut self.block);
                self.hashes.push(block.finalize());
            }
            data = rest;
        }
    }
    /// The Merkle root of the blocks, padded with zero hashes to `blocks`.
    pub fn root(mut self, blocks: usize) -> [u8; 32] {
        if !self.fed.is_multiple_of(BLOCK) {
            self.hashes.push(self.block.finalize());
        }
        self.hashes.resize(blocks.max(1), [0; 32]);
        merkle_hashes(&self.hashes, [0; 32])
    }
}

pub fn pair(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut data = [0; 64];
    data[..32].copy_from_slice(a);
    data[32..].copy_from_slice(b);
    sha256(&data)
}
pub fn zero_hash(blocks: usize) -> [u8; 32] {
    let mut h = [0; 32];
    let mut n = 1;
    while n < blocks {
        h = pair(&h, &h);
        n *= 2;
    }
    h
}
pub fn merkle_hashes(hashes: &[[u8; 32]], padding: [u8; 32]) -> [u8; 32] {
    if hashes.is_empty() {
        return padding;
    }
    let mut h = hashes.to_vec();
    h.resize(h.len().next_power_of_two(), padding);
    while h.len() > 1 {
        h = h
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| pair(&v[0], &v[1]))
            .collect();
    }
    h[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2_tree(depth: usize, count: usize) -> Vec<u8> {
        let leaf = Value::Dict(BTreeMap::from([(
            Vec::new(),
            Value::Dict(BTreeMap::from([(b"length".to_vec(), Value::Int(0))])),
        )]));
        let mut tree = Value::Dict(
            (0..count)
                .map(|index| (format!("file-{index:06}").into_bytes(), leaf.clone()))
                .collect(),
        );
        for _ in 0..depth {
            tree = Value::Dict(BTreeMap::from([(vec![b'd'; 255], tree)]));
        }
        crate::bencode::encode(&Value::Dict(BTreeMap::from([(
            b"info".to_vec(),
            Value::Dict(BTreeMap::from([
                (b"name".to_vec(), Value::Bytes(b"root".to_vec())),
                (b"meta version".to_vec(), Value::Int(2)),
                (b"piece length".to_vec(), Value::Int(BLOCK as i64)),
                (b"file tree".to_vec(), tree),
            ])),
        )])))
    }

    #[test]
    fn v2_expanded_paths_have_a_total_budget() {
        let encoded = v2_tree(3, 22_000);
        assert!(encoded.len() < MAX_META);
        assert_eq!(
            Meta::parse(&encoded).err().as_deref(),
            Some("Torrent expanded paths exceed limits")
        );
    }

    #[test]
    fn v2_complete_path_length_is_bounded() {
        assert!(Meta::parse(&v2_tree(2, 2)).is_ok());
        assert_eq!(
            Meta::parse(&v2_tree(17, 1)).err().as_deref(),
            Some("Torrent complete path exceeds limits")
        );
    }

    #[test]
    fn tracker_limit_is_checked_before_reading_more_entries() {
        let info = Value::Dict(BTreeMap::from([
            (b"name".to_vec(), Value::Bytes(b"empty".to_vec())),
            (b"length".to_vec(), Value::Int(0)),
            (b"pieces".to_vec(), Value::Bytes(Vec::new())),
            (b"piece length".to_vec(), Value::Int(BLOCK as i64)),
        ]));
        let encode = |urls| {
            crate::bencode::encode(&Value::Dict(BTreeMap::from([
                (b"info".to_vec(), info.clone()),
                (b"announce".to_vec(), Value::Bytes(b"tracker-0".to_vec())),
                (
                    b"announce-list".to_vec(),
                    Value::List(vec![Value::List(urls)]),
                ),
            ])))
        };
        let mut urls: Vec<_> = (0..256)
            .map(|index| Value::Bytes(format!("tracker-{index}").into_bytes()))
            .collect();
        let meta = Meta::parse(&encode(urls.clone())).unwrap();
        assert_eq!(meta.trackers.len(), 256);
        assert_eq!(meta.trackers[0], "tracker-0");
        urls.push(Value::Bytes(b"tracker-256".to_vec()));
        urls.push(Value::Int(1));
        assert_eq!(
            Meta::parse(&encode(urls)).unwrap_err(),
            "Too many torrent trackers"
        );
    }

    #[test]
    fn hybrid_roots_follow_matched_payload_files_and_skip_v1_padding() {
        let file = |name: &[u8], length, padding| {
            let mut fields = BTreeMap::from([
                (
                    b"path".to_vec(),
                    Value::List(vec![Value::Bytes(name.to_vec())]),
                ),
                (b"length".to_vec(), Value::Int(length)),
            ]);
            if padding {
                fields.insert(b"attr".to_vec(), Value::Bytes(b"p".to_vec()));
            }
            Value::Dict(fields)
        };
        let leaf = |root: [u8; 32]| {
            Value::Dict(BTreeMap::from([(
                Vec::new(),
                Value::Dict(BTreeMap::from([
                    (b"length".to_vec(), Value::Int(1)),
                    (b"pieces root".to_vec(), Value::Bytes(root.to_vec())),
                ])),
            )]))
        };
        let roots = [sha256(b"a"), sha256(b"b")];
        let info = Value::Dict(BTreeMap::from([
            (b"name".to_vec(), Value::Bytes(b"root".to_vec())),
            (b"meta version".to_vec(), Value::Int(2)),
            (b"piece length".to_vec(), Value::Int(BLOCK as i64)),
            (b"pieces".to_vec(), Value::Bytes(vec![0; 40])),
            (
                b"files".to_vec(),
                Value::List(vec![
                    file(b"a", 1, false),
                    file(b"pad", BLOCK as i64 - 1, true),
                    file(b"b", 1, false),
                ]),
            ),
            (
                b"file tree".to_vec(),
                Value::Dict(BTreeMap::from([
                    (b"a".to_vec(), leaf(roots[0])),
                    (b"b".to_vec(), leaf(roots[1])),
                ])),
            ),
        ]));
        let encoded =
            crate::bencode::encode(&Value::Dict(BTreeMap::from([(b"info".to_vec(), info)])));
        let meta = Meta::parse(&encoded).unwrap();
        assert_eq!(
            meta.files.iter().map(|file| file.root).collect::<Vec<_>>(),
            [Some(roots[0]), None, Some(roots[1])]
        );
    }

    fn single(piece_length: usize, payload: &[u8]) -> Result<Meta> {
        let info = Value::Dict(BTreeMap::from([
            (b"name".to_vec(), Value::Bytes(b"large.bin".to_vec())),
            (b"length".to_vec(), Value::Int(payload.len() as i64)),
            (b"piece length".to_vec(), Value::Int(piece_length as i64)),
            (b"pieces".to_vec(), Value::Bytes(sha1(payload).to_vec())),
        ]));
        Meta::parse(&crate::bencode::encode(&Value::Dict(BTreeMap::from([(
            b"info".to_vec(),
            info,
        )]))))
    }

    #[test]
    fn metainfo_with_its_keys_out_of_order_is_refused() {
        // Its info-hash comes from these very bytes: unlike a tracker's
        // reply, a torrent must stay canonical.
        let payload = vec![7; 1000];
        let torrent = |fields: &[&[u8]], after: &[u8]| {
            let mut encoded = b"d4:infod".to_vec();
            for field in fields {
                encoded.extend_from_slice(field);
            }
            encoded.extend_from_slice(b"6:pieces20:");
            encoded.extend_from_slice(&sha1(&payload));
            encoded.push(b'e');
            encoded.extend_from_slice(after);
            encoded.push(b'e');
            encoded
        };
        let length: &[u8] = b"6:lengthi1000e";
        let name: &[u8] = b"4:name9:large.bin";
        let piece: &[u8] = b"12:piece lengthi16384e";
        assert!(Meta::parse(&torrent(&[length, name, piece], b"")).is_ok());
        let announce = b"8:announce24:http://tracker.invalid/a";
        for encoded in [
            torrent(&[name, length, piece], b""),
            torrent(&[length, name, piece], announce),
        ] {
            let error = Meta::parse(&encoded).unwrap_err();
            assert!(error.ends_with("noncanonical dictionary keys"));
        }
    }

    #[test]
    fn piece_lengths_are_powers_of_two_from_a_block_to_128_mib() {
        let payload = vec![7; 1000];
        for accepted in [BLOCK, 16 << 20, 32 << 20, 64 << 20, MAX_PIECE] {
            let meta = single(accepted, &payload).unwrap();
            assert_eq!(meta.piece_length, accepted);
            assert_eq!(meta.count(), 1);
            assert!(meta.verify(0, &payload));
        }
        // Below a block, above the maximum, or not a power of two.
        for refused in [BLOCK / 2, MAX_PIECE * 2, 3 * BLOCK, 48 << 20] {
            assert_eq!(
                single(refused, &payload).err().as_deref(),
                Some("Torrent piece length is not allowed"),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_piece_hashed_in_parts_verifies_as_the_whole_piece() {
        let payload: Vec<u8> = (0..5 * BLOCK + 123).map(|n| (n % 251) as u8).collect();
        let meta = single(8 * BLOCK, &payload).unwrap();
        for size in [1, 7, BLOCK - 1, BLOCK, BLOCK + 3, payload.len()] {
            let mut hash = meta.hasher(0);
            for part in payload.chunks(size) {
                hash.update(part);
            }
            assert!(hash.verify(), "{size}");
        }
        let mut short = meta.hasher(0);
        short.update(&payload[1..]);
        assert!(!short.verify());
        let mut long = meta.hasher(0);
        long.update(&payload);
        long.update(&[0]);
        assert!(!long.verify());
        let mut altered = payload.clone();
        altered[3 * BLOCK] ^= 1;
        assert!(!meta.verify(0, &altered));
    }

    #[test]
    fn block_hashes_fed_in_parts_build_the_tree_of_the_whole() {
        let data: Vec<u8> = (0..3 * BLOCK + 5).map(|n| (n % 241) as u8).collect();
        let mut leaves: Vec<_> = data.chunks(BLOCK).map(sha256).collect();
        leaves.resize(8, [0; 32]);
        let expected = merkle_hashes(&leaves, [0; 32]);
        for size in [1, 100, BLOCK, BLOCK + 1, data.len()] {
            let mut hashes = BlockHashes::new(data.len());
            for part in data.chunks(size) {
                hashes.update(part);
            }
            // Bytes past its length are not hashed.
            hashes.update(&[9; 10]);
            assert_eq!(hashes.root(8), expected, "{size}");
        }
        let mut empty = BlockHashes::new(0);
        empty.update(&data);
        assert_eq!(empty.root(1), [0; 32]);
    }
}
