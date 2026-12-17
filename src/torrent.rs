//! Original BitTorrent implementation using only Rust's standard library.
#[path = "torrent/check.rs"]
mod check;
#[path = "torrent/control.rs"]
mod control;
#[path = "torrent/cross_seed.rs"]
mod cross_seed;
#[path = "torrent/dht_node.rs"]
mod dht_node;
#[path = "torrent/discovery.rs"]
mod discovery;
#[path = "torrent/identity.rs"]
mod identity;
#[path = "torrent/index.rs"]
mod index;
#[path = "torrent/inspection.rs"]
mod inspection;
#[path = "torrent/link.rs"]
mod link;
#[path = "torrent/metainfo.rs"]
mod metainfo;
#[path = "torrent/mse.rs"]
mod mse;
#[path = "torrent/parallel.rs"]
mod parallel;
#[path = "torrent/queue.rs"]
mod queue;
#[path = "torrent/removal.rs"]
mod removal;
#[path = "torrent/rows.rs"]
pub(crate) mod rows;
#[path = "torrent/schedule.rs"]
mod schedule;
#[path = "torrent/selection.rs"]
mod selection;
#[path = "torrent/transport.rs"]
pub mod transport;
#[path = "torrent/tuning.rs"]
mod tuning;
#[path = "torrent/utp.rs"]
mod utp;
#[path = "torrent/wire.rs"]
pub(crate) mod wire;
use control::RateGate;
pub use control::{FilePriority, TorrentControl, TransferPolicy};
pub use cross_seed::{
    CandidateLayout, CrossSeedRequest, MAX_CROSS_SEED_METADATA, ReuseSource, candidate_layout,
    downloadable_extra,
};
pub use identity::ClientIdentity;
pub(crate) use inspection::metainfo_metadata;
pub use inspection::{MetadataFile, TorrentMetadata, inspect_metadata};
pub use link::{LINK_OTHER_DISK, LINK_TAKEN};
pub use selection::{FileSelection, SelectionUpdate};

use crate::{
    Result,
    bencode::Value,
    storage::{self, Root},
};
use metainfo::{BLOCK, MAX_META, Meta, confined};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    net::SocketAddr,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The largest .torrent file a client takes.
pub const MAX_TORRENT_BYTES: usize = MAX_META;

/// How an error for a .torrent link that answered other than with success
/// begins; the status follows as " (HTTP NNN)".
pub(crate) const METADATA_REJECTED: &str = "Metadata download was rejected";

/// The HTTP status of a [`METADATA_REJECTED`] error, if it is one.
pub(crate) fn rejected_status(error: &str) -> Option<u16> {
    error
        .strip_prefix(METADATA_REJECTED)?
        .strip_prefix(" (HTTP ")?
        .get(..3)?
        .parse()
        .ok()
}

#[derive(Clone, Debug)]
pub struct DownloadConfig {
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub listen_port: u16,
    pub seed: bool,
    pub dht: bool,
    pub pex: bool,
    /// User download queue limit; zero imposes no user queue limit.
    pub max_active: usize,
    /// User seed queue limit; zero imposes no user queue limit.
    pub max_seeding: usize,
    /// User peer limit per download; zero imposes none, leaving only the
    /// per-download memory budget.
    pub max_peers: usize,
    /// Free space kept on the download folder's disk: below it, downloads
    /// wait. Zero keeps no margin; a full disk still makes them wait.
    pub min_free_bytes: u64,
}
impl DownloadConfig {
    /// Downloads that may run at once: the user limit, or all of them.
    fn download_slots(&self) -> usize {
        match self.max_active {
            0 => usize::MAX,
            n => n,
        }
    }
    /// Transfers kept in memory: those that may run, plus a window of `extra`.
    fn resident(&self, extra: usize) -> usize {
        self.download_slots().saturating_add(extra)
    }
}
#[derive(Clone, Debug)]
pub struct DownloadStatus {
    pub id: String,
    pub progress: f64,
    pub ready: bool,
    /// All retained file interests are verified, independently of whole-torrent readiness.
    pub selected_ready: bool,
    pub files: Vec<PathBuf>,
    /// Only paths published after piece verification, file-root checks and disk synchronization.
    pub available_files: Vec<PathBuf>,
    pub message: String,
}
#[derive(Clone)]
struct Source {
    original: String,
    v1: Option<[u8; 20]>,
    v2: Option<[u8; 32]>,
    trackers: Vec<String>,
    // Unresolved authorities: persisted magnets are parsed without network I/O.
    peers: Vec<String>,
    meta: Option<Meta>,
}

pub(crate) struct TransferCounters {
    pub downloaded: AtomicU64,
    pub uploaded: AtomicU64,
    pub verified: AtomicU64,
    /// Selected payload bytes still to verify in the current run, or
    /// `UNKNOWN_LEFT` until a run has counted them.
    pub selected_left: AtomicU64,
}
pub(crate) const UNKNOWN_LEFT: u64 = u64::MAX;
impl Default for TransferCounters {
    fn default() -> Self {
        Self {
            downloaded: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            verified: AtomicU64::new(0),
            selected_left: AtomicU64::new(UNKNOWN_LEFT),
        }
    }
}
/// One connection of a running download, as the transfer details show it.
struct PeerView {
    address: SocketAddr,
    /// False until the handshake completes.
    connected: bool,
    /// None until the peer says which pieces it has; some never do.
    progress: Option<f64>,
    downloading: bool,
    received_bytes: u64,
}
/// A peer this transfer seeds to, kept while its incoming connection lasts.
#[derive(Clone)]
struct SeedingPeer {
    address: SocketAddr,
    /// None until the peer says which pieces it has.
    progress: Option<f64>,
    interested: bool,
    sent_bytes: u64,
    last_sent: Option<Instant>,
}
/// Keys of `Job::seeding_peers`, unique across transfers.
static SEEDING_PEER_KEY: AtomicU64 = AtomicU64::new(0);
/// Takes a seeding peer off its transfer when the connection ends.
struct SeedingRegistration<'a> {
    jobs: &'a Jobs,
    id: String,
    key: u64,
}
impl Drop for SeedingRegistration<'_> {
    fn drop(&mut self) {
        if let Ok(mut jobs) = self.jobs.lock()
            && let Some(job) = jobs.get_mut(&self.id)
        {
            job.seeding_peers.remove(&self.key);
        }
    }
}
struct AnnounceState {
    started: bool,
    completed: bool,
    stopped: bool,
    /// The tracker still lists this peer from the last run: the next
    /// announce goes on with that session rather than starting one.
    listed: bool,
    in_flight: bool,
    next: Instant,
    retry_after: Instant,
    /// When this tracker was first asked about the transfer here.
    first: Option<Instant>,
    /// What the last answer said, for the transfer details.
    last_at: u64,
    last_error: Option<String>,
    /// The tracker's warning beside a working answer.
    last_warning: Option<String>,
    /// Refusals in a row since its last working answer.
    refusals: u32,
    seeders: Option<u64>,
    leechers: Option<u64>,
    peers: usize,
    /// What is kept of the answers for the next start.
    record: schedule::Record,
}
impl Default for AnnounceState {
    fn default() -> Self {
        Self {
            started: false,
            completed: false,
            stopped: false,
            listed: false,
            in_flight: false,
            next: Instant::now(),
            retry_after: Instant::now(),
            first: None,
            last_at: 0,
            last_error: None,
            last_warning: None,
            refusals: 0,
            seeders: None,
            leechers: None,
            peers: 0,
            record: schedule::Record::default(),
        }
    }
}
struct Job {
    persistence_failed: AtomicBool,
    retiring: bool,
    /// Set by `Client::remove`: once its activity drains, the manager forgets
    /// the transfer instead of keeping it, and deletes its files when true.
    removing: Option<bool>,
    /// The peers of the running download, refreshed by its coordinator.
    live_peers: Vec<PeerView>,
    /// Addresses the download knows of, from trackers, DHT and PEX.
    known_peers: usize,
    /// Incoming peers served from verified data, by registration key.
    seeding_peers: BTreeMap<u64, SeedingPeer>,
    /// Where the running download takes incoming peers of its torrent.
    inbound: Option<std::sync::mpsc::SyncSender<wire::Inbound>>,
    admitted: bool,
    needs_rehash: bool,
    seed_queued: bool,
    index: Option<Arc<Mutex<index::TransferIndex>>>,
    cross_seed: Option<Arc<cross_seed::CrossSeed>>,
    /// Added while this client runs, not restored: its trackers are asked
    /// again quickly while they do not know it yet.
    fresh: bool,
    source: Source,
    meta: Option<Arc<Meta>>,
    status: DownloadStatus,
    running: bool,
    paused: bool,
    failed: bool,
    cancel: Arc<AtomicBool>,
    peers: Vec<SocketAddr>,
    tracker_peers: BTreeSet<SocketAddr>,
    counters: Arc<TransferCounters>,
    announcements: BTreeMap<String, AnnounceState>,
    /// The trackers' schedule kept from the last run.
    kept_announces: schedule::Kept,
    announce_hash: Option<[u8; 20]>,
    dht_next: Instant,
    dht_in_flight: bool,
    control: TorrentControl,
    piece_order: Arc<Vec<usize>>,
    download_gate: Arc<RateGate>,
    upload_gate: Arc<RateGate>,
    seed_clock: Option<(Instant, u64)>,
    seed_partial: Duration,
    upload_reserved: u64,
    saved_control: Vec<u8>,
    check: check::State,
}
impl Job {
    /// What transfer `id` shows its trackers and peers.
    fn identity(&self, id: &str, identities: &identity::Identities) -> Arc<identity::Identity> {
        identities.of(id, tracker_urls(&self.source, self.meta.as_deref()))
    }
}
/// Every tracker of a transfer: its source's and its metadata's.
fn tracker_urls<'a>(source: &'a Source, meta: Option<&'a Meta>) -> impl Iterator<Item = &'a str> {
    let listed = meta.into_iter().flat_map(|meta| &meta.trackers);
    source.trackers.iter().chain(listed).map(String::as_str)
}
/// How a client runs, besides its download settings.
#[derive(Clone, Debug)]
pub struct ClientMode {
    /// False opens a seed-only client: complete transfers seed and files are
    /// checked, but no piece is requested and no metadata is fetched.
    pub fetch: bool,
    /// Bytes per second a check of existing files reads at most; zero does
    /// not limit it.
    pub check_limit_bps: u64,
    /// The identities shown to chosen trackers and their torrents' peers
    /// instead of Mynou's own, from `downloads.client_identities`.
    pub identities: Vec<ClientIdentity>,
    /// The library's folders: removing a transfer deletes no file in one that
    /// lies in the download folder.
    pub library: Vec<PathBuf>,
}
impl Default for ClientMode {
    fn default() -> Self {
        Self {
            fetch: true,
            check_limit_bps: 0,
            identities: Vec::new(),
            library: Vec::new(),
        }
    }
}
struct PolicyRuntime {
    seed_queue: queue::SeedQueue,
    download: Arc<RateGate>,
    upload: Arc<RateGate>,
    /// Every outbound peer, tracker and DHT exchange of the client.
    network: Arc<dyn transport::Network>,
    /// How the client opened; its limits and check rate are in `tuning`.
    mode: ClientMode,
    /// What each transfer shows its trackers and peers.
    identities: identity::Identities,
    /// What changes while the client runs: limits, default policy and the
    /// check rate.
    tuning: tuning::Tuning,
}
pub(crate) fn add_payload(counter: &AtomicU64, bytes: u64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(bytes))
    });
}
type AdmissionGate = Arc<dyn Fn(&str) -> Result<bool> + Send + Sync>;
type Jobs = Arc<Mutex<BTreeMap<String, Job>>>;
pub struct Client {
    admission: Option<AdmissionGate>,
    config: DownloadConfig,
    index: Arc<Mutex<index::TransferIndex>>,
    jobs: Jobs,
    stop: Arc<AtomicBool>,
    manager: Option<JoinHandle<()>>,
    listener: Option<JoinHandle<()>>,
    /// uTP and the DHT node on the BitTorrent UDP port.
    hub: Option<Arc<utp::Hub>>,
    policy: Arc<PolicyRuntime>,
    /// What the transfer table read last, to read again only what changed;
    /// boxed, so the client stays small.
    rows: Box<Mutex<rows::Cache>>,
}

fn hex(input: &[u8]) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(input.len() * 2);
    for b in input {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 15) as usize] as char);
    }
    out
}
fn decode_hex<const N: usize>(input: &str) -> Result<[u8; N]> {
    if input.len() != N * 2 {
        return Err("Invalid torrent hash length".into());
    }
    let mut out = [0; N];
    for (i, c) in input.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let digit = |b: u8| -> Result<u8> {
            match b {
                b'0'..=b'9' => Ok(b - b'0'),
                b'a'..=b'f' => Ok(b - b'a' + 10),
                b'A'..=b'F' => Ok(b - b'A' + 10),
                _ => Err("Invalid torrent hash".into()),
            }
        };
        out[i] = digit(c[0])? * 16 + digit(c[1])?;
    }
    Ok(out)
}
fn decode_base32(input: &str) -> Result<[u8; 20]> {
    if input.len() != 32 {
        return Err("Invalid base32 hash".into());
    }
    let mut out = [0; 20];
    let mut acc = 0u32;
    let mut bits = 0;
    let mut n = 0;
    for b in input.bytes() {
        let v = match b.to_ascii_uppercase() {
            b'A'..=b'Z' => b.to_ascii_uppercase() - b'A',
            b'2'..=b'7' => b - b'2' + 26,
            _ => return Err("Invalid base32 hash".into()),
        };
        acc = (acc << 5) | u32::from(v);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[n] = (acc >> bits) as u8;
            n += 1;
            acc &= (1 << bits) - 1;
        }
    }
    Ok(out)
}
pub(crate) fn url_decode(s: &str) -> Result<String> {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                if i + 2 >= b.len() {
                    return Err("Truncated URL escape".into());
                }
                let n = decode_hex::<1>(
                    std::str::from_utf8(&b[i + 1..i + 3]).map_err(|_| "Invalid escape")?,
                )?;
                out.push(n[0]);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            v => {
                out.push(v);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "Magnet parameter is not valid UTF-8".into())
}

/// What a request's transfer is added from.
#[derive(Clone, Copy)]
enum Given<'a> {
    /// A magnet, a local `.torrent` file or a link the client downloads.
    Link(&'a str),
    /// Metainfo already downloaded.
    Metainfo(&'a [u8]),
}

impl Source {
    fn parse(network: &dyn transport::Network, source: &str) -> Result<Self> {
        Self::parse_with_deadline(network, source, None)
    }
    fn parse_with_deadline(
        network: &dyn transport::Network,
        source: &str,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        if source.starts_with("magnet:?") {
            return Self::parse_magnet_with_deadline(source, deadline);
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err("Torrent metadata deadline exceeded".into());
        }
        if source.len() > 64 * 1024 {
            return Err("Torrent source is too long".into());
        }
        let mut result = Self {
            original: source.to_owned(),
            v1: None,
            v2: None,
            trackers: Vec::new(),
            peers: Vec::new(),
            meta: None,
        };
        let encoded = if source.starts_with("http://") || source.starts_with("https://") {
            let mut client = network.http().with_max_body(MAX_META);
            if let Some(end) = deadline {
                client = client.with_timeout(
                    end.checked_duration_since(Instant::now())
                        .filter(|remaining| !remaining.is_zero())
                        .ok_or("Torrent metadata deadline exceeded")?
                        .min(Duration::from_secs(20)),
                );
            }
            let r = client.get(source)?;
            // The status only: the link may carry a key, and the body is
            // the tracker's.
            if r.status != 200 {
                return Err(format!("{METADATA_REJECTED} (HTTP {})", r.status));
            }
            r.body
        } else {
            let path = Path::new(source);
            let inspected = fs::symlink_metadata(path).map_err(|_| "Torrent file not found")?;
            if !inspected.is_file() {
                return Err("Torrent source must be a regular file".into());
            }
            let file = crate::store::open_inspected(path, &inspected)
                .map_err(|_| "Could not open torrent file")?;
            let mut data = Vec::new();
            file.take((MAX_META + 1) as u64)
                .read_to_end(&mut data)
                .map_err(|_| "Could not read torrent file")?;
            data
        };
        let meta = Meta::parse(&encoded)?;
        result.v1 = meta.v1;
        result.v2 = meta.v2;
        result.trackers = meta.trackers.clone();
        result.meta = Some(meta);
        if result.v1.is_some_and(|h| h == [0; 20]) || result.v2.is_some_and(|h| h[..20] == [0; 20])
        {
            return Err("Zero torrent hash is not allowed".into());
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err("Torrent metadata deadline exceeded".into());
        }
        Ok(result)
    }
    // Restored magnet state has no metadata-fetch branch. Keeping this parser
    // separate makes the local-state trust boundary explicit.
    fn parse_magnet_with_deadline(source: &str, deadline: Option<Instant>) -> Result<Self> {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err("Torrent metadata deadline exceeded".into());
        }
        if source.len() > 64 * 1024 {
            return Err("Torrent source is too long".into());
        }
        let query = source
            .strip_prefix("magnet:?")
            .ok_or("Persisted source must be a magnet")?;
        let mut result = Self {
            original: source.to_owned(),
            v1: None,
            v2: None,
            trackers: Vec::new(),
            peers: Vec::new(),
            meta: None,
        };
        for part in query.split('&') {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err("Torrent metadata deadline exceeded".into());
            }
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            let value = url_decode(value)?;
            match key {
                "xt" => {
                    if let Some(hash) = value.strip_prefix("urn:btih:") {
                        let hash = if hash.len() == 32 {
                            decode_base32(hash)?
                        } else {
                            decode_hex(hash)?
                        };
                        if result.v1.is_some_and(|v| v != hash) {
                            return Err("Magnet contains conflicting v1 hashes".into());
                        }
                        result.v1 = Some(hash);
                    } else if let Some(hash) = value.strip_prefix("urn:btmh:1220") {
                        let hash = decode_hex(hash)?;
                        if result.v2.is_some_and(|v| v != hash) {
                            return Err("Magnet contains conflicting v2 hashes".into());
                        }
                        result.v2 = Some(hash);
                    }
                }
                "tr" => {
                    if result.trackers.len() >= 256 {
                        return Err("Too many magnet trackers".into());
                    }
                    if value.starts_with("http://")
                        || value.starts_with("https://")
                        || value.starts_with("udp://")
                    {
                        result.trackers.push(value);
                    }
                }
                "x.pe" => {
                    if result.peers.len() >= 256 {
                        return Err("Too many magnet peers".into());
                    }
                    // Validate syntax only. Resolution belongs to the active
                    // transport, never to restore, admission or offline parsing.
                    let (_, port) = value.rsplit_once(':').ok_or("Invalid x.pe address")?;
                    if port.is_empty()
                        || !port.bytes().all(|byte| byte.is_ascii_digit())
                        || value.contains(['/', '?', '#'])
                    {
                        return Err("Invalid x.pe address".into());
                    }
                    crate::net::parse_url(&format!("http://{value}"))
                        .map_err(|_| "Invalid x.pe address")?;
                    result.peers.push(value);
                }
                _ => {}
            }
        }
        if result.v1.is_none() && result.v2.is_none() {
            return Err("Magnet has no valid btih or btmh hash".into());
        }
        if result.v1.is_some_and(|h| h == [0; 20]) || result.v2.is_some_and(|h| h[..20] == [0; 20])
        {
            return Err("Zero torrent hash is not allowed".into());
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err("Torrent metadata deadline exceeded".into());
        }
        Ok(result)
    }
    /// A torrent from metainfo already downloaded, kept in `state` as one
    /// restored from its state is: named by its persisted metadata file.
    fn from_metainfo(encoded: &[u8], state: &Path) -> Result<Self> {
        if encoded.len() > MAX_META {
            return Err("Torrent metadata is too large".into());
        }
        let meta = Meta::parse(encoded)?;
        if meta.v1.is_some_and(|h| h == [0; 20]) || meta.v2.is_some_and(|h| h[..20] == [0; 20]) {
            return Err("Zero torrent hash is not allowed".into());
        }
        let mut source = Self {
            original: String::new(),
            v1: meta.v1,
            v2: meta.v2,
            trackers: meta.trackers.clone(),
            peers: Vec::new(),
            meta: Some(meta),
        };
        source.original = state
            .join(format!("{}.torrent", source.id()))
            .to_string_lossy()
            .into_owned();
        Ok(source)
    }
    /// Resolve only when an active operation has its explicit network context.
    fn peer_addresses(
        &self,
        network: &dyn transport::Network,
        deadline: Instant,
    ) -> Result<Vec<SocketAddr>> {
        if Instant::now() >= deadline {
            return Err("Torrent metadata deadline exceeded".into());
        }
        let mut addresses = Vec::new();
        for authority in &self.peers {
            if Instant::now() >= deadline {
                return Err("Torrent metadata deadline exceeded".into());
            }
            let resolved = network.resolve(authority, deadline);
            if Instant::now() >= deadline {
                return Err("Torrent metadata deadline exceeded".into());
            }
            let Ok(resolved) = resolved else {
                continue;
            };
            addresses.extend(resolved.into_iter().take(4).take(256 - addresses.len()));
            if addresses.len() == 256 {
                break;
            }
        }
        // A dead hint is skipped while trackers can still find peers; hints
        // that are the only source and all fail leave nothing to wait for.
        if addresses.is_empty() && !self.peers.is_empty() && self.trackers.is_empty() {
            return Err("Could not resolve magnet peer".into());
        }
        Ok(addresses)
    }
    fn matches_identity(&self, expected: &str) -> bool {
        self.v1.is_some_and(|hash| hex(&hash) == expected)
            || self.v2.is_some_and(|hash| hex(&hash) == expected)
            || self.meta.as_ref().is_some_and(|meta| {
                meta.v1.is_some_and(|hash| hex(&hash) == expected)
                    || meta.v2.is_some_and(|hash| hex(&hash) == expected)
            })
    }
    fn id(&self) -> String {
        if let Some(hash) = self.v2 {
            hex(&hash)
        } else {
            hex(&self.v1.unwrap_or([0; 20]))
        }
    }
    fn wire_hash(&self) -> [u8; 20] {
        self.v1.unwrap_or_else(|| {
            let mut h = [0; 20];
            if let Some(v) = self.v2 {
                h.copy_from_slice(&v[..20]);
            }
            h
        })
    }
}

fn mkdir_private(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|_| "Could not create download directory")?;
    let meta = fs::symlink_metadata(path).map_err(|_| "Directory not found")?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("Invalid download directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|_| "Could not set download permissions")?;
    }
    Ok(())
}
/// Where a transfer's files are: its own folder in the download folder, or
/// the folder a torrent was added to.
fn payload_base(config: &DownloadConfig, id: &str, folder: Option<&Path>) -> PathBuf {
    match folder {
        Some(folder) => config.data_dir.join(folder),
        None => config.data_dir.join(id),
    }
}
fn job_base(config: &DownloadConfig, job: &Job) -> PathBuf {
    payload_base(config, &job.status.id, job.check.folder.as_deref())
}
/// Creates the folder of a transfer's files. A transfer's own folder is
/// private; a folder a torrent was added to is the user's: created when it is
/// missing, never changed.
fn prepare_base(base: &Path, own: bool) -> Result<()> {
    let _call = storage::enter(Root::Downloads);
    if own {
        return mkdir_private(base);
    }
    fs::create_dir_all(base).map_err(|_| "Could not create download directory")?;
    let meta = fs::symlink_metadata(base).map_err(|_| "Directory not found")?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("Invalid download directory".into());
    }
    Ok(())
}
/// Why a payload file is never written: another path shares its data.
const SHARED: &str = "Mynou never writes into a file that has other hard links";
/// The metadata of a payload file that has other hard links. Such a file is
/// read and seeded, never written, resized or synchronized.
fn shared_file(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if linked(&metadata) => Ok(Some(metadata)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("Could not inspect media file".into()),
    }
}
fn linked(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.is_file() && metadata.nlink() > 1
}
/// Suspend a persisted native job while no Client owns its state directory.
/// The caller must hold the application's offline store lock.
pub fn pause_persisted(config: &DownloadConfig, id: &str) -> Result<()> {
    if !(id.len() == 40 || id.len() == 64) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid download identity".into());
    }
    atomic_write(&config.state_dir.join(format!("{id}.paused")), b"paused\n")
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let _call = storage::enter(Root::State);
    let parent = path.parent().ok_or("State path has no parent directory")?;
    mkdir_private(parent)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            private_state_file(&metadata)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Could not inspect state file".into()),
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    static TEMPORARY: AtomicU64 = AtomicU64::new(0);
    let temporary = parent.join(format!(
        ".tmp-{}-{nonce}-{}",
        std::process::id(),
        TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = crate::store::private_options()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| crate::store::storage_io("Transfer storage", "write", &error))?;
        file.write_all(data)
            .and_then(|()| crate::store::sync_file(&file))
            .map_err(|error| crate::store::storage_io("Transfer storage", "write", &error))?;
        fs::rename(&temporary, path)
            .map_err(|error| crate::store::storage_io("Transfer storage", "write", &error))?;
        crate::store::sync_directory(parent)
            .map_err(|error| crate::store::storage_sync("Transfer storage", &error))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
fn private_state_file(metadata: &fs::Metadata) -> Result<()> {
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err("Special state files are not allowed".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err("Hardlinked state files are not allowed".into());
        }
    }
    Ok(())
}
/// A payload file Mynou may write: a regular file of its own, or none yet.
fn inspect_media_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if linked(&metadata) => Err(SHARED.into()),
        Ok(metadata) => private_state_file(&metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Could not inspect media file".into()),
    }
}
/// A payload file Mynou may read: any regular file. Every piece is verified
/// against its hash before it is used or sent.
fn readable_media_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            Err("Special state files are not allowed".into())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Could not inspect media file".into()),
    }
}
fn persisted_pause(config: &DownloadConfig, id: &str) -> Result<bool> {
    let path = config.state_dir.join(format!("{id}.paused"));
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            private_state_file(&metadata)?;
            if metadata.len() != 7 {
                return Err("Invalid persisted pause marker".into());
            }
            let mut marker = Vec::new();
            crate::store::open_inspected(&path, &metadata)
                .and_then(|file| {
                    file.take(8)
                        .read_to_end(&mut marker)
                        .map_err(|error| error.to_string())
                })
                .map_err(|_| "Could not read persisted pause marker")?;
            if marker != b"paused\n" {
                return Err("Invalid persisted pause marker".into());
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("Could not inspect persisted pause marker".into()),
    }
}
/// The random part of this client's peer IDs, kept in the state directory so
/// that after a restart it announces as the same peer. With a new ID at each
/// start, private trackers would list the old one until it timed out, and
/// some refuse an account seen from too many places at once. Mynou's own
/// peer ID and those of `downloads.client_identities` all come from it.
fn peer_random(state_dir: &Path) -> Result<[u8; 12]> {
    let path = state_dir.join("peer-id");
    if let Some(kept) = kept_peer_id(&path) {
        return Ok(kept);
    }
    let random = crate::crypto::random_bytes::<12>()?;
    // Best effort: without the file, the next start picks a new ID, as before.
    if let Err(error) = atomic_write(&path, &random) {
        crate::debug!("Could not keep the peer ID: {error}");
    }
    Ok(random)
}
/// The random part of the peer ID kept by an earlier start, if it is sound.
fn kept_peer_id(path: &Path) -> Option<[u8; 12]> {
    let metadata = fs::symlink_metadata(path).ok()?;
    private_state_file(&metadata).ok()?;
    let mut kept = Vec::new();
    crate::store::open_inspected(path, &metadata)
        .ok()?
        .take(13)
        .read_to_end(&mut kept)
        .ok()?;
    kept.try_into().ok()
}

fn piece_order(meta: &Meta, priorities: &BTreeMap<usize, FilePriority>) -> Vec<usize> {
    let ranks = piece_ranks(meta, priorities);
    let mut order = Vec::with_capacity(meta.count());
    for rank in (0..=2).rev() {
        order.extend(
            ranks
                .iter()
                .enumerate()
                .filter_map(|(index, value)| (*value == rank).then_some(index)),
        );
    }
    order
}
/// Each piece's priority: the highest of the files it holds data of.
fn piece_ranks(meta: &Meta, priorities: &BTreeMap<usize, FilePriority>) -> Vec<u8> {
    let mut ranks = vec![0u8; meta.count()];
    for (index, file) in meta
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| !file.padding && file.length != 0)
    {
        let rank = priorities.get(&index).copied().unwrap_or_default().rank();
        let first = (file.offset / meta.piece_length as u64) as usize;
        let last = ((file.offset + file.length - 1) / meta.piece_length as u64) as usize;
        for value in ranks.iter_mut().take(last.saturating_add(1)).skip(first) {
            *value = (*value).max(rank);
        }
    }
    ranks
}
fn verified_piece_bytes(meta: &Meta, index: usize) -> u64 {
    let start = index as u64 * meta.piece_length as u64;
    let end = start + meta.piece_size(index) as u64;
    meta.files
        .iter()
        .filter(|file| !file.padding)
        .map(|file| {
            end.min(file.offset + file.length)
                .saturating_sub(start.max(file.offset))
        })
        .sum()
}

fn seed_clock_snapshot(job: &Job) -> (u64, Duration) {
    if let Some((started, base)) = job.seed_clock {
        let elapsed = started.elapsed().saturating_add(job.seed_partial);
        (
            base.saturating_add(elapsed.as_secs()),
            Duration::from_nanos(u64::from(elapsed.subsec_nanos())),
        )
    } else {
        (job.control.seed_elapsed_secs, job.seed_partial)
    }
}
fn clock_control(job: &Job) -> (TorrentControl, Duration) {
    let mut control = job.control.clone();
    control.downloaded_bytes = job.counters.downloaded.load(Ordering::Relaxed);
    control.uploaded_bytes = job.counters.uploaded.load(Ordering::Relaxed);
    let (seconds, partial) = seed_clock_snapshot(job);
    control.seed_elapsed_secs = seconds;
    (control, partial)
}
fn snapshot_control(job: &Job) -> TorrentControl {
    clock_control(job).0
}
fn settle_seed_clock(job: &mut Job) {
    let (control, partial) = clock_control(job);
    job.control = control;
    job.seed_partial = partial;
    job.seed_clock = None;
}
/// Whether a transfer owes its swarm the rest of its download and its
/// seeding, whether or not a request still owns it: a private torrent that
/// already took payload from its peers. Its trackers count that download,
/// and one that never announces again is held against the account. Both
/// facts are durable, the metadata's private flag and the downloaded counter
/// its catalog record keeps, so the answer survives a restart. A cross-seed
/// reads another transfer's files, and a transfer being removed is going
/// away: neither owes anything of its own.
fn owes_swarm(job: &Job) -> bool {
    let downloaded = job.counters.downloaded.load(Ordering::Relaxed);
    job.cross_seed.is_none()
        && job.removing.is_none()
        && job.meta.as_ref().is_some_and(|meta| meta.private)
        && downloaded.max(job.control.downloaded_bytes) > 0
}
/// What a catalog record tells of `owes_swarm` without the metadata: a
/// transfer of its own that took payload. Only a seed slot rests on it; the
/// transfer runs only once its loaded state owes its swarm.
fn may_owe_swarm(record: &index::Record) -> bool {
    !record.cross_seed && record.control.downloaded_bytes > 0
}
/// Whether a transfer may run: the admission gate, the requests' word, lets
/// it, or it owes its swarm whatever they say.
fn admit(admission: Option<&AdmissionGate>, id: &str, job: &Job) -> bool {
    owes_swarm(job) || admission.is_none_or(|gate| gate(id).unwrap_or(false))
}
/// Pauses a transfer on Mynou's behalf, apart from a pause by hand: a marker
/// keeps it paused across a restart. Its files and metadata stay.
fn pause_job(config: &DownloadConfig, id: &str, job: &mut Job) -> Result<()> {
    atomic_write(&config.state_dir.join(format!("{id}.paused")), b"paused\n")?;
    settle_seed_clock(job);
    job.paused = true;
    job.cancel.store(true, Ordering::Release);
    job.status.message = "Download paused".into();
    persist_control(config, job)
}
fn persist_index(job: &Job) -> Result<()> {
    if let Some(index) = &job.index {
        let result = index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned".to_owned())
            .and_then(|mut catalog| catalog.save(job));
        if let Err(error) = result {
            job.persistence_failed.store(true, Ordering::Release);
            job.cancel.store(true, Ordering::Release);
            return Err(error);
        }
        job.persistence_failed.store(false, Ordering::Release);
    }
    Ok(())
}

/// Forgets a removed transfer: its index record first, so an interruption
/// leaves at worst unreferenced state files, then that state and, when asked,
/// the folder of its own it downloaded into. Each step tolerates a previous
/// partial run.
fn forget(
    config: &DownloadConfig,
    index: &Mutex<index::TransferIndex>,
    id: &str,
    delete_files: bool,
) -> Result<()> {
    index
        .lock()
        .map_err(|_| "Native transfer index lock is poisoned")?
        .remove(id)?;
    let absent = |result: std::io::Result<()>| {
        result.or_else(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(error),
        })
    };
    for suffix in [
        "control", "torrent", "source", "paused", "seed", "folder", "check", "hold", "seedonly",
        "announce", "made",
    ] {
        absent(fs::remove_file(
            config.state_dir.join(format!("{id}.{suffix}")),
        ))
        .map_err(|_| "Could not remove the transfer state")?;
    }
    crate::store::sync_directory(&config.state_dir)
        .map_err(|_| "Could not synchronize the transfer state")?;
    if delete_files {
        absent(fs::remove_dir_all(config.data_dir.join(id)))
            .map_err(|_| "Could not delete the downloaded files")?;
    }
    Ok(())
}

fn persist_control(config: &DownloadConfig, job: &mut Job) -> Result<()> {
    schedule::save(config, job);
    let control = snapshot_control(job);
    let encoded = control.encode()?;
    if encoded != job.saved_control {
        // The catalog checkpoint durably owns counters. The sidecar remains
        // the write-before-publication fence for commands and stricter seed
        // limits; copying historical counters there too doubled each save.
        let command_changed =
            TorrentControl::decode(&job.saved_control).map_or(true, |mut saved| {
                saved.downloaded_bytes = control.downloaded_bytes;
                saved.uploaded_bytes = control.uploaded_bytes;
                saved.seed_elapsed_secs = control.seed_elapsed_secs;
                saved != control
            });
        if job.index.is_none() || command_changed {
            atomic_write(
                &config.state_dir.join(format!("{}.control", job.status.id)),
                &encoded,
            )?;
        }
        job.saved_control = encoded;
    }
    job.control = control;
    persist_index(job)
}
fn commit_control(config: &DownloadConfig, job: &mut Job, control: TorrentControl) -> Result<()> {
    let encoded = control.encode()?;
    atomic_write(
        &config.state_dir.join(format!("{}.control", job.status.id)),
        &encoded,
    )?;
    job.control = control;
    job.saved_control = encoded;
    if let Some(meta) = &job.meta {
        job.piece_order = Arc::new(piece_order(meta, &job.control.file_priorities));
    }
    job.download_gate.set_limit(
        job.control
            .policy
            .as_ref()
            .map_or(0, |policy| policy.download_limit_bps),
    )?;
    job.upload_gate.set_limit(
        job.control
            .policy
            .as_ref()
            .map_or(0, |policy| policy.upload_limit_bps),
    )?;
    persist_index(job)
}
fn restore_controls(config: &DownloadConfig, jobs: &mut BTreeMap<String, Job>) -> Result<()> {
    for (id, job) in jobs.iter_mut() {
        let path = config.state_dir.join(format!("{id}.control"));
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                private_state_file(&metadata)?;
                if metadata.len() > 4 * 1024 * 1024 + 44 {
                    return Err("Invalid native transfer control file".into());
                }
                let mut encoded = Vec::new();
                crate::store::open_inspected(&path, &metadata)
                    .and_then(|file| {
                        file.take(4 * 1024 * 1024 + 45)
                            .read_to_end(&mut encoded)
                            .map_err(|error| error.to_string())
                    })
                    .map_err(|_| "Could not read native transfer controls")?;
                let control = TorrentControl::decode(&encoded)?;
                if control.id != *id {
                    return Err("Native transfer control identity or queue order mismatch".into());
                }
                job.control = control;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                job.control.queue_order = 0;
            }
            Err(_) => return Err("Could not inspect native transfer controls".into()),
        }
    }
    for job in jobs.values_mut() {
        if let Some(meta) = &job.meta {
            if job
                .control
                .file_priorities
                .keys()
                .any(|index| meta.files.get(*index).is_none_or(|file| file.padding))
            {
                return Err("Invalid persisted torrent file priority".into());
            }
            job.piece_order = Arc::new(piece_order(meta, &job.control.file_priorities));
        } else if !job.control.file_priorities.is_empty() {
            return Err("File priorities require authenticated torrent metadata".into());
        }
        job.counters
            .downloaded
            .store(job.control.downloaded_bytes, Ordering::Relaxed);
        job.counters
            .uploaded
            .store(job.control.uploaded_bytes, Ordering::Relaxed);
        job.download_gate.set_limit(
            job.control
                .policy
                .as_ref()
                .map_or(0, |policy| policy.download_limit_bps),
        )?;
        job.upload_gate.set_limit(
            job.control
                .policy
                .as_ref()
                .map_or(0, |policy| policy.upload_limit_bps),
        )?;
    }
    Ok(())
}

fn expand_selection(config: &DownloadConfig, job: &mut Job, added: &FileSelection) -> Result<()> {
    let merged = job
        .control
        .file_selection
        .merge(added, job.meta.as_deref())?;
    if merged == job.control.file_selection {
        return Ok(());
    }
    let mut control = snapshot_control(job);
    control.file_selection = merged;
    commit_control(config, job, control)?;
    if !job.status.ready {
        job.cancel.store(true, Ordering::Release);
        job.cancel = Arc::new(AtomicBool::new(job.paused || job.control.user_paused));
        job.failed = false;
        job.status.selected_ready = false;
        job.status.progress = 0.0;
        job.status.message = "File selection expanded; verification queued".into();
    }
    Ok(())
}
fn seed_budget(job: &Job, defaults: &TransferPolicy) -> Option<u64> {
    let ratio = job
        .control
        .policy
        .as_ref()
        .unwrap_or(defaults)
        .seed_ratio_milli?;
    let total: u128 = job
        .meta
        .as_ref()?
        .files
        .iter()
        .filter(|file| !file.padding)
        .map(|file| u128::from(file.length))
        .sum();
    Some((total.saturating_mul(u128::from(ratio)).div_ceil(1000)).min(u128::from(u64::MAX)) as u64)
}
fn limit_seed(job: &mut Job) {
    settle_seed_clock(job);
    job.control.seed_limited = true;
    job.cancel.store(true, Ordering::Release);
    job.status.message = "Download verified; seeding policy reached".into();
}
fn apply_seed_limits(job: &mut Job, config: &DownloadConfig, defaults: &TransferPolicy) {
    if !job.status.ready
        || job.seed_queued
        || job.retiring
        || job.needs_rehash
        || !config.seed
        || job.paused
        || job.control.user_paused
        || job.control.seed_limited
        || job.failed
        || job.cancel.load(Ordering::Acquire)
    {
        if job.seed_clock.is_some() {
            settle_seed_clock(job);
        }
        if job.status.ready && job.control.seed_limited {
            limit_seed(job);
        }
        return;
    }
    if job.seed_clock.is_none() {
        job.seed_clock = Some((Instant::now(), job.control.seed_elapsed_secs));
    }
    let control = snapshot_control(job);
    let policy = control.policy.as_ref().unwrap_or(defaults);
    if policy
        .seed_time_secs
        .is_some_and(|limit| control.seed_elapsed_secs >= limit)
        || seed_budget(job, defaults).is_some_and(|limit| control.uploaded_bytes >= limit)
    {
        limit_seed(job);
    }
}

fn transfer_state(job: &Job) -> &'static str {
    if job.paused || job.control.user_paused {
        "paused"
    } else if job.failed {
        "failed"
    } else if job.status.ready && job.control.seed_limited {
        "seed_limited"
    } else if job.seed_queued {
        "queued_seed"
    } else if job.status.ready {
        "ready"
    } else if job.status.selected_ready {
        "selected_ready"
    } else if job.running
        && (job.check.checking
            || job
                .cross_seed
                .as_ref()
                .is_some_and(|reuse| !reuse.fetching()))
    {
        "verifying"
    } else if job.check.held {
        "paused"
    } else if job.running {
        "downloading"
    } else {
        "queued"
    }
}

/// The scheme, host and port of a tracker: its path and query often carry
/// a private passkey, which never leaves the service.
fn tracker_host(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = crate::integrations::report_text(host, 255);
    if scheme.is_empty() {
        host
    } else {
        format!("{}://{host}", scheme.to_ascii_lowercase())
    }
}

/// What one transfer's detail page adds to its list entry: identity, pieces,
/// trackers and the peers of a running download.
fn transfer_details(job: &Job, config: &DownloadConfig, value: &mut crate::json::Value) {
    use crate::json::Value as Json;
    let hashes: Vec<_> = job
        .source
        .v1
        .iter()
        .map(|hash| Json::String(hex(hash)))
        .chain(job.source.v2.iter().map(|hash| Json::String(hex(hash))))
        .collect();
    value.insert("info_hashes", Json::Array(hashes));
    if let Some(meta) = &job.meta {
        let name = meta
            .files
            .iter()
            .find(|file| !file.padding)
            .and_then(|file| file.path.components().next())
            .map(|part| part.as_os_str().to_string_lossy().into_owned());
        value.insert("name", name.map_or(Json::Null, Json::String));
        value.insert("total_bytes", meta.total.to_string());
        value.insert("piece_count", meta.count().to_string());
        value.insert("piece_bytes", meta.piece_length.to_string());
        value.insert("private", meta.private);
    }
    let private = job.meta.as_ref().is_some_and(|meta| meta.private);
    value.insert("dht", config.dht && !private);
    value.insert("pex", config.pex && !private);
    let now = Instant::now();
    let trackers = job
        .source
        .trackers
        .iter()
        .take(64)
        .map(|url| {
            let mut tracker = Json::object();
            tracker.insert("host", tracker_host(url));
            let state = job.announcements.get(url);
            let status = match state {
                Some(state) if state.in_flight => "announcing",
                Some(state) if state.last_error.is_some() => "error",
                Some(state) if state.last_at != 0 => "working",
                _ => "waiting",
            };
            tracker.insert("status", status);
            if let Some(state) = state {
                let optional =
                    |count: Option<u64>| count.map_or(Json::Null, |n| n.to_string().into());
                tracker.insert("seeders", optional(state.seeders));
                tracker.insert("leechers", optional(state.leechers));
                tracker.insert("peers", state.peers.to_string());
                tracker.insert(
                    "last_at",
                    if state.last_at == 0 {
                        Json::Null
                    } else {
                        state.last_at.to_string().into()
                    },
                );
                tracker.insert(
                    "next_in_secs",
                    state
                        .next
                        .saturating_duration_since(now)
                        .as_secs()
                        .to_string(),
                );
                tracker.insert(
                    "error",
                    state.last_error.clone().map_or(Json::Null, Json::String),
                );
                tracker.insert(
                    "warning",
                    state.last_warning.clone().map_or(Json::Null, Json::String),
                );
            }
            tracker
        })
        .collect();
    value.insert("trackers", Json::Array(trackers));
    let peers = if job.running {
        job.live_peers.as_slice()
    } else {
        &[]
    };
    value.insert(
        "known_peers",
        (if job.running { job.known_peers } else { 0 }).to_string(),
    );
    value.insert(
        "peers",
        Json::Array(
            peers
                .iter()
                .map(|peer| {
                    let mut entry = Json::object();
                    entry.insert("address", peer.address.to_string());
                    entry.insert("connected", peer.connected);
                    entry.insert("progress", peer.progress.map_or(Json::Null, Json::Number));
                    entry.insert("downloading", peer.downloading);
                    entry.insert("received_bytes", peer.received_bytes.to_string());
                    entry
                })
                .collect(),
        ),
    );
    value.insert(
        "seeding_peers",
        Json::Array(
            job.seeding_peers
                .values()
                .map(|peer| {
                    let mut entry = Json::object();
                    entry.insert("address", peer.address.to_string());
                    entry.insert("progress", peer.progress.map_or(Json::Null, Json::Number));
                    entry.insert("interested", peer.interested);
                    entry.insert(
                        "uploading",
                        peer.last_sent
                            .is_some_and(|at| at.elapsed() < Duration::from_secs(3)),
                    );
                    entry.insert("sent_bytes", peer.sent_bytes.to_string());
                    entry
                })
                .collect(),
        ),
    );
}

/// Whether the files chosen for `job` include `path`.
fn file_selected(job: &Job, path: &Path) -> bool {
    match &job.control.file_selection {
        FileSelection::All => true,
        FileSelection::Paths(paths) => paths.contains(path.to_string_lossy().as_ref()),
    }
}

/// What is still coming in across the resident transfers, not only one page:
/// how many are queued or downloading, and how many selected bytes they still
/// lack. A cross-seed only checks files already here, so it counts in neither.
/// Every running transfer is resident; a queued one leaves memory only when the
/// working set is full, and then is missing here until it is loaded again.
fn incoming(jobs: &BTreeMap<String, Job>) -> (usize, u64) {
    let mut active = 0;
    let mut left = 0u64;
    for job in jobs.values() {
        if job.cross_seed.is_some() || job.failed || job.status.ready {
            continue;
        }
        if matches!(transfer_state(job), "queued" | "downloading") {
            active += 1;
        }
        // A running transfer counts exactly; before its first run, verified
        // bytes of unselected files may make this an underestimate.
        let missing = match job.counters.selected_left.load(Ordering::Relaxed) {
            UNKNOWN_LEFT => {
                let selected: u64 = job.meta.as_ref().map_or(0, |meta| {
                    meta.files
                        .iter()
                        .filter(|file| !file.padding && file_selected(job, &file.path))
                        .map(|file| file.length)
                        .sum()
                });
                selected.saturating_sub(job.counters.verified.load(Ordering::Relaxed))
            }
            known => known,
        };
        left = left.saturating_add(missing);
    }
    (active, left)
}

fn transfer_value(
    job: &Job,
    queue_position: usize,
    defaults: &TransferPolicy,
    config: &DownloadConfig,
    seed_queue: &queue::SeedQueue,
) -> crate::json::Value {
    use crate::json::Value as Json;
    let mut value = snapshot_control(job).to_json();
    value.insert("ready", job.status.ready);
    value.insert("seed_only", job.cross_seed.is_some());
    value.insert(
        "cross_seed_source_id",
        job.cross_seed
            .as_ref()
            .map_or(Json::Null, |reuse| Json::String(reuse.source_id.clone())),
    );
    value.insert("selected_ready", job.status.selected_ready);
    value.insert("running", job.running);
    value.insert(
        "paused",
        job.paused || job.control.user_paused || job.check.held,
    );
    value.insert(
        "folder",
        job.check.folder.as_ref().map_or(Json::Null, |folder| {
            Json::String(folder.to_string_lossy().into_owned())
        }),
    );
    let seed_queued = seed_queue.waiting(config.seed, job);
    value.insert("seed_queued", seed_queued);
    value.insert(
        "status",
        if seed_queued
            && !job.paused
            && !job.control.user_paused
            && !job.failed
            && !job.control.seed_limited
        {
            "queued_seed"
        } else {
            transfer_state(job)
        },
    );
    value.insert("download_queue_limit", config.max_active.to_string());
    value.insert("seed_queue_limit", config.max_seeding.to_string());
    value.insert(
        "download_execution_slots",
        // Zero: no limit, as in the settings.
        config.max_active.to_string(),
    );
    value.insert("failed", job.failed);
    // Whether it finishes and seeds even once no request owns it.
    value.insert("owes_seeding", owes_swarm(job));
    value.insert("queue_position", Json::Number(queue_position as f64));
    value.insert("progress", Json::Number(job.status.progress));
    value.insert(
        "message",
        if seed_queued
            && !job.paused
            && !job.control.user_paused
            && !job.failed
            && !job.control.seed_limited
        {
            "Waiting for a seed queue slot".into()
        } else {
            job.status.message.clone()
        },
    );
    value.insert(
        "verified_bytes",
        job.counters.verified.load(Ordering::Relaxed).to_string(),
    );
    let mut effective = job.control.policy.as_ref().unwrap_or(defaults).clone();
    let capped = |global: u64, local: u64| match (global, local) {
        (0, value) | (value, 0) => value,
        (global, local) => global.min(local),
    };
    effective.download_limit_bps =
        capped(defaults.download_limit_bps, effective.download_limit_bps);
    effective.upload_limit_bps = capped(defaults.upload_limit_bps, effective.upload_limit_bps);
    value.insert("effective_policy", effective.to_json());
    let available: BTreeSet<_> = job.status.available_files.iter().collect();
    let base = job_base(config, job);
    value.insert(
        "files",
        Json::Array(job.meta.as_ref().map_or_else(Vec::new, |meta| {
            meta.files
                .iter()
                .enumerate()
                .filter(|(_, file)| !file.padding)
                .map(|(index, file)| {
                    let mut value = Json::object();
                    value.insert("index", Json::Number(index as f64));
                    value.insert("path", file.path.to_string_lossy().into_owned());
                    value.insert("size_bytes", file.length.to_string());
                    value.insert("selected", file_selected(job, &file.path));
                    value.insert(
                        "verified",
                        job.status.ready || available.contains(&base.join(&file.path)),
                    );
                    value.insert(
                        "priority",
                        job.control
                            .file_priorities
                            .get(&index)
                            .copied()
                            .unwrap_or_default()
                            .to_json(),
                    );
                    value
                })
                .collect()
        })),
    );
    value
}

// A single authenticated transfer and, for cross-seeds, its original metadata.
// This deliberately never enumerates the state directory.
/// Test support: records transfer `id`, whose state files were written by
/// hand, in a stopped client's index as if it had been added. Mynou never
/// calls it; the index alone decides which transfers exist.
#[doc(hidden)]
pub fn index_handmade_transfer(config: &DownloadConfig, id: &str) -> Result<()> {
    let mut job = load_job(config, id)?;
    let mut index = index::TransferIndex::open(&mut config.clone())?;
    if job.control.queue_order == 0 {
        job.control.queue_order = index.next_order()?;
    }
    index.save(&job)
}

fn load_job(config: &DownloadConfig, id: &str) -> Result<Job> {
    let _call = storage::enter(Root::State);
    if ![40, 64].contains(&id.len())
        || !id.bytes().all(|b| b.is_ascii_hexdigit())
        || id != id.to_ascii_lowercase()
    {
        return Err("Invalid native transfer identity".into());
    }
    let mut map = BTreeMap::new();
    if config
        .state_dir
        .join(format!("{id}.seed"))
        .try_exists()
        .map_err(|_| "Could not inspect seed state")?
    {
        let job = cross_seed::load(config, id)?;
        map.insert(id.to_owned(), job);
    } else if config
        .state_dir
        .join(format!("{id}.torrent"))
        .try_exists()
        .map_err(|_| "Could not inspect transfer metadata")?
    {
        let meta_path = config.state_dir.join(format!("{id}.torrent"));
        let meta_metadata =
            fs::symlink_metadata(&meta_path).map_err(|_| "Persisted metadata is inaccessible")?;
        private_state_file(&meta_metadata)?;
        let file = crate::store::open_inspected(&meta_path, &meta_metadata)
            .map_err(|_| "Could not read persisted metadata")?;
        let mut encoded = Vec::new();
        file.take((MAX_META + 1) as u64)
            .read_to_end(&mut encoded)
            .map_err(|_| "Could not read persisted metadata")?;
        let meta = Meta::parse(&encoded)?;
        if ![meta.v1.map(|h| hex(&h)), meta.v2.map(|h| hex(&h))]
            .into_iter()
            .flatten()
            .any(|h| h == id)
        {
            return Err("BitTorrent state hash mismatch".into());
        }
        let original_path = config.state_dir.join(format!("{id}.source"));
        let original_metadata = match fs::symlink_metadata(&original_path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err("Persisted source is inaccessible".into()),
        };
        let original = if let Some(m) = original_metadata {
            private_state_file(&m)?;
            let mut value = String::new();
            crate::store::open_inspected(&original_path, &m)
                .and_then(|f| {
                    f.take(64 * 1024 + 1)
                        .read_to_string(&mut value)
                        .map_err(|error| error.to_string())
                })
                .map_err(|_| "Could not read persisted source")?;
            if value.len() > 64 * 1024 {
                return Err("Persisted source is too large".into());
            }
            value
        } else {
            config
                .state_dir
                .join(format!("{id}.torrent"))
                .to_string_lossy()
                .into_owned()
        };
        let mut source = if original.starts_with("magnet:?") {
            Source::parse_magnet_with_deadline(&original, None)?
        } else {
            Source {
                original: original.clone(),
                v1: meta.v1,
                v2: meta.v2,
                trackers: meta.trackers.clone(),
                peers: Vec::new(),
                meta: None,
            }
        };
        if source.v1.is_some_and(|h| Some(h) != meta.v1)
            || source.v2.is_some_and(|h| Some(h) != meta.v2)
        {
            return Err("Persisted source and metadata are incompatible".into());
        }
        source.v1 = meta.v1;
        source.v2 = meta.v2;
        let folder = check::load_folder(config, id)?;
        let base = payload_base(config, id, folder.as_deref());
        let status = DownloadStatus {
            id: id.to_owned(),
            progress: 0.0,
            ready: false,
            selected_ready: false,
            available_files: Vec::new(),
            files: meta
                .files
                .iter()
                .filter(|f| !f.padding)
                .map(|f| base.join(&f.path))
                .collect(),
            message: "Verifying persisted data".into(),
        };
        let hold = check::held(config, id)?;
        // Only a torrent added to a folder can be kept seeding only.
        let seed_only = folder.is_some() && check::seed_only(config, id)?;
        let check = check::State {
            folder,
            held: hold.is_some(),
            until_complete: hold == Some(true),
            seed_only,
            ..check::State::default()
        };
        map.insert(
            id.to_owned(),
            Job {
                index: None,
                persistence_failed: AtomicBool::new(false),
                retiring: false,
                removing: None,
                live_peers: Vec::new(),
                known_peers: 0,
                seeding_peers: BTreeMap::new(),
                inbound: None,
                admitted: true,
                needs_rehash: false,
                seed_queued: false,
                source,
                cross_seed: None,
                fresh: false,
                meta: Some(Arc::new(meta)),
                status,
                running: false,
                paused: persisted_pause(config, id)?,
                failed: false,
                cancel: Arc::new(AtomicBool::new(false)),
                peers: Vec::new(),
                tracker_peers: BTreeSet::new(),
                counters: Arc::new(TransferCounters::default()),
                announcements: BTreeMap::new(),
                announce_hash: None,
                dht_next: Instant::now(),
                dht_in_flight: false,
                control: TorrentControl::new(id.to_owned(), 1)?,
                piece_order: Arc::new(Vec::new()),
                download_gate: Arc::new(RateGate::default()),
                upload_gate: Arc::new(RateGate::default()),
                seed_clock: None,
                seed_partial: Duration::ZERO,
                upload_reserved: 0,
                saved_control: Vec::new(),
                kept_announces: schedule::Kept::default(),
                check,
            },
        );
    } else {
        let source_path = config.state_dir.join(format!("{id}.source"));
        let source_metadata =
            fs::symlink_metadata(&source_path).map_err(|_| "Persisted source is inaccessible")?;
        private_state_file(&source_metadata)?;
        let mut original = String::new();
        crate::store::open_inspected(&source_path, &source_metadata)
            .and_then(|f| {
                f.take(64 * 1024 + 1)
                    .read_to_string(&mut original)
                    .map_err(|error| error.to_string())
            })
            .map_err(|_| "Invalid persisted source")?;
        if !original.starts_with("magnet:?") {
            return Err("Missing persisted metadata for this source".into());
        }
        let source = Source::parse_magnet_with_deadline(&original, None)?;
        if source.id() != id {
            return Err("BitTorrent queue hash mismatch".into());
        }
        map.insert(
            id.to_owned(),
            Job {
                index: None,
                persistence_failed: AtomicBool::new(false),
                retiring: false,
                removing: None,
                live_peers: Vec::new(),
                known_peers: 0,
                seeding_peers: BTreeMap::new(),
                inbound: None,
                admitted: true,
                needs_rehash: false,
                seed_queued: false,
                meta: None,
                cross_seed: None,
                fresh: false,
                source,
                status: DownloadStatus {
                    id: id.to_owned(),
                    progress: 0.0,
                    ready: false,
                    selected_ready: false,
                    available_files: Vec::new(),
                    files: Vec::new(),
                    message: "Resuming metadata discovery".into(),
                },
                running: false,
                paused: persisted_pause(config, id)?,
                failed: false,
                cancel: Arc::new(AtomicBool::new(false)),
                peers: Vec::new(),
                tracker_peers: BTreeSet::new(),
                counters: Arc::new(TransferCounters::default()),
                announcements: BTreeMap::new(),
                announce_hash: None,
                dht_next: Instant::now(),
                dht_in_flight: false,
                control: TorrentControl::new(id.to_owned(), 1)?,
                piece_order: Arc::new(Vec::new()),
                download_gate: Arc::new(RateGate::default()),
                upload_gate: Arc::new(RateGate::default()),
                seed_clock: None,
                seed_partial: Duration::ZERO,
                upload_reserved: 0,
                saved_control: Vec::new(),
                kept_announces: schedule::Kept::default(),
                check: check::State::default(),
            },
        );
    }
    restore_controls(config, &mut map)?;
    let mut job = map.remove(id).ok_or("Missing native transfer state")?;
    job.kept_announces.records = schedule::load(config, id);
    if job.paused || job.control.user_paused {
        job.status.message = "Download paused".into();
    }
    Ok(job)
}

fn record_status(config: &DownloadConfig, record: &index::Record) -> Result<DownloadStatus> {
    let mut status = record.status.clone();
    if !record.current {
        status.ready = false;
        status.selected_ready = false;
        status.available_files.clear();
        status.progress = 0.0;
        if !record.failed {
            status.message = "Verification required after restart".into();
        }
    }
    if record.paused || record.control.user_paused || persisted_pause(config, &status.id)? {
        status.message = "Download paused".into();
    }
    Ok(status)
}
fn conservative_policy(
    left: Option<TransferPolicy>,
    right: Option<TransferPolicy>,
    defaults: &TransferPolicy,
) -> Option<TransferPolicy> {
    fn rate(a: u64, b: u64) -> u64 {
        match (a, b) {
            (0, v) | (v, 0) => v,
            _ => a.min(b),
        }
    }
    fn optional<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
        match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    if left == right {
        return left;
    }
    let a = left.as_ref().unwrap_or(defaults);
    let b = right.as_ref().unwrap_or(defaults);
    Some(TransferPolicy {
        download_limit_bps: rate(a.download_limit_bps, b.download_limit_bps),
        upload_limit_bps: rate(a.upload_limit_bps, b.upload_limit_bps),
        seed_ratio_milli: optional(a.seed_ratio_milli, b.seed_ratio_milli),
        seed_time_secs: optional(a.seed_time_secs, b.seed_time_secs),
    })
}
fn indexed_job(
    config: &DownloadConfig,
    index: &Arc<Mutex<index::TransferIndex>>,
    id: &str,
    defaults: &TransferPolicy,
) -> Result<Job> {
    let record = index
        .lock()
        .map_err(|_| "Native transfer index lock is poisoned")?
        .get(id)?
        .ok_or("Unknown download")?;
    let mut job = load_job(config, id)?;
    let status = record_status(config, &record)?;
    let needs_rehash = record.status.ready || record.status.selected_ready;
    let disk_control = job.control;
    job.control = record.control;
    // Offline pauses and a stricter control write interrupted before catalog
    // publication remain safety fences, even when the catalog is older.
    job.control.user_paused |= disk_control.user_paused;
    job.control.seed_limited |= disk_control.seed_limited;
    job.control.downloaded_bytes = job
        .control
        .downloaded_bytes
        .max(disk_control.downloaded_bytes);
    job.control.uploaded_bytes = job.control.uploaded_bytes.max(disk_control.uploaded_bytes);
    job.control.seed_elapsed_secs = job
        .control
        .seed_elapsed_secs
        .max(disk_control.seed_elapsed_secs);
    job.control.policy = conservative_policy(job.control.policy, disk_control.policy, defaults);
    job.status = status;
    job.needs_rehash = needs_rehash;
    job.paused |= record.paused;
    job.failed = record.failed;
    check::restore(config, &mut job, &record.status);
    job.counters
        .downloaded
        .store(job.control.downloaded_bytes, Ordering::Relaxed);
    job.counters
        .uploaded
        .store(job.control.uploaded_bytes, Ordering::Relaxed);
    job.saved_control = job.control.encode()?;
    job.index = Some(index.clone());
    job.admitted = false;
    if let Some(meta) = &job.meta {
        job.piece_order = Arc::new(piece_order(meta, &job.control.file_priorities));
    }
    job.download_gate.set_limit(
        job.control
            .policy
            .as_ref()
            .map_or(0, |p| p.download_limit_bps),
    )?;
    job.upload_gate.set_limit(
        job.control
            .policy
            .as_ref()
            .map_or(0, |p| p.upload_limit_bps),
    )?;
    Ok(job)
}
/// A transfer kept loaded whatever the working set holds: with no seed queue
/// limit, every complete transfer seeds at once, as in a client that does not
/// queue torrents.
fn pinned(config: &DownloadConfig, job: &Job) -> bool {
    config.seed
        && config.max_seeding == 0
        && job.status.ready
        && !job.needs_rehash
        && !job.paused
        && !job.control.user_paused
        && !job.control.seed_limited
        && !job.failed
        && !job.retiring
        && !job.check.held
        && job.removing.is_none()
}
/// The loaded transfers that count against the working set: all but the
/// pinned seeds.
fn working(config: &DownloadConfig, jobs: &BTreeMap<String, Job>) -> usize {
    jobs.values().filter(|job| !pinned(config, job)).count()
}
/// Whether bytes moved since the transfer's counters were last saved.
fn moved(job: &Job) -> bool {
    job.counters.uploaded.load(Ordering::Relaxed) != job.control.uploaded_bytes
        || job.counters.downloaded.load(Ordering::Relaxed) != job.control.downloaded_bytes
}
fn trim_jobs(
    config: &DownloadConfig,
    jobs: &mut BTreeMap<String, Job>,
    ceiling: usize,
) -> Result<()> {
    let loaded = working(config, jobs);
    if loaded <= ceiling {
        return Ok(());
    }
    let mut candidates: Vec<_> = jobs
        .iter()
        .filter(|(_, j)| {
            // A transfer being removed stays resident until the manager forgets it.
            !pinned(config, j)
                && j.removing.is_none()
                && !j.running
                && j.cross_seed
                    .as_ref()
                    .is_none_or(|reuse| Arc::strong_count(&reuse.activity) == 1)
                && j.upload_reserved == 0
                && !j.dht_in_flight
                && j.announcements.values().all(|a| !a.in_flight)
                && Arc::strong_count(&j.cancel) == 1
        })
        .collect();
    candidates.sort_by(|(aid, a), (bid, b)| {
        let rank = |job: &Job| {
            if !job.admitted || job.paused || job.control.user_paused || job.failed {
                0
            } else if job.status.ready || job.status.selected_ready {
                1
            } else {
                2
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.control.priority.cmp(&b.control.priority))
            .then_with(|| b.control.queue_order.cmp(&a.control.queue_order))
            .then_with(|| aid.cmp(bid))
    });
    let ids: Vec<_> = candidates
        .into_iter()
        .take(loaded - ceiling)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        let job = jobs.get_mut(&id).ok_or("Missing resident transfer")?;
        settle_seed_clock(job);
        if job
            .announcements
            .values()
            .any(|state| state.started && !state.stopped)
        {
            job.retiring = true;
            job.cancel.store(true, Ordering::Release);
            continue;
        }
        persist_control(config, job)?;
        job.cancel.store(true, Ordering::Release);
        jobs.remove(&id);
    }
    Ok(())
}

/// Refuses a default policy or client identities a client would refuse.
pub fn check_settings(policy: &TransferPolicy, identities: &[ClientIdentity]) -> Result<()> {
    policy.validate()?;
    ClientIdentity::validate_all(identities)
}

impl Client {
    pub fn open(config: DownloadConfig) -> Result<Self> {
        Self::open_with_policy(config, TransferPolicy::default())
    }
    /// An explicitly unprotected client on the ordinary network.
    pub fn open_with_policy(config: DownloadConfig, policy: TransferPolicy) -> Result<Self> {
        Self::open_internal(
            config,
            policy,
            None,
            transport::direct(),
            ClientMode::default(),
        )
    }
    pub fn open_with_policy_and_admission(
        config: DownloadConfig,
        policy: TransferPolicy,
        admission: AdmissionGate,
        network: Arc<dyn transport::Network>,
    ) -> Result<Self> {
        Self::open_with_mode(config, policy, admission, network, ClientMode::default())
    }
    /// A client that downloads, or only seeds and checks files, as `mode` says.
    pub fn open_with_mode(
        config: DownloadConfig,
        policy: TransferPolicy,
        admission: AdmissionGate,
        network: Arc<dyn transport::Network>,
        mode: ClientMode,
    ) -> Result<Self> {
        Self::open_internal(config, policy, Some(admission), network, mode)
    }
    fn open_internal(
        mut config: DownloadConfig,
        policy: TransferPolicy,
        admission: Option<AdmissionGate>,
        network: Arc<dyn transport::Network>,
        mode: ClientMode,
    ) -> Result<Self> {
        policy.validate()?;
        ClientIdentity::validate_all(&mode.identities)?;
        let download = Arc::new(RateGate::new(policy.download_limit_bps)?);
        let upload = Arc::new(RateGate::new(policy.upload_limit_bps)?);
        // A folder that does not answer holds the opening here: status
        // tells, as it does for every file system call on these folders.
        storage::during(Root::State, || mkdir_private(&config.state_dir))?;
        storage::during(Root::Downloads, || mkdir_private(&config.data_dir))?;
        let listener = network.listen(SocketAddr::from(([0, 0, 0, 0], config.listen_port)))?;
        config.listen_port = listener.port();
        let index = storage::during(Root::State, || index::TransferIndex::open(&mut config))?;
        let index = Arc::new(Mutex::new(index));
        let map = BTreeMap::new();
        let jobs = Arc::new(Mutex::new(map));
        let stop = Arc::new(AtomicBool::new(false));
        let random = peer_random(&config.state_dir)?;
        // The same port over UDP, for uTP and the DHT node. Best effort:
        // without it peers use TCP only and lookups stay read-only.
        let hub = network
            .bind_datagram(config.listen_port)
            .ok()
            .and_then(|socket| {
                utp::Hub::start(network.clone(), socket, config.dht, stop.clone()).ok()
            });
        let (network, listener): (
            Arc<dyn transport::Network>,
            Box<dyn transport::NetworkListener>,
        ) = match &hub {
            Some(hub) => (
                Arc::new(utp::WithUtp {
                    inner: network,
                    hub: hub.clone(),
                }),
                Box::new(utp::Listener {
                    tcp: listener,
                    hub: hub.clone(),
                }),
            ),
            None => (network, listener),
        };
        let tuning = tuning::Tuning::new(&config, policy, &mode);
        let policy = Arc::new(PolicyRuntime {
            seed_queue: queue::SeedQueue::new(config.max_seeding),
            download,
            upload,
            network,
            identities: identity::Identities::new(&mode.identities, &random),
            mode,
            tuning,
        });
        let manager = {
            let admission = admission.clone();
            let jobs = jobs.clone();
            let index = index.clone();
            let stop = stop.clone();
            let cfg = config.clone();
            {
                let policy = policy.clone();
                thread::spawn(move || manager_loop(cfg, jobs, stop, policy, index, admission))
            }
        };
        let listener = {
            let admission = admission.clone();
            let jobs = jobs.clone();
            let index = index.clone();
            let stop = stop.clone();
            let cfg = config.clone();
            {
                let policy = policy.clone();
                thread::spawn(move || {
                    listen_loop(listener, cfg, jobs, stop, policy, (index, admission))
                })
            }
        };
        Ok(Self {
            admission,
            config,
            index,
            jobs,
            stop,
            manager: Some(manager),
            listener: Some(listener),
            hub,
            policy,
            rows: Box::new(Mutex::new(rows::Cache::default())),
        })
    }
    pub fn ensure(&self, source: &str) -> Result<DownloadStatus> {
        self.ensure_selection(Given::Link(source), FileSelection::All, None, None)
    }

    /// Record exact paths before metadata discovery can schedule any payload.
    pub fn ensure_files(&self, source: &str, paths: &[String]) -> Result<DownloadStatus> {
        self.ensure_selection(
            Given::Link(source),
            FileSelection::paths(paths)?,
            None,
            None,
        )
    }

    /// Reject a changed metadata URL before publishing a queue-visible transfer.
    pub fn ensure_bound_files(
        &self,
        source: &str,
        paths: &[String],
        expected: &str,
    ) -> Result<DownloadStatus> {
        self.ensure_selection(
            Given::Link(source),
            FileSelection::paths(paths)?,
            Some(expected),
            None,
        )
    }

    /// Seed overrides use the same persisted control policy as API edits. Only
    /// initialize a new transfer; an existing transfer retains its user's policy.
    pub(crate) fn ensure_acquisition(
        &self,
        source: &str,
        paths: Option<&[String]>,
        expected: Option<&str>,
        policy: Option<TransferPolicy>,
    ) -> Result<DownloadStatus> {
        self.ensure_selection(
            Given::Link(source),
            paths.map_or(Ok(FileSelection::All), FileSelection::paths)?,
            expected,
            policy,
        )
    }

    /// Adds a request's torrent from its metainfo, already downloaded, as
    /// [`Client::ensure_acquisition`] adds one from a link: through the
    /// indexer that published the link, as that indexer's other requests
    /// go. The transfer keeps no link: it is restored from its metainfo, as
    /// a torrent added to a folder is.
    pub(crate) fn ensure_acquisition_metainfo(
        &self,
        metainfo: &[u8],
        paths: Option<&[String]>,
        expected: Option<&str>,
        policy: Option<TransferPolicy>,
    ) -> Result<DownloadStatus> {
        self.ensure_selection(
            Given::Metainfo(metainfo),
            paths.map_or(Ok(FileSelection::All), FileSelection::paths)?,
            expected,
            policy,
        )
    }

    pub fn require_bound_files(
        &self,
        id: &str,
        paths: &[String],
        expected: &str,
    ) -> Result<DownloadStatus> {
        {
            let mut jobs = self
                .jobs
                .lock()
                .map_err(|_| "BitTorrent state lock is poisoned")?;
            self.load(&mut jobs, id)?;
            let job = jobs.get(id).ok_or("Unknown download")?;
            if !job.source.matches_identity(expected) {
                return Err("Torrent identity differs from the accepted pack metadata".into());
            }
        }
        self.require_files(id, paths)
    }

    fn ensure_selection(
        &self,
        given: Given<'_>,
        selection: FileSelection,
        expected: Option<&str>,
        initial_policy: Option<TransferPolicy>,
    ) -> Result<DownloadStatus> {
        if let Some(policy) = &initial_policy {
            policy.validate()?;
        }
        if !self.policy.mode.fetch {
            return Err("Native downloads are disabled".into());
        }
        self.policy.network.publication()?;
        let mut source = match given {
            Given::Link(source) => Source::parse(&*self.policy.network, source)?,
            Given::Metainfo(metainfo) => Source::from_metainfo(metainfo, &self.config.state_dir)?,
        };
        let _publication = self.policy.network.publication()?;
        if expected.is_some_and(|hash| !source.matches_identity(hash)) {
            return Err("Torrent identity differs from the accepted pack metadata".into());
        }
        if let Some(meta) = &source.meta {
            selection.validate_metadata(meta)?;
        }
        let id = source.id();
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        if let Some(hash) = source.v2 {
            let wire: [u8; 20] = hash[..20]
                .try_into()
                .map_err(|_| "Invalid v2 wire identity")?;
            let wire_owner = self
                .index
                .lock()
                .map_err(|_| "Native transfer index lock is poisoned")?
                .wire_alias(wire)?;
            if let Some(owner) = wire_owner {
                let seed_only = self
                    .index
                    .lock()
                    .map_err(|_| "Native transfer index lock is poisoned")?
                    .get(&owner)?
                    .is_some_and(|r| r.cross_seed);
                if seed_only {
                    return Err(
                        "Seed-only cross-seed wire identity cannot be used for acquisition".into(),
                    );
                }
            }
        }
        let existing = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .alias(source.v1, source.v2)?;
        if let Some(existing) = existing {
            self.load(&mut jobs, &existing)?;
        }
        if jobs.values().any(|job| {
            job.cross_seed.is_some()
                && source.v2.is_some_and(|hash| {
                    job.source.v1.is_some_and(|identity| hash[..20] == identity)
                })
        }) {
            return Err("Seed-only cross-seed wire identity cannot be used for acquisition".into());
        }
        if let Some(job) = jobs.values_mut().find(|job| {
            source.v1.is_some_and(|h| job.source.v1 == Some(h))
                || source.v2.is_some_and(|h| job.source.v2 == Some(h))
        }) {
            if job.cross_seed.is_some() {
                return Err("Seed-only cross-seed identity cannot be used for acquisition".into());
            }
            if job.check.folder.is_some() {
                return Err("A torrent added to a folder cannot serve a request".into());
            }
            if (source.v1.is_some() && job.source.v1.is_none())
                || (source.v2.is_some() && job.source.v2.is_none())
            {
                return Err("Additional torrent alias has not been verified".into());
            }
            if source
                .v1
                .is_some_and(|h| job.source.v1.is_some_and(|v| v != h))
                || source
                    .v2
                    .is_some_and(|h| job.source.v2.is_some_and(|v| v != h))
            {
                return Err("Incompatible torrent hash alias".into());
            }
            expand_selection(&self.config, job, &selection)?;
            if !job.control.user_paused {
                resume_job(&self.config, job)?;
            }
            persist_index(job)?;
            return Ok(job.status.clone());
        }
        let tuned = self.tuned();
        trim_jobs(&tuned, &mut jobs, tuned.resident(31))?;
        if working(&tuned, &jobs) >= tuned.resident(64) {
            return Err("Native transfer working set is busy; retry later".into());
        }
        let status = DownloadStatus {
            id: id.clone(),
            progress: 0.0,
            ready: false,
            selected_ready: false,
            available_files: Vec::new(),
            files: source
                .meta
                .as_ref()
                .map(|m| {
                    m.files
                        .iter()
                        .filter(|f| !f.padding)
                        .map(|f| self.config.data_dir.join(&id).join(&f.path))
                        .collect()
                })
                .unwrap_or_default(),
            message: "Download queued".into(),
        };
        let metadata = source.meta.take().map(Arc::new);
        let order = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .next_order()?;
        let mut control = TorrentControl::new(id.clone(), order)?;
        control.file_selection = selection;
        control.policy = initial_policy;
        // A queue-visible source/metadata file must never survive a crash
        // without the selection that prevents unintended full acquisition.
        atomic_write(
            &self.config.state_dir.join(format!("{id}.control")),
            &control.encode()?,
        )?;
        if let Some(meta) = &metadata {
            atomic_write(
                &self.config.state_dir.join(format!("{id}.torrent")),
                &meta.encoded,
            )?;
        }
        let link = self.config.state_dir.join(format!("{id}.source"));
        match given {
            Given::Link(_) => atomic_write(&link, source.original.as_bytes())?,
            // Restored from its metainfo alone: a source left by an earlier
            // transfer of this torrent is not kept.
            Given::Metainfo(_) => match fs::remove_file(&link) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("Could not reset the transfer state".into()),
            },
        }
        jobs.insert(
            id.clone(),
            Job {
                index: None,
                persistence_failed: AtomicBool::new(false),
                retiring: false,
                removing: None,
                live_peers: Vec::new(),
                known_peers: 0,
                seeding_peers: BTreeMap::new(),
                inbound: None,
                admitted: true,
                needs_rehash: false,
                seed_queued: false,
                meta: metadata,
                cross_seed: None,
                fresh: true,
                source,
                status: status.clone(),
                running: false,
                paused: false,
                failed: false,
                check: check::State::default(),
                cancel: Arc::new(AtomicBool::new(false)),
                peers: Vec::new(),
                tracker_peers: BTreeSet::new(),
                counters: Arc::new(TransferCounters::default()),
                announcements: BTreeMap::new(),
                announce_hash: None,
                dht_next: Instant::now(),
                dht_in_flight: false,
                control: TorrentControl::new(id.to_owned(), 1)?,
                piece_order: Arc::new(Vec::new()),
                download_gate: Arc::new(RateGate::default()),
                upload_gate: Arc::new(RateGate::default()),
                seed_clock: None,
                seed_partial: Duration::ZERO,
                upload_reserved: 0,
                saved_control: Vec::new(),
                kept_announces: schedule::Kept::default(),
            },
        );
        if let Some(job) = jobs.get_mut(&id) {
            job.control = control;
            if let Some(meta) = &job.meta {
                job.piece_order = Arc::new(piece_order(meta, &job.control.file_priorities));
            }
            job.saved_control = job.control.encode()?;
        }
        if let Some(job) = jobs.get_mut(&id) {
            job.index = Some(self.index.clone());
            job.admitted = admit(self.admission.as_ref(), &id, job);
            if let Err(error) = persist_index(job) {
                jobs.remove(&id);
                return Err(error);
            }
        }
        if let Some(manager) = &self.manager {
            manager.thread().unpark();
        }
        Ok(status)
    }

    pub fn select_files(&self, id: &str, update: &SelectionUpdate) -> Result<DownloadStatus> {
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        let job = jobs.get_mut(id).ok_or("Unknown download")?;
        if job.cross_seed.is_some() {
            return Err("Seed-only cross-seed selection cannot change".into());
        }
        let selection = match update {
            SelectionUpdate::All => FileSelection::All,
            SelectionUpdate::Indices(indices) => {
                if indices.is_empty() || indices.len() > selection::MAX_SELECTED_FILES {
                    return Err("Selection requires 1 to 1,024 distinct file indices".into());
                }
                let meta = job
                    .meta
                    .as_ref()
                    .ok_or("File selection requires authenticated metadata")?;
                let mut seen = BTreeSet::new();
                let mut paths = Vec::with_capacity(indices.len());
                for index in indices {
                    let file = meta
                        .files
                        .get(*index)
                        .filter(|file| !file.padding)
                        .ok_or("Selected file index is absent or padding")?;
                    if !seen.insert(*index) {
                        return Err("Duplicate selected file index".into());
                    }
                    paths.push(file.path.to_string_lossy().into_owned());
                }
                FileSelection::paths(&paths)?
            }
        };
        expand_selection(&self.config, job, &selection)?;
        // Expansion never undoes a user pause. A later explicit resume or
        // ordinary acquisition retry observes the retained policy.
        persist_index(job)?;
        Ok(job.status.clone())
    }

    pub fn require_files(&self, id: &str, paths: &[String]) -> Result<DownloadStatus> {
        self.require_selection(id, &FileSelection::paths(paths)?)
    }

    pub fn require_all(&self, id: &str) -> Result<DownloadStatus> {
        self.require_selection(id, &FileSelection::All)
    }

    fn require_selection(&self, id: &str, selection: &FileSelection) -> Result<DownloadStatus> {
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        let job = jobs.get_mut(id).ok_or("Unknown download")?;
        if job.cross_seed.is_some() {
            return Err("Seed-only cross-seed identity cannot supply acquisition files".into());
        }
        if !job.failed
            && match selection {
                FileSelection::All => job.control.file_selection == FileSelection::All,
                FileSelection::Paths(paths) => paths.iter().all(|path| {
                    job.status
                        .available_files
                        .contains(&self.config.data_dir.join(id).join(path))
                }),
            }
        {
            persist_index(job)?;
            return Ok(job.status.clone());
        }
        expand_selection(&self.config, job, selection)?;
        if job.failed {
            return Err(job.status.message.clone());
        }
        persist_index(job)?;
        Ok(job.status.clone())
    }
    /// Pause a native transfer without removing its verified files or metadata.
    pub fn cancel(&self, id: &str) -> Result<()> {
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
        pause_job(&self.config, id, job)
    }
    /// Settles a transfer that no live request owns anymore, whose requests
    /// were cancelled or moved on. One that owes its swarm (`owes_swarm`)
    /// keeps going: it finishes its selected files, then seeds under its
    /// policy and limits, and a pause that an earlier settlement left on it
    /// is lifted. A pause by hand always stays, as does a failure. Any other
    /// transfer is paused as `cancel` pauses it. Nothing is ever deleted.
    /// Returns whether it was kept rather than paused; a pause by hand still
    /// holds a kept transfer.
    pub fn release(&self, id: &str) -> Result<bool> {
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
        if !owes_swarm(job) {
            pause_job(&self.config, id, job)?;
            return Ok(false);
        }
        job.admitted = true;
        if job.paused && !job.control.user_paused && !job.failed {
            resume_job(&self.config, job)?;
            persist_index(job)?;
        }
        Ok(true)
    }
    /// Stops a transfer for good. The manager forgets it once its peers,
    /// announces and workers have drained, with its files when asked; until
    /// then it stays paused, also across a restart. The files of a transfer
    /// added to a folder go as `removal` says: those another transfer uses
    /// stay. Returns its status as the removal left it: it may be forgotten
    /// before any later read.
    pub fn remove(&self, id: &str, delete_files: bool) -> Result<crate::json::Value> {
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
        // Registration publishes seed records under this same job lock.
        if cross_seed::reused_by(&self.config, id)? {
            return Err("A cross-seed transfer seeds from these files; remove it first".into());
        }
        let job = jobs.get_mut(id).ok_or("Unknown download")?;
        // Paused as `cancel` does, so an interrupted removal leaves a paused transfer.
        atomic_write(
            &self.config.state_dir.join(format!("{id}.paused")),
            b"paused\n",
        )?;
        settle_seed_clock(job);
        job.paused = true;
        // A cross-seed transfer reads another transfer's files: its own are
        // only the small extras it downloaded, useless without it.
        job.removing = Some(match &job.cross_seed {
            Some(reuse) => reuse.downloads(),
            None => delete_files,
        });
        job.retiring = true;
        job.cancel.store(true, Ordering::Release);
        job.status.message = "Removing".into();
        persist_control(&self.config, job)?;
        Ok(self.transfer_json(id, job))
    }
    /// Resume using the cached, authenticated identity; never reload a source URL.
    pub fn resume(&self, id: &str) -> Result<DownloadStatus> {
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
        let user_paused = job.control.user_paused;
        let mut control = snapshot_control(job);
        control.user_paused = false;
        atomic_write(
            &self.config.state_dir.join(format!("{id}.control")),
            &control.encode()?,
        )?;
        job.control = control;
        resume_job(&self.config, job)?;
        check::release(&self.config, job)?;
        if user_paused && !job.control.seed_limited {
            job.cancel.store(true, Ordering::Release);
            job.cancel = Arc::new(AtomicBool::new(false));
            job.status.message = if job.status.ready {
                "Download verified and available"
            } else if job.check.seed_only {
                check::SEED_ONLY_MISSING
            } else {
                "Download resumed"
            }
            .into();
        }
        cross_seed::retire_proof(job);
        persist_index(job)?;
        Ok(job.status.clone())
    }
    pub fn resume_if_allowed(&self, id: &str) -> Result<DownloadStatus> {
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
        if !job.control.user_paused {
            resume_job(&self.config, job)?;
            cross_seed::retire_proof(job);
        }
        persist_index(job)?;
        Ok(job.status.clone())
    }
    pub fn pause(&self, id: &str) -> Result<()> {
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
        let (mut control, partial) = clock_control(job);
        control.user_paused = true;
        let encoded = control.encode()?;
        atomic_write(
            &self.config.state_dir.join(format!("{id}.control")),
            &encoded,
        )?;
        job.control = control;
        job.saved_control = encoded;
        job.seed_partial = partial;
        job.seed_clock = None;
        // Paused by hand: it stays paused after its check too.
        check::release(&self.config, job)?;
        job.cancel.store(true, Ordering::Release);
        job.status.message = "Download paused".into();
        persist_index(job)
    }
    pub fn controls(&self, id: &str) -> Result<TorrentControl> {
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        Ok(snapshot_control(jobs.get(id).ok_or("Unknown download")?))
    }
    fn change_control(
        &self,
        id: &str,
        edit: impl FnOnce(&mut TorrentControl, Option<&Meta>) -> Result<()>,
    ) -> Result<()> {
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        let job = jobs.get_mut(id).ok_or("Unknown download")?;
        let mut control = snapshot_control(job);
        edit(&mut control, job.meta.as_deref())?;
        commit_control(&self.config, job, control)
    }
    pub fn set_priority(&self, id: &str, priority: i32) -> Result<()> {
        self.change_control(id, |control, _| {
            control.priority = priority;
            control.validate()
        })
    }
    pub fn set_file_priority(&self, id: &str, index: usize, priority: FilePriority) -> Result<()> {
        self.change_control(id, |control, meta| {
            if meta
                .and_then(|meta| meta.files.get(index))
                .is_none_or(|file| file.padding)
            {
                return Err("Unknown torrent file index".into());
            }
            if priority == FilePriority::Normal {
                control.file_priorities.remove(&index);
            } else {
                control.file_priorities.insert(index, priority);
            }
            Ok(())
        })
    }
    pub fn set_policy(&self, id: &str, policy: Option<TransferPolicy>) -> Result<()> {
        let gate = cross_seed::gate(self, id)?;
        let _admission = gate
            .as_ref()
            .map(|gate| {
                gate.lock()
                    .map_err(|_| "Cross-seed activity lock is poisoned")
            })
            .transpose()?;
        if let Some(policy) = &policy {
            policy.validate()?;
        }
        let retiring = {
            let mut jobs = self
                .jobs
                .lock()
                .map_err(|_| "BitTorrent state lock is poisoned")?;
            self.load(&mut jobs, id)?;
            let job = jobs.get_mut(id).ok_or("Unknown download")?;
            if !job.status.ready {
                let mut control = snapshot_control(job);
                control.policy = policy;
                control.seed_limited = false;
                return commit_control(&self.config, job, control);
            }
            settle_seed_clock(job);
            job.cancel.store(true, Ordering::Release);
            job.cancel.clone()
        };
        // Retire ready-job upload workers before publishing a tighter policy.
        // Their guards release the reserved budget without holding this lock.
        loop {
            let outstanding = {
                let mut jobs = self
                    .jobs
                    .lock()
                    .map_err(|_| "BitTorrent state lock is poisoned")?;
                self.load(&mut jobs, id)?;
                let job = jobs.get(id).ok_or("Unknown download")?;
                if !Arc::ptr_eq(&job.cancel, &retiring) {
                    return Err(
                        "Transfer activity changed while updating the seeding policy".into(),
                    );
                }
                job.upload_reserved
            };
            if outstanding == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        let job = jobs.get_mut(id).ok_or("Unknown download")?;
        if !Arc::ptr_eq(&job.cancel, &retiring) || job.upload_reserved != 0 {
            return Err("Transfer activity changed while updating the seeding policy".into());
        }
        let mut control = snapshot_control(job);
        control.policy = policy;
        control.seed_limited = false;
        if let Err(error) = commit_control(&self.config, job, control) {
            if Arc::ptr_eq(&job.cancel, &retiring)
                && !job.paused
                && !job.control.user_paused
                && !job.control.seed_limited
            {
                job.cancel = Arc::new(AtomicBool::new(false));
                cross_seed::retire_proof(job);
            }
            return Err(error);
        }
        if Arc::ptr_eq(&job.cancel, &retiring) && !job.paused && !job.control.user_paused {
            job.cancel = Arc::new(AtomicBool::new(false));
            job.status.message = "Download verified and available".into();
        }
        cross_seed::retire_proof(job);
        apply_seed_limits(job, &self.config, &self.policy.tuning.defaults());
        persist_control(&self.config, job)
    }
    pub fn transfer(&self, id: &str) -> Result<crate::json::Value> {
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        let job = jobs.get(id).ok_or("Unknown download")?;
        Ok(self.transfer_json(id, job))
    }
    /// As `transfer`, giving up at `until` behind a lock another call holds,
    /// as one that waits on a disk that does not answer.
    pub(crate) fn transfer_until(&self, id: &str, until: Instant) -> Result<crate::json::Value> {
        let poisoned = "BitTorrent state lock is poisoned";
        let mut jobs = crate::storage::lock_until(&self.jobs, until, poisoned)?;
        self.load(&mut jobs, id)?;
        let job = jobs.get(id).ok_or("Unknown download")?;
        Ok(self.transfer_json(id, job))
    }
    fn transfer_json(&self, id: &str, job: &Job) -> crate::json::Value {
        let mut value = transfer_value(
            job,
            0,
            &self.policy.tuning.defaults(),
            &self.tuned(),
            &self.policy.seed_queue,
        );
        transfer_details(job, &self.config, &mut value);
        // Which identity its trackers and peers see: never what it sends.
        let identities = &self.policy.identities;
        value.insert(
            "client_identity",
            identities.report(&job.identity(id, identities)),
        );
        value
    }
    pub fn transfers(&self) -> Result<crate::json::Value> {
        Ok(self
            .transfers_page(50, None)?
            .get("transfers")
            .cloned()
            .ok_or("Missing transfer page")?)
    }
    pub fn transfers_page(&self, limit: usize, after: Option<&str>) -> Result<crate::json::Value> {
        self.transfers_page_until(limit, after, crate::storage::deadline())
    }
    /// One page of transfers, giving up at `deadline` behind a lock another
    /// call holds. A transfer not loaded is read from its state, and its
    /// files are looked at, after the state lock is released: a disk that
    /// does not answer then holds this answer only, not the transfer
    /// manager, the peers and status, which need that lock.
    pub(crate) fn transfers_page_until(
        &self,
        limit: usize,
        after: Option<&str>,
        deadline: Instant,
    ) -> Result<crate::json::Value> {
        use crate::json::Value as Json;
        use crate::storage::lock_until;
        const INDEX: &str = "Native transfer index lock is poisoned";
        let (mut values, cold, next, total, sequence, (active, left)) = {
            let jobs = lock_until(&self.jobs, deadline, "BitTorrent state lock is poisoned")?;
            let mut index = lock_until(&self.index, deadline, INDEX)?;
            let (ids, next, total, sequence) = index.page(after, limit)?;
            drop(index);
            let mut values = Vec::with_capacity(ids.len());
            let mut cold = Vec::new();
            for (position, id) in ids.into_iter().enumerate() {
                match jobs.get(&id) {
                    Some(job) => values.push(Some(self.listed(job, position))),
                    None => {
                        values.push(None);
                        cold.push((position, id));
                    }
                }
            }
            (values, cold, next, total, sequence, incoming(&jobs))
        };
        for (position, id) in cold {
            let value = match indexed_job(
                &self.config,
                &self.index,
                &id,
                &self.policy.tuning.defaults(),
            ) {
                Ok(job) => self.listed(&job, position),
                Err(error) => {
                    // A damaged inactive metadata file must not hide every
                    // following transfer by preventing a continuation page.
                    // The descriptor remains authenticated by the index;
                    // reporting it grants no payload or network authority.
                    let record = lock_until(&self.index, deadline, INDEX)?
                        .get(&id)?
                        .ok_or("Missing indexed transfer")?;
                    let mut value = record.control.to_json();
                    value.insert("ready", false);
                    value.insert("selected_ready", false);
                    value.insert("running", false);
                    value.insert("failed", true);
                    value.insert("owes_seeding", false);
                    value.insert("paused", record.paused || record.control.user_paused);
                    value.insert("status", "failed");
                    value.insert("seed_only", record.cross_seed);
                    value.insert("cross_seed_source_id", Json::Null);
                    value.insert("queue_position", Json::Number(position as f64));
                    value.insert("progress", Json::Number(0.0));
                    value.insert("verified_bytes", "0");
                    value.insert("message", error);
                    value.insert("files", Json::Array(Vec::new()));
                    value
                }
            };
            values[position] = Some(value);
        }
        let transfers = values.into_iter().flatten().collect();
        let mut page = Json::object();
        page.insert("transfers", Json::Array(transfers));
        page.insert("next", next.map(Json::String).unwrap_or(Json::Null));
        page.insert("total", Json::Number(total as f64));
        page.insert("active", Json::Number(active as f64));
        page.insert("left_bytes", left.to_string());
        page.insert("sequence", sequence.to_string());
        let revision = lock_until(&self.index, deadline, INDEX)?.revision()?;
        page.insert("revision", revision.to_string());
        Ok(page)
    }
    /// A transfer as a page of transfers lists it, at `position`.
    fn listed(&self, job: &Job, position: usize) -> crate::json::Value {
        transfer_value(
            job,
            position,
            &self.policy.tuning.defaults(),
            &self.tuned(),
            &self.policy.seed_queue,
        )
    }
    pub fn check(&self, id: &str) -> Result<DownloadStatus> {
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        self.load(&mut jobs, id)?;
        let job = jobs.get(id).ok_or("Unknown download")?;
        if job.failed {
            return Err(job.status.message.clone());
        }
        let mut status = job.status.clone();
        if !job.admitted {
            status.ready = false;
            status.selected_ready = false;
            status.available_files.clear();
        }
        Ok(status)
    }
    pub fn statuses(&self) -> Result<Vec<DownloadStatus>> {
        Ok(self.statuses_page(None, 50)?.0)
    }
    pub fn statuses_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<DownloadStatus>, Option<String>)> {
        let jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        let mut index = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?;
        let (ids, next, _, _) = index.primary_page(after, limit)?;
        let mut values = Vec::with_capacity(ids.len());
        for id in ids {
            values.push(if let Some(job) = jobs.get(&id) {
                job.status.clone()
            } else {
                record_status(
                    &self.config,
                    &index.get(&id)?.ok_or("Missing indexed transfer")?,
                )?
            });
        }
        Ok((values, next))
    }
    pub fn contains(&self, id: &str) -> Result<bool> {
        Ok(self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .get(id)?
            .is_some())
    }
    /// Transfer index size and state for diagnostics; `busy` while another
    /// operation holds the index, so status never waits on it.
    pub fn storage(&self) -> Result<crate::json::Value> {
        match self.index.try_lock() {
            Ok(index) => Ok(index.storage()),
            Err(std::sync::TryLockError::WouldBlock) => Ok(crate::inventory::report("busy", None)),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                Err("Native transfer index lock is poisoned".into())
            }
        }
    }
    pub(crate) fn backlog(&self, at: u64) -> crate::json::Value {
        match self.index.try_lock() {
            Ok(mut index) => index
                .backlog(at)
                .unwrap_or_else(|_| crate::inventory::backlog::unavailable()),
            Err(std::sync::TryLockError::WouldBlock) => crate::inventory::report("busy", None),
            Err(std::sync::TryLockError::Poisoned(_)) => crate::inventory::backlog::unavailable(),
        }
    }
    pub fn aggregate_stats(&self) -> Result<(u64, u64, u64)> {
        let jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        let mut index = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?;
        aggregate(&jobs, &mut index)
    }
    /// As `aggregate_stats`, but `None` while another operation holds the
    /// transfer state, so status never waits on it.
    pub fn try_aggregate_stats(&self) -> Result<Option<(u64, u64, u64)>> {
        use std::sync::TryLockError;
        let jobs = match self.jobs.try_lock() {
            Ok(jobs) => jobs,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => {
                return Err("BitTorrent state lock is poisoned".into());
            }
        };
        let mut index = match self.index.try_lock() {
            Ok(index) => index,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => {
                return Err("Native transfer index lock is poisoned".into());
            }
        };
        aggregate(&jobs, &mut index).map(Some)
    }
    /// Holds the transfer index, as a long operation does.
    #[cfg(test)]
    pub(crate) fn hold_index(&self) -> impl Sized {
        self.index.lock().unwrap()
    }
    pub fn transfer_stats(&self, id: &str) -> Result<(u64, u64)> {
        let jobs = self
            .jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        if let Some(job) = jobs.get(id) {
            return Ok((
                job.counters.downloaded.load(Ordering::Relaxed),
                job.counters.uploaded.load(Ordering::Relaxed),
            ));
        }
        let record = self
            .index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .get(id)?
            .ok_or("Unknown download")?;
        Ok((
            record.control.downloaded_bytes,
            record.control.uploaded_bytes,
        ))
    }
    fn load(&self, jobs: &mut BTreeMap<String, Job>, id: &str) -> Result<()> {
        if !jobs.contains_key(id) {
            let tuned = self.tuned();
            trim_jobs(&tuned, jobs, tuned.resident(31))?;
            if working(&tuned, jobs) >= tuned.resident(64) {
                return Err("Native transfer working set is busy; retry later".into());
            }
            let mut job = indexed_job(
                &self.config,
                &self.index,
                id,
                &self.policy.tuning.defaults(),
            )?;
            job.admitted = admit(self.admission.as_ref(), id, &job);
            job.seed_queued = self.policy.seed_queue.waiting(self.config.seed, &job);
            if job.seed_queued {
                job.cancel.store(true, Ordering::Release);
            }
            persist_index(&job)?;
            jobs.insert(id.to_owned(), job);
        }
        Ok(())
    }
    pub fn listen_port(&self) -> u16 {
        self.config.listen_port
    }

    /// The download settings in force now, with the limits a change set
    /// since the client opened.
    pub(crate) fn tuned(&self) -> DownloadConfig {
        self.policy.tuning.current(&self.config)
    }

    /// Takes new download settings while it runs: the queue, peer and
    /// free-space limits, the default policy with its rate limits and the
    /// check rate. No transfer closes or reopens and no tracker is asked
    /// again: each limit applies from the next turn that reads it. The
    /// folders, seeding, DHT, PEX, downloading at all and the client
    /// identities need a client opened again, so a change of one is refused
    /// and changes nothing.
    pub fn reconfigure(
        &self,
        config: &DownloadConfig,
        policy: &TransferPolicy,
        mode: &ClientMode,
    ) -> Result<()> {
        let current = &self.config;
        if config.data_dir != current.data_dir
            || config.state_dir != current.state_dir
            || config.seed != current.seed
            || config.dht != current.dht
            || config.pex != current.pex
            || mode.fetch != self.policy.mode.fetch
            || mode.identities != self.policy.mode.identities
            || mode.library != self.policy.mode.library
        {
            return Err("This download setting needs the native client opened again".into());
        }
        policy.validate()?;
        self.policy.download.set_limit(policy.download_limit_bps)?;
        self.policy.upload.set_limit(policy.upload_limit_bps)?;
        self.policy.seed_queue.set_limit(config.max_seeding);
        self.policy.tuning.set(config, policy.clone(), mode);
        Ok(())
    }
}

/// Transfer count and byte totals: durable index counters plus each live
/// job's progress since its last saved record.
fn aggregate(
    jobs: &BTreeMap<String, Job>,
    index: &mut index::TransferIndex,
) -> Result<(u64, u64, u64)> {
    let (total, mut down, mut up) = index.aggregates()?;
    for (id, job) in jobs.iter() {
        if let Some(record) = index.get(id)? {
            down = down.saturating_add(
                job.counters
                    .downloaded
                    .load(Ordering::Relaxed)
                    .saturating_sub(record.control.downloaded_bytes),
            );
            up = up.saturating_add(
                job.counters
                    .uploaded
                    .load(Ordering::Relaxed)
                    .saturating_sub(record.control.uploaded_bytes),
            );
        }
    }
    Ok((total, down, up))
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Seeds that moved no byte keep the counters they last saved: with
        // every seed loaded, saving each one would hold up the shutdown.
        let mut quiet = BTreeSet::new();
        if let Ok(mut jobs) = self.jobs.lock() {
            for (id, job) in jobs.iter_mut() {
                if pinned(&self.config, job) && !moved(job) {
                    quiet.insert(id.clone());
                }
                settle_seed_clock(job);
                job.cancel.store(true, Ordering::Release);
            }
        }
        if let Some(handle) = &self.manager {
            handle.thread().unpark();
        }
        if let Some(handle) = &self.listener {
            handle.thread().unpark();
        }
        if let Some(handle) = self.manager.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.listener.take() {
            let _ = handle.join();
        }
        if let Some(hub) = self.hub.take() {
            hub.join();
        }
        if let Ok(mut jobs) = self.jobs.lock() {
            for (id, job) in jobs.iter_mut() {
                if quiet.contains(id) {
                    schedule::save(&self.config, job);
                    continue;
                }
                if let Err(error) = persist_control(&self.config, job) {
                    crate::error!("Could not flush native transfer controls: {error}");
                }
            }
        }
    }
}

fn resume_job(config: &DownloadConfig, job: &mut Job) -> Result<()> {
    if job.removing.is_some() {
        return Err("This transfer is being removed".into());
    }
    if job.paused || job.failed {
        let marker = config.state_dir.join(format!("{}.paused", job.status.id));
        if fs::symlink_metadata(&marker).is_ok() {
            fs::remove_file(marker).map_err(|_| "Could not resume download")?;
            crate::store::sync_directory(&config.state_dir)
                .map_err(|_| "Could not synchronize resumed state")?;
        }
        job.paused = false;
        job.failed = false;
        job.cancel.store(true, Ordering::Release);
        job.cancel = Arc::new(AtomicBool::new(job.control.seed_limited));
        job.status.message = if job.status.ready {
            "Download verified and available"
        } else {
            "Download resumed"
        }
        .into();
    }
    Ok(())
}

/// While a new transfer's tracker answers with an error, it is asked again
/// this often during the window after its first announce.
const FAST_ANNOUNCE: Duration = Duration::from_secs(7);
const FAST_ANNOUNCE_WINDOW: Duration = Duration::from_secs(600);
/// The first wait after a failed announcement, and the longest a run of
/// refusals makes it.
const ANNOUNCE_RETRY: Duration = Duration::from_secs(30);
const LONGEST_ANNOUNCE_RETRY: Duration = Duration::from_secs(3600);
/// The wait before asking a tracker again after a failed announcement: 30
/// seconds, doubled with each refusal in a row up to an hour, as common
/// clients back off, and never less than the tracker asked for. Asking a
/// refusing tracker every 30 seconds would only hammer it.
fn announce_retry(refusals: u32, asked: Option<Duration>) -> Duration {
    let doublings = refusals.saturating_sub(1).min(7);
    let wait = ANNOUNCE_RETRY.saturating_mul(1 << doublings);
    let asked = asked.unwrap_or_default();
    wait.min(LONGEST_ANNOUNCE_RETRY).max(asked)
}
struct AnnounceTask {
    id: String,
    url: String,
    hash: [u8; 20],
    left: u64,
    downloaded: u64,
    uploaded: u64,
    event: discovery::TrackerEvent,
    cancel: Arc<AtomicBool>,
}
#[cfg(test)]
fn select_announce(
    config: &DownloadConfig,
    jobs: &Jobs,
    cursor: &mut Option<String>,
) -> Option<AnnounceTask> {
    select_announce_with(config, jobs, cursor, true)
}
/// The next tracker announce due. A client that does not `fetch` announces
/// complete transfers only.
fn select_announce_with(
    config: &DownloadConfig,
    jobs: &Jobs,
    cursor: &mut Option<String>,
    fetch: bool,
) -> Option<AnnounceTask> {
    let mut jobs = jobs.lock().ok()?;
    let now = Instant::now();
    let ids: Vec<_> = jobs.keys().cloned().collect();
    let split = ids.partition_point(|id| cursor.as_ref().is_some_and(|cursor| id <= cursor));
    for id in ids[split..].iter().chain(&ids[..split]) {
        let job = jobs.get_mut(id)?;
        // A complete transfer's trackers no longer change: with every seed
        // loaded, listing them again at each turn would only cost time.
        if job.announcements.is_empty() || !job.status.ready {
            let mut urls: BTreeSet<String> = job.source.trackers.iter().cloned().collect();
            if let Some(meta) = &job.meta {
                urls.extend(meta.trackers.iter().cloned());
            }
            let unix = crate::store::now();
            for url in urls.into_iter().take(256) {
                if job.announcements.contains_key(&url) {
                    continue;
                }
                // A transfer restored from an earlier run waits for what each
                // tracker allows, and its first announces are spread out.
                let state = if job.fresh {
                    AnnounceState::default()
                } else {
                    let record = job.kept_announces.records.get(&schedule::key(&url));
                    schedule::restore(record, unix, schedule::jitter(ids.len()))
                };
                job.announcements.insert(url, state);
            }
        }
        let hash = *job
            .announce_hash
            .get_or_insert_with(|| job.source.wire_hash());
        let downloaded = job.counters.downloaded.load(Ordering::Relaxed);
        let uploaded = job.counters.uploaded.load(Ordering::Relaxed);
        let total = job
            .meta
            .as_ref()
            .map(|m| {
                m.files
                    .iter()
                    .filter(|file| !file.padding)
                    .map(|file| file.length)
                    .sum::<u64>()
            })
            .unwrap_or(1);
        let left = if job.status.ready {
            0
        } else {
            total.saturating_sub(job.counters.verified.load(Ordering::Relaxed))
        };
        let fetches = check::fetches(job, fetch);
        for (url, state) in &mut job.announcements {
            if state.in_flight || now < state.retry_after {
                continue;
            }
            let inactive = job.paused
                || job.retiring
                || job.seed_queued
                || !job.admitted
                || job.persistence_failed.load(Ordering::Acquire)
                || job.cancel.load(Ordering::Acquire)
                || job.needs_rehash
                || (job
                    .cross_seed
                    .as_ref()
                    .is_some_and(|reuse| !reuse.fetching())
                    && !job.status.ready)
                || job.control.user_paused
                || job.control.seed_limited
                || job.failed
                || (job.status.selected_ready && !job.status.ready)
                || job.check.held
                || job.check.checking
                || (job.check.folder.is_some() && !job.check.checked)
                || (!fetches && !job.status.ready);
            let event = if inactive {
                if state.started && !state.stopped {
                    Some(discovery::TrackerEvent::Stopped)
                } else {
                    None
                }
            } else if job.status.ready
                && !config.seed
                && (state.stopped || (!state.started && downloaded == 0))
            {
                None
            } else if !state.started || state.stopped {
                if now < state.next {
                    None
                } else if state.listed {
                    Some(discovery::TrackerEvent::None)
                } else {
                    Some(discovery::TrackerEvent::Started)
                }
            } else if job.status.ready && downloaded > 0 && !state.completed {
                Some(discovery::TrackerEvent::Completed)
            } else if job.status.ready && !config.seed {
                if !state.stopped {
                    Some(discovery::TrackerEvent::Stopped)
                } else {
                    None
                }
            } else if now >= state.next {
                Some(discovery::TrackerEvent::None)
            } else {
                None
            };
            if let Some(event) = event {
                state.in_flight = true;
                state.first.get_or_insert(now);
                *cursor = Some(id.clone());
                return Some(AnnounceTask {
                    id: id.clone(),
                    url: url.clone(),
                    hash,
                    left,
                    downloaded,
                    uploaded,
                    event,
                    cancel: job.cancel.clone(),
                });
            }
        }
    }
    None
}
fn announce(
    network: &dyn transport::Network,
    task: AnnounceTask,
    port: u16,
    identities: &identity::Identities,
    jobs: &Jobs,
) {
    // A transfer announces as it greets its peers, to each of its trackers.
    let Some((reuse, identity)) = jobs.lock().ok().and_then(|map| {
        let job = map.get(&task.id)?;
        Some((job.cross_seed.clone(), job.identity(&task.id, identities)))
    }) else {
        return;
    };
    let _admission = match reuse
        .as_ref()
        .map(|reuse| reuse.activity.lock())
        .transpose()
    {
        Ok(guard) => guard,
        Err(_) => return,
    };
    if reuse.is_some() {
        let Ok(mut map) = jobs.lock() else {
            return;
        };
        let Some(job) = map.get_mut(&task.id) else {
            return;
        };
        if !Arc::ptr_eq(&job.cancel, &task.cancel)
            || (task.event != discovery::TrackerEvent::Stopped
                && ((!job.status.ready && !reuse.as_ref().is_some_and(|reuse| reuse.fetching()))
                    || job.failed
                    || job.paused
                    || job.control.user_paused
                    || job.control.seed_limited
                    || task.cancel.load(Ordering::Acquire)))
        {
            if let Some(state) = job.announcements.get_mut(&task.url) {
                state.in_flight = false;
            }
            return;
        }
    }
    let request = discovery::TrackerRequest {
        hash: &task.hash,
        peer_id: &identity.peer_id,
        user_agent: identity.user_agent.as_deref(),
        port,
        left: task.left,
        downloaded: task.downloaded,
        uploaded: task.uploaded,
        event: task.event,
    };
    let result = discovery::tracker(network, &task.url, &request);
    let publication = network.publication();
    let result = result.and_then(|reply| {
        publication.as_ref().map_err(Clone::clone)?;
        Ok(reply)
    });
    // What the tracker said that only its owner can act on, logged once the
    // jobs lock is released, and only when it changes.
    let mut notice = None;
    if let Ok(mut jobs) = jobs.lock()
        && let Some(job) = jobs.get_mut(&task.id)
        && (job.cross_seed.is_none() || Arc::ptr_eq(&job.cancel, &task.cancel))
        && let Some(state) = job.announcements.get_mut(&task.url)
    {
        state.in_flight = false;
        state.listed = false;
        let now = crate::store::now();
        state.last_at = now;
        job.kept_announces.changed = true;
        match result {
            Ok(response) => {
                state.retry_after = Instant::now();
                state.next = Instant::now() + response.interval;
                state.last_error = None;
                state.refusals = 0;
                if response.warning.is_some() && response.warning != state.last_warning {
                    notice = response
                        .warning
                        .as_ref()
                        .map(|warning| format!("warns: {warning}"));
                }
                state.last_warning = response.warning;
                state.seeders = response.seeders;
                state.leechers = response.leechers;
                state.peers = response.peers.len();
                match task.event {
                    discovery::TrackerEvent::Started => {
                        state.started = true;
                        state.stopped = false;
                    }
                    discovery::TrackerEvent::Completed => state.completed = true,
                    discovery::TrackerEvent::Stopped => {
                        state.stopped = true;
                        state.next = Instant::now();
                    }
                    // Also the first announce of a session kept from the last run.
                    discovery::TrackerEvent::None => state.started = true,
                }
                state.record = schedule::Record {
                    answered: now,
                    interval: response.interval.as_secs(),
                    min_interval: response.min_interval.map_or(0, |wait| wait.as_secs()),
                    refusals: 0,
                    retry_at: 0,
                    completed: state.completed,
                    stopped: state.stopped,
                };
                if task.event != discovery::TrackerEvent::Stopped
                    && Arc::ptr_eq(&job.cancel, &task.cancel)
                    && !task.cancel.load(Ordering::Acquire)
                    && !job.paused
                    && !job.control.user_paused
                    && !job.control.seed_limited
                    && !job.failed
                {
                    merge_peers(&mut job.tracker_peers, response.peers);
                }
            }
            Err(failure) => {
                let error = crate::integrations::report_text(&failure.error, 256);
                let refused = discovery::refused(&error);
                // A private tracker may not know a new torrent yet: ask again
                // soon for a while, then back off.
                let unknown = job.fresh
                    && !state.started
                    && state
                        .first
                        .is_some_and(|first| first.elapsed() < FAST_ANNOUNCE_WINDOW);
                let wait = if unknown {
                    FAST_ANNOUNCE
                } else {
                    if refused {
                        state.refusals = state.refusals.saturating_add(1);
                    }
                    announce_retry(state.refusals, failure.retry)
                };
                state.next = Instant::now() + wait;
                state.retry_after = state.next;
                state.record.refusals = state.refusals;
                state.record.retry_at = now.saturating_add(wait.as_secs());
                if refused && state.last_error.as_ref() != Some(&error) {
                    notice = Some(format!("refused: {error}"));
                }
                state.last_warning = None;
                state.last_error = Some(error);
            }
        }
    }
    if let Some(notice) = notice {
        crate::warn!(
            "Tracker {} for transfer {} {notice}",
            tracker_host(&task.url),
            task.id
        );
    }
}

struct DhtTask {
    id: String,
    hash: [u8; 20],
    cancel: Arc<AtomicBool>,
}
fn select_seed_dht(
    config: &DownloadConfig,
    jobs: &Jobs,
    cursor: &mut Option<String>,
) -> Option<DhtTask> {
    if !config.dht || !config.seed {
        return None;
    }
    let mut jobs = jobs.lock().ok()?;
    let now = Instant::now();
    let ids: Vec<_> = jobs.keys().cloned().collect();
    let split = ids.partition_point(|id| cursor.as_ref().is_some_and(|cursor| id <= cursor));
    for id in ids[split..].iter().chain(&ids[..split]) {
        let job = jobs.get_mut(id)?;
        if !job.status.ready
            || job.seed_queued
            || !job.admitted
            || job.persistence_failed.load(Ordering::Acquire)
            || job.retiring
            || job.cancel.load(Ordering::Acquire)
            || job.needs_rehash
            || job.paused
            || job.control.user_paused
            || job.control.seed_limited
            || job.failed
            || job.check.held
            || job.dht_in_flight
            || now < job.dht_next
            || job.meta.as_ref().is_none_or(|m| m.private)
        {
            continue;
        }
        job.dht_in_flight = true;
        *cursor = Some(id.clone());
        return Some(DhtTask {
            id: id.clone(),
            hash: job.announce_hash.unwrap_or_else(|| job.source.wire_hash()),
            cancel: job.cancel.clone(),
        });
    }
    None
}
fn announce_seed_dht(network: &dyn transport::Network, task: DhtTask, port: u16, jobs: &Jobs) {
    let reuse = jobs
        .lock()
        .ok()
        .and_then(|map| map.get(&task.id).and_then(|job| job.cross_seed.clone()));
    let _admission = match reuse
        .as_ref()
        .map(|reuse| reuse.activity.lock())
        .transpose()
    {
        Ok(guard) => guard,
        Err(_) => return,
    };
    if reuse.is_some() {
        let Ok(mut map) = jobs.lock() else {
            return;
        };
        let Some(job) = map.get_mut(&task.id) else {
            return;
        };
        if !Arc::ptr_eq(&job.cancel, &task.cancel)
            || !job.status.ready
            || job.seed_queued
            || job.failed
            || job.paused
            || job.control.user_paused
            || job.control.seed_limited
            || task.cancel.load(Ordering::Acquire)
            || job.meta.as_ref().is_none_or(|meta| meta.private)
        {
            job.dht_in_flight = false;
            return;
        }
    }
    let result = discovery::dht_lookup(network, &task.hash, port, true, &task.cancel, &[]);
    let publication = network.publication();
    let result = result.and_then(|reply| {
        publication.as_ref().map_err(Clone::clone)?;
        Ok(reply)
    });
    if let Ok(mut jobs) = jobs.lock()
        && let Some(job) = jobs.get_mut(&task.id)
    {
        job.dht_in_flight = false;
        job.dht_next = if Arc::ptr_eq(&job.cancel, &task.cancel) {
            Instant::now() + Duration::from_secs(600)
        } else {
            Instant::now()
        };
        if !job.paused
            && Arc::ptr_eq(&job.cancel, &task.cancel)
            && let Ok(peers) = result
        {
            let mut known: BTreeSet<_> = job.peers.iter().copied().collect();
            merge_peers(&mut known, peers);
            job.peers = known.into_iter().collect();
        }
    }
}

/// How often the download folder's free space is read.
const ROOM_CHECK: Duration = Duration::from_secs(5);
/// How often every retained seed is looked for, when all of them stay loaded.
const SEED_PASS: Duration = Duration::from_secs(30);
/// How often a loaded seed that moved no byte saves its seeding time.
const IDLE_FLUSH: Duration = Duration::from_secs(15 * 60);

/// Why downloads wait for disk space, if they do: a payload write found the
/// download folder's disk full a few minutes ago at most, or the disk has
/// less free space than the setting keeps.
fn download_room(config: &DownloadConfig, full_at: u64) -> Option<String> {
    if full_at != 0 && crate::store::now() < full_at.saturating_add(crate::disk::RETRY_SECS) {
        return Some(format!(
            "{}: the download folder's disk is full",
            crate::disk::WAITING
        ));
    }
    if config.min_free_bytes == 0 {
        return None;
    }
    // Read on a thread of its own: a download folder that does not answer
    // must not hold this manager, which schedules every announce and seed.
    crate::disk::short(
        &config.data_dir,
        Root::Downloads,
        0,
        config.min_free_bytes,
        "in the download folder",
    )
}

/// A transfer that writes payload when it runs, and so waits for disk space:
/// not complete, paused, failed, retiring, seed-only or being checked.
fn waits_for_room(job: &Job) -> bool {
    !job.status.ready
        && !job.status.selected_ready
        && !job.paused
        && !job.control.user_paused
        && !job.failed
        && !job.retiring
        && job.cross_seed.is_none()
        && !job.check.checking
        && (job.check.folder.is_none() || job.check.checked)
}

/// Downloads over a lowered download limit go back to the queue, the last
/// in queue order first, as a client that queues torrents does: each keeps
/// what it verified, and the next turns start the first ones again. A check
/// of existing files finishes first, and a download already stopping no
/// longer counts.
fn queue_excess(jobs: &mut BTreeMap<String, Job>, slots: usize) {
    let mut running: Vec<_> = jobs
        .iter_mut()
        .filter(|(_, job)| job.running && !job.cancel.load(Ordering::Acquire))
        .collect();
    if running.len() <= slots {
        return;
    }
    running.sort_by(|(aid, a), (bid, b)| {
        b.control
            .priority
            .cmp(&a.control.priority)
            .then_with(|| a.control.queue_order.cmp(&b.control.queue_order))
            .then_with(|| aid.cmp(bid))
    });
    for (_, job) in running.into_iter().skip(slots) {
        if job.check.checking {
            continue;
        }
        job.cancel.store(true, Ordering::Release);
        job.status.message = "Download queued".into();
    }
}

fn manager_loop(
    mut config: DownloadConfig,
    jobs: Jobs,
    stop: Arc<AtomicBool>,
    policy: Arc<PolicyRuntime>,
    index: Arc<Mutex<index::TransferIndex>>,
    admission: Option<AdmissionGate>,
) {
    let mut flushed = Instant::now();
    let mut flushed_all = Instant::now();
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let mut announcements: Vec<JoinHandle<()>> = Vec::new();
    let mut tracker_cursor = None;
    let mut dht_cursor = None;
    let mut dht_turn = false;
    let mut queue_cursor = None;
    let mut seed_cursor = None;
    let mut seed_rotation = Instant::now();
    let mut seed_pass: Option<Instant> = None;
    let mut seed_scan = queue::SeedScan::default();
    // When a payload write last found the disk full, and why downloads wait
    // for room, read again every few seconds.
    let full_at = Arc::new(AtomicU64::new(0));
    let mut full_seen = 0;
    let mut room_checked: Option<Instant> = None;
    let mut short_of_room: Option<String> = None;
    // Where the transfers' files are, once a removal has files to delete.
    let mut places = removal::Places::default();
    let mut tuned = policy.tuning.revision();
    while !stop.load(Ordering::Acquire) {
        // New limits apply from this turn: the seed queue scans again, the
        // free space is read again, and downloads over a lowered limit wait.
        if policy.tuning.revision() != tuned {
            tuned = policy.tuning.revision();
            policy.tuning.apply_to(&mut config);
            seed_scan = queue::SeedScan::default();
            room_checked = None;
        }
        if policy.network.generation().is_err() {
            // Keep controls and verified data available for a new protected
            // engine; generation loss is not a failed transfer.
            thread::park_timeout(Duration::from_millis(30));
            continue;
        }
        if index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned".to_owned())
            .and_then(|catalog| catalog.revision())
            .is_err()
        {
            stop.store(true, Ordering::Release);
            break;
        }
        let mut n = 0;
        while n < workers.len() {
            if workers[n].is_finished() {
                let handle = workers.swap_remove(n);
                let _ = handle.join();
            } else {
                n += 1;
            }
        }
        if let Ok(mut map) = jobs.lock() {
            if let Err(error) =
                policy
                    .seed_queue
                    .advance(&index, &mut seed_scan, admission.as_ref())
            {
                crate::error!("Could not read seed queue: {error}");
                stop.store(true, Ordering::Release);
                break;
            }
            for job in map.values_mut() {
                let queued = policy.seed_queue.waiting(config.seed, job);
                if queued != job.seed_queued {
                    if queued {
                        settle_seed_clock(job);
                        job.cancel.store(true, Ordering::Release);
                    } else if !job.paused
                        && !job.control.user_paused
                        && !job.retiring
                        && !job.failed
                        && !job.control.seed_limited
                    {
                        job.cancel = Arc::new(AtomicBool::new(false));
                    }
                    job.seed_queued = queued;
                }
            }
            if let Err(error) = trim_jobs(&config, &mut map, config.resident(32)) {
                crate::warn!("Could not retire indexed transfer: {error}");
            }
            // Rotation only makes room: when every retained seed fits in the
            // working set, retiring them would only reverify their data. With
            // no seed queue limit, every seed stays loaded and none rotates.
            let seeds_waiting = config.max_seeding != 0
                && (seed_cursor.is_some() || map.len() >= config.resident(32));
            if config.seed && seeds_waiting && seed_rotation.elapsed() >= Duration::from_secs(30) {
                // Retire a bounded seed window. Existing peer/announcement guards
                // pin jobs until cancellation has drained their activity.
                let ids: Vec<_> = map
                    .iter()
                    .filter(|(_, j)| j.status.ready && !j.running && j.upload_reserved == 0)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    if let Some(job) = map.get_mut(&id) {
                        settle_seed_clock(job);
                        job.retiring = true;
                        job.cancel.store(true, Ordering::Release);
                    }
                }
                seed_rotation = Instant::now();
            }
            let retired: Vec<_> = map
                .iter()
                .filter(|(_, j)| {
                    j.retiring
                        && !j.running
                        && j.upload_reserved == 0
                        && j.cross_seed
                            .as_ref()
                            .is_none_or(|reuse| Arc::strong_count(&reuse.activity) == 1)
                        && Arc::strong_count(&j.cancel) == 1
                        && !j.dht_in_flight
                        && j.announcements
                            .values()
                            .all(|a| !a.in_flight && (!a.started || a.stopped))
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in retired {
                if let Some(mut job) = map.remove(&id) {
                    let added = job.check.folder.is_some();
                    if added && job.removing == Some(true) {
                        // Before the transfer is forgotten: an interruption
                        // leaves it paused, to be removed again, and no file
                        // that no transfer lists.
                        let context = (&config, &*index);
                        match places.delete(context, &map, &policy.mode, &job) {
                            Ok(files) => crate::info!("Files of removed transfer {id}: {files}"),
                            Err(error) => {
                                crate::warn!("Could not remove transfer {id}: {error}");
                                job.removing = None;
                                job.retiring = false;
                                job.status.message = error;
                                map.insert(id, job);
                                continue;
                            }
                        }
                    }
                    let result = match job.removing {
                        Some(delete_files) => forget(&config, &index, &id, delete_files && !added)
                            .inspect(|()| places.forget(&id)),
                        None => persist_control(&config, &mut job),
                    };
                    if let Err(error) = result {
                        crate::warn!("Could not retire transfer {id}: {error}");
                        map.insert(id, job);
                    }
                }
            }
            let candidates = index
                .lock()
                .map_err(|_| "Native transfer index lock is poisoned".to_owned())
                .and_then(|mut catalog| {
                    // Refresh the leading window on every scheduling turn so
                    // completed jobs cannot leave holes in priority/FIFO order.
                    // Index pages are bounded, so a wide window takes several.
                    let window = config.resident(32);
                    let (mut head, mut after) =
                        catalog.queue_page(None, window.min(crate::inventory::MAX_PAGE_ROWS))?;
                    while head.len() < window
                        && let Some(cursor) = after.take()
                    {
                        let (page, next) = catalog.queue_page(
                            Some(&cursor),
                            (window - head.len()).min(crate::inventory::MAX_PAGE_ROWS),
                        )?;
                        head.extend(page);
                        after = next;
                    }
                    let (tail, next) = catalog.queue_page(queue_cursor.as_deref(), 32)?;
                    let mut present: BTreeSet<_> = head.iter().cloned().collect();
                    head.extend(tail.into_iter().filter(|id| present.insert(id.clone())));
                    if !stop.load(Ordering::Acquire) {
                        catalog.finish_backlog_pass(crate::store::now())?;
                    }
                    Ok((head, next))
                });
            match candidates {
                Ok((ids, next)) => {
                    queue_cursor = next;
                    let mut loaded = working(&config, &map);
                    for id in ids {
                        if loaded >= config.resident(64) {
                            break;
                        }
                        if let std::collections::btree_map::Entry::Vacant(slot) =
                            map.entry(id.clone())
                        {
                            match indexed_job(&config, &index, &id, &policy.tuning.defaults()) {
                                Ok(mut job) => {
                                    job.seed_queued = policy.seed_queue.waiting(config.seed, &job);
                                    if job.seed_queued {
                                        job.cancel.store(true, Ordering::Release);
                                    }
                                    slot.insert(job);
                                    loaded += 1;
                                }
                                Err(error) => {
                                    crate::error!("Could not load indexed transfer: {error}");
                                    if let Ok(mut catalog) = index.lock() {
                                        let _ = catalog.mark_failed(&id, &error);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(error) => crate::error!("Could not read indexed queue: {error}"),
            }
            // With no seed queue limit, every seed is loaded: a page per turn,
            // and a pass every 30 seconds for those it could not load yet.
            let unqueued = config.max_seeding == 0;
            let pass_due =
                seed_cursor.is_some() || seed_pass.is_none_or(|at| at.elapsed() >= SEED_PASS);
            let room = if !unqueued {
                config.resident(32).saturating_sub(map.len()).min(32)
            } else if pass_due {
                32
            } else {
                0
            };
            if config.seed && room > 0 {
                let candidates = index
                    .lock()
                    .map_err(|_| "Native transfer index lock is poisoned".to_owned())
                    .and_then(|mut catalog| catalog.seeds_page(seed_cursor.as_deref(), room));
                match candidates {
                    Ok((ids, next)) => {
                        if next.is_none() {
                            seed_pass = Some(Instant::now());
                        }
                        seed_cursor = next;
                        let mut loaded = working(&config, &map);
                        for id in ids {
                            if let std::collections::btree_map::Entry::Vacant(slot) =
                                map.entry(id.clone())
                            {
                                match indexed_job(&config, &index, &id, &policy.tuning.defaults()) {
                                    Ok(mut job) => {
                                        // A seed to verify again waits for room.
                                        if unqueued && !pinned(&config, &job) {
                                            if loaded >= config.resident(32) {
                                                continue;
                                            }
                                            loaded += 1;
                                        }
                                        job.seed_queued =
                                            policy.seed_queue.waiting(config.seed, &job);
                                        if job.seed_queued {
                                            job.cancel.store(true, Ordering::Release);
                                        }
                                        slot.insert(job);
                                    }
                                    Err(error) => {
                                        crate::error!("Could not load retained seed: {error}");
                                        if let Ok(mut catalog) = index.lock() {
                                            let _ = catalog.mark_failed(&id, &error);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => crate::error!("Could not read indexed seeds: {error}"),
                }
            }
        }
        if let Ok(mut map) = jobs.lock() {
            for (id, job) in map.iter_mut() {
                if !job.admitted {
                    job.admitted = admit(admission.as_ref(), id, job);
                }
            }
        }
        // A write that just found the disk full holds downloads at once.
        let full = full_at.load(Ordering::Acquire);
        if full != full_seen || room_checked.is_none_or(|at| at.elapsed() >= ROOM_CHECK) {
            full_seen = full;
            room_checked = Some(Instant::now());
            short_of_room = download_room(&config, full);
        }
        if let Some(reason) = &short_of_room
            && let Ok(mut map) = jobs.lock()
        {
            // Downloads stop for room: verified data and seeding stay, and
            // they start again once there is room.
            for job in map.values_mut().filter(|job| waits_for_room(job)) {
                if job.running {
                    job.cancel.store(true, Ordering::Release);
                }
                if job.status.message != *reason {
                    job.status.message.clone_from(reason);
                }
            }
        }
        if workers.len() > config.download_slots()
            && let Ok(mut jobs) = jobs.lock()
        {
            queue_excess(&mut jobs, config.download_slots());
        }
        if workers.len() < config.download_slots() {
            let fetch = policy.mode.fetch;
            let selected = jobs.lock().ok().and_then(|mut jobs| {
                // One check reads the disk at a time, as in a torrent client.
                let checking = jobs.values().any(|j| j.running && j.check.checking);
                let id = jobs
                    .iter()
                    .filter(|(_, j)| {
                        let runnable = j.admitted
                            && !j.persistence_failed.load(Ordering::Acquire)
                            && !j.retiring
                            && !j.seed_queued
                            && !j.running
                            && !j.paused
                            && !j.control.user_paused
                            && !j.failed;
                        if !runnable {
                            return false;
                        }
                        // A torrent added to seed only never downloads.
                        let fetch = check::fetches(j, fetch);
                        if check::due(j, fetch) {
                            return !checking;
                        }
                        // A seed-only client verifies cross-seeds that download nothing.
                        !j.check.held
                            && (fetch || j.cross_seed.as_ref().is_some_and(|r| !r.downloads()))
                            && (short_of_room.is_none() || !waits_for_room(j))
                            && ((!j.status.ready && !j.status.selected_ready)
                                || (j.needs_rehash && config.seed && !j.control.seed_limited))
                    })
                    .min_by(|(aid, a), (bid, b)| {
                        b.control
                            .priority
                            .cmp(&a.control.priority)
                            .then_with(|| a.control.queue_order.cmp(&b.control.queue_order))
                            .then_with(|| aid.cmp(bid))
                    })
                    .map(|(id, _)| id.clone())?;
                let job = jobs.get_mut(&id)?;
                job.check.checking = check::due(job, fetch);
                if job.needs_rehash {
                    job.needs_rehash = false;
                    job.status.ready = false;
                    job.status.selected_ready = false;
                    job.status.available_files.clear();
                    job.status.progress = 0.0;
                    job.status.message = "Verifying persisted data".into();
                }
                if job.check.checking {
                    job.status.message = "Checking files".into();
                }
                job.running = true;
                if job.cancel.load(Ordering::Acquire) {
                    job.cancel.store(true, Ordering::Release);
                    job.cancel = Arc::new(AtomicBool::new(false));
                }
                Some((id, job.cancel.clone()))
            });
            if let Some((id, st)) = selected {
                let cfg = config.clone();
                let js = jobs.clone();
                let policy = policy.clone();
                let started = id.clone();
                let full = full_at.clone();
                // With no limit on downloads, the system can refuse a thread:
                // the download then waits for a later turn.
                let spawned = thread::Builder::new().spawn(move || {
                    if let Err(error) = download(&cfg, &js, &st, &id, &policy)
                        && let Ok(mut jobs) = js.lock()
                        && let Some(job) = jobs.get_mut(&id)
                        && !job.paused
                        && !st.load(Ordering::Acquire)
                        && Arc::ptr_eq(&job.cancel, &st)
                    {
                        if crate::disk::waits(&error) {
                            // A full disk is not this transfer's fault: every
                            // download waits for room, and resumes with it.
                            full.store(crate::store::now(), Ordering::Release);
                            job.status.message = error;
                        } else if policy.network.generation().is_ok() {
                            job.failed = true;
                            job.status.message = error;
                        } else {
                            job.status.message =
                                "Torrent network unavailable; waiting for recovery".into();
                        }
                    }
                    if let Ok(mut jobs) = js.lock()
                        && let Some(job) = jobs.get_mut(&id)
                    {
                        job.running = false;
                        job.check.checking = false;
                    }
                });
                match spawned {
                    Ok(worker) => workers.push(worker),
                    Err(_) => {
                        if let Ok(mut jobs) = jobs.lock()
                            && let Some(job) = jobs.get_mut(&started)
                        {
                            job.running = false;
                            job.check.checking = false;
                        }
                    }
                }
            }
        }
        let mut index = 0;
        while index < announcements.len() {
            if announcements[index].is_finished() {
                let handle = announcements.swap_remove(index);
                let _ = handle.join();
            } else {
                index += 1;
            }
        }
        enum DiscoveryTask {
            Tracker(AnnounceTask),
            Dht(DhtTask),
        }
        while announcements.len() < config.download_slots().min(4) {
            let fetch = policy.mode.fetch;
            let task = if dht_turn {
                select_seed_dht(&config, &jobs, &mut dht_cursor)
                    .map(DiscoveryTask::Dht)
                    .or_else(|| {
                        select_announce_with(&config, &jobs, &mut tracker_cursor, fetch)
                            .map(DiscoveryTask::Tracker)
                    })
            } else {
                select_announce_with(&config, &jobs, &mut tracker_cursor, fetch)
                    .map(DiscoveryTask::Tracker)
                    .or_else(|| {
                        select_seed_dht(&config, &jobs, &mut dht_cursor).map(DiscoveryTask::Dht)
                    })
            };
            let Some(task) = task else { break };
            // A client closing, for a restart or new settings, cancels every
            // transfer: no reason to tell the trackers it stopped. The client
            // opened next takes over the saved schedule as the same peer, and
            // a `stopped` would make it wait out each tracker's min interval.
            if stop.load(Ordering::Acquire) {
                break;
            }
            dht_turn = !dht_turn;
            let jobs = jobs.clone();
            let port = config.listen_port;
            let policy = policy.clone();
            announcements.push(thread::spawn(move || {
                let network = &*policy.network;
                match task {
                    DiscoveryTask::Tracker(task) => {
                        announce(network, task, port, &policy.identities, &jobs)
                    }
                    DiscoveryTask::Dht(task) => announce_seed_dht(network, task, port, &jobs),
                }
            }));
        }
        let flush = if let Ok(mut map) = jobs.lock() {
            let defaults = policy.tuning.defaults();
            for job in map.values_mut() {
                apply_seed_limits(job, &config, &defaults);
            }
            // Byte counters and progress change every second while a transfer
            // moves, and on macOS each durable sync also flushes the disk cache
            // full of downloaded data: saving them every second kept this lock
            // in flushes for about half of each second. Commands are saved when
            // given, `Client::drop` saves everything on shutdown, and verified
            // pieces are found again on restart.
            // A loaded seed that moved no byte only adds seeding time: it is
            // saved less often, since every seed may be loaded.
            let all = flushed_all.elapsed() >= IDLE_FLUSH;
            (flushed.elapsed() >= Duration::from_secs(30)).then(|| {
                if all {
                    flushed_all = Instant::now();
                }
                map.iter()
                    .filter(|(_, job)| all || !pinned(&config, job) || moved(job))
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>()
            })
        } else {
            None
        };
        if let Some(ids) = flush {
            // One job per lock hold: each save is several durable syncs, and
            // peer workers, inbound peers and status calls need this lock.
            for id in ids {
                if let Ok(mut map) = jobs.lock()
                    && let Some(job) = map.get_mut(&id)
                    && persist_control(&config, job).is_err()
                {
                    job.failed = true;
                    job.cancel.store(true, Ordering::Release);
                    job.status.message = "Could not persist native transfer controls".into();
                }
            }
            // A tracker's answer changes no control: a seed that moved no byte
            // keeps its schedule for the next start without being saved whole.
            let announced: Vec<String> = match jobs.lock() {
                Ok(map) => map
                    .iter()
                    .filter(|(_, job)| job.kept_announces.changed)
                    .map(|(id, _)| id.clone())
                    .collect(),
                Err(_) => Vec::new(),
            };
            for id in announced {
                if let Ok(mut map) = jobs.lock()
                    && let Some(job) = map.get_mut(&id)
                {
                    schedule::save(&config, job);
                }
            }
            flushed = Instant::now();
        }
        thread::park_timeout(Duration::from_millis(30));
    }
    if let Ok(jobs) = jobs.lock() {
        for job in jobs.values() {
            job.cancel.store(true, Ordering::Release);
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
    for announcement in announcements {
        let _ = announcement.join();
    }
}
fn update(
    context: (&Jobs, &AtomicBool),
    id: &str,
    meta: Option<&Meta>,
    progress: f64,
    ready: bool,
    message: &str,
    config: &DownloadConfig,
) -> Result<()> {
    let (jobs, stop) = context;
    let mut jobs = jobs
        .lock()
        .map_err(|_| "BitTorrent state lock is poisoned")?;
    let job = jobs.get_mut(id).ok_or("Download no longer exists")?;
    if job.paused
        || job.control.user_paused
        || stop.load(Ordering::Acquire)
        || !std::ptr::eq(&*job.cancel, stop)
    {
        return Err("Download interrupted".into());
    }
    let base = job_base(config, job);
    let completed = ready && !job.status.ready;
    job.status.progress = progress;
    job.status.ready = ready;
    if ready {
        job.status.selected_ready = true;
    }
    job.status.message = message.to_owned();
    if let Some(meta) = meta {
        if job.meta.is_none() || ready {
            job.meta = Some(Arc::new(meta.clone()));
            job.piece_order = Arc::new(piece_order(meta, &job.control.file_priorities));
            job.status.files = meta
                .files
                .iter()
                .filter(|f| !f.padding)
                .map(|f| base.join(&f.path))
                .collect();
        }
        job.source.v1 = meta.v1;
        job.source.v2 = meta.v2;
    }
    if ready {
        job.status.available_files = job.status.files.clone();
    }
    // The seed queue reads readiness from the index: save a completion now
    // rather than at the next periodic save, up to 30 seconds later.
    if completed {
        persist_index(job)?;
    }
    Ok(())
}

fn merge_peers(addresses: &mut BTreeSet<SocketAddr>, peers: impl IntoIterator<Item = SocketAddr>) {
    merge_peers_kept(addresses, peers, |_| false);
}

fn merge_peers_kept(
    addresses: &mut BTreeSet<SocketAddr>,
    peers: impl IntoIterator<Item = SocketAddr>,
    keep: impl Fn(&SocketAddr) -> bool,
) {
    for peer in peers {
        if peer.port() == 0
            || peer.ip().is_unspecified()
            || peer.ip().is_multicast()
            || addresses.contains(&peer)
        {
            continue;
        }
        if addresses.len() >= 1024 {
            // Fresh hints must not be blocked by a full set of stale peers.
            let Some(old) = addresses.iter().find(|address| !keep(address)).copied() else {
                continue;
            };
            addresses.remove(&old);
        }
        addresses.insert(peer);
    }
}
fn download(
    config: &DownloadConfig,
    jobs: &Jobs,
    stop: &AtomicBool,
    id: &str,
    policy: &PolicyRuntime,
) -> Result<()> {
    let (seed_only, checking, kept, identity) = {
        let jobs = jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        let job = jobs.get(id).ok_or("Download no longer exists")?;
        let identity = job.identity(id, &policy.identities);
        (
            job.cross_seed.is_some(),
            job.check.checking,
            job.check.seed_only,
            identity,
        )
    };
    // A check reads local files only.
    if checking {
        return check::run((config, jobs, stop, id), policy);
    }
    // A torrent added to seed only is never run to download.
    if kept {
        return Err(check::SEED_ONLY_MISSING.into());
    }
    policy.network.publication()?;
    if seed_only {
        return cross_seed::verify((config, jobs, stop, id), &identity, policy);
    }
    let full = jobs
        .lock()
        .map_err(|_| "BitTorrent state lock is poisoned")?
        .get(id)
        .ok_or("Download no longer exists")?
        .control
        .file_selection
        == FileSelection::All;
    if config.max_peers == 1 && full {
        download_sequential(config, jobs, stop, id, &identity, policy)
    } else {
        parallel::download(config, jobs, stop, id, &identity, policy)
    }
}

fn download_sequential(
    config: &DownloadConfig,
    jobs: &Jobs,
    stop: &AtomicBool,
    id: &str,
    identity: &identity::Identity,
    policy: &PolicyRuntime,
) -> Result<()> {
    let (mut source, mut meta, counters, base, own) = {
        let jobs = jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        let job = jobs.get(id).ok_or("Download no longer exists")?;
        (
            job.source.clone(),
            job.meta.as_ref().map(|m| (**m).clone()),
            job.counters.clone(),
            job_base(config, job),
            job.check.folder.is_none(),
        )
    };
    prepare_base(&base, own)?;
    let mut have = Vec::new();
    let mut scanned = false;
    let mut addresses: BTreeSet<SocketAddr> = source
        .peer_addresses(&*policy.network, Instant::now() + Duration::from_secs(20))?
        .into_iter()
        .collect();
    let hash = source.wire_hash();
    let v2_wire = source.v1.is_none();
    let mut next_dht = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if let Some(m) = &meta {
            if !scanned {
                let fresh = prepare_selected_files(m, &base, stop, None, |files| {
                    if own {
                        return Ok(());
                    }
                    check::record_made(config, id, files)
                })?;
                have = verify_existing(m, &base, stop, &fresh);
                counters.verified.store(
                    have.iter()
                        .enumerate()
                        .filter(|(_, v)| **v)
                        .map(|(i, _)| verified_piece_bytes(m, i))
                        .sum(),
                    Ordering::Relaxed,
                );
                counters
                    .selected_left
                    .store(UNKNOWN_LEFT, Ordering::Relaxed);
                scanned = true;
            }
            let done = have.iter().filter(|v| **v).count();
            let progress = if m.count() == 0 {
                1.0
            } else {
                done as f64 / m.count() as f64
            };
            update(
                (jobs, stop),
                id,
                Some(m),
                progress,
                false,
                "Download in progress",
                config,
            )?;
            if done == m.count() {
                let mut complete = meta.take().ok_or("Missing metadata")?;
                authenticate_v2(&mut complete, &base, stop)?;
                sync_files(&complete, &base, stop)?;
                let _publication = policy.network.publication()?;
                persist_meta(config, id, &complete)?;
                check::record_complete(config, id, &complete, &base);
                update(
                    (jobs, stop),
                    id,
                    Some(&complete),
                    1.0,
                    true,
                    "Download verified and available",
                    config,
                )?;
                return Ok(());
            }
        }
        let private = meta.as_ref().is_some_and(|m| m.private);
        let known = meta.is_some();
        if let Ok(jobs) = jobs.lock()
            && let Some(job) = jobs.get(id)
        {
            merge_peers(&mut addresses, job.tracker_peers.iter().copied());
        }
        // Tracker/direct hints suppress discovery until privacy is known.
        if Instant::now() >= next_dht
            && config.dht
            && !private
            && (known || (source.trackers.is_empty() && source.peers.is_empty()))
        {
            let peers = discovery::dht_lookup(
                &*policy.network,
                &hash,
                config.listen_port,
                known,
                stop,
                &[],
            )
            .unwrap_or_default();
            next_dht = Instant::now()
                + if peers.is_empty() {
                    discovery::DHT_RETRY
                } else {
                    Duration::from_secs(60)
                };
            merge_peers(&mut addresses, peers);
        }
        let peers: Vec<_> = addresses.iter().copied().take(1000).collect();
        if let Ok(mut jobs) = jobs.lock()
            && let Some(job) = jobs.get_mut(id)
        {
            job.peers = peers.clone();
        }
        let mut advanced = false;
        for address in peers {
            if stop.load(Ordering::Relaxed) {
                return Err("Download interrupted".into());
            }
            let mut peer = match wire::Peer::connect(
                address,
                &hash,
                &identity.peer_id,
                wire::PeerSettings {
                    meta: meta.as_ref(),
                    port: config.listen_port,
                    pex: config.pex,
                    client_name: &identity.client_name,
                    v2_wire,
                    counters: counters.clone(),
                    download_gate: policy.download.clone(),
                    local_download_gate: jobs
                        .lock()
                        .map_err(|_| "BitTorrent state lock is poisoned")?
                        .get(id)
                        .ok_or("Download no longer exists")?
                        .download_gate
                        .clone(),
                    network: &*policy.network,
                    serving: None,
                },
            ) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if meta.is_none() {
                match peer.metadata(source.v1, source.v2, stop) {
                    Ok(m) => {
                        let publication = policy.network.publication()?;
                        let untrusted_private =
                            m.private && source.trackers.is_empty() && source.peers.is_empty();
                        source.v1 = m.v1;
                        source.v2 = m.v2;
                        source.trackers.extend(m.trackers.clone());
                        persist_meta(config, id, &m)?;
                        let fresh = prepare_files(&m, &base, stop)?;
                        have = verify_existing(&m, &base, stop, &fresh);
                        counters.verified.store(
                            have.iter()
                                .enumerate()
                                .filter(|(_, v)| **v)
                                .map(|(i, _)| verified_piece_bytes(&m, i))
                                .sum(),
                            Ordering::Relaxed,
                        );
                        counters
                            .selected_left
                            .store(UNKNOWN_LEFT, Ordering::Relaxed);
                        peer.pex_allowed = config.pex && !m.private;
                        update(
                            (jobs, stop),
                            id,
                            Some(&m),
                            if m.count() == 0 {
                                1.0
                            } else {
                                have.iter().filter(|present| **present).count() as f64
                                    / m.count() as f64
                            },
                            false,
                            "Torrent metadata authenticated",
                            config,
                        )?;
                        drop(publication);
                        if peer.extensions {
                            let port = config.listen_port;
                            let name = &identity.client_name;
                            wire::write_message(
                                &mut *peer.stream,
                                20,
                                &wire::extended_handshake(Some(&m), port, config.pex, name),
                                Some(stop),
                            )?;
                        }
                        meta = Some(m);
                        scanned = true;
                        advanced = true;
                        if untrusted_private {
                            addresses.clear();
                            break;
                        }
                    }
                    Err(_) => continue,
                }
            }
            let Some(m) = meta.as_mut() else { continue };
            let mut completed = have.iter().filter(|v| **v).count();
            // Read the current order before each piece, so priority changes
            // take effect after the in-flight piece without skipping any file.
            loop {
                let order = {
                    let mut map = jobs
                        .lock()
                        .map_err(|_| "BitTorrent state lock is poisoned")?;
                    let job = map.get_mut(id).ok_or("Download no longer exists")?;
                    if job.piece_order.len() != m.count() {
                        job.piece_order = Arc::new(piece_order(m, &job.control.file_priorities));
                    }
                    job.piece_order.clone()
                };
                let Some(i) = order.iter().copied().find(|i| {
                    !have[*i]
                        && (peer.bitfield.is_empty()
                            || (*i / 8 < peer.bitfield.len()
                                && peer.bitfield[*i / 8] & (0x80 >> (*i % 8)) != 0))
                }) else {
                    break;
                };
                match peer.fetch_piece(m, i, &mut |_| None, stop) {
                    Ok(data) => {
                        let _publication = policy.network.publication()?;
                        write_piece(m, &base, i, &data)?;
                        have[i] = true;
                        counters
                            .verified
                            .fetch_add(verified_piece_bytes(m, i), Ordering::Relaxed);
                        advanced = true;
                        completed += 1;
                        update(
                            (jobs, stop),
                            id,
                            Some(m),
                            completed as f64 / m.count() as f64,
                            false,
                            "Download in progress",
                            config,
                        )?;
                    }
                    Err(_) => break,
                }
            }
            if config.pex && !m.private {
                merge_peers(&mut addresses, peer.discovered);
            }
            if have.iter().all(|v| *v) {
                break;
            }
        }
        if !advanced {
            update(
                (jobs, stop),
                id,
                meta.as_ref(),
                if have.is_empty() {
                    0.0
                } else {
                    have.iter().filter(|v| **v).count() as f64 / have.len() as f64
                },
                false,
                "Searching for available peers",
                config,
            )?;
            for _ in 0..20 {
                if stop.load(Ordering::Relaxed) {
                    return Err("Download interrupted".into());
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Err("Download interrupted".into())
}

fn prepare_files(meta: &Meta, base: &Path, stop: &AtomicBool) -> Result<Vec<bool>> {
    prepare_selected_files(meta, base, stop, None, |_| Ok(()))
}
/// Creates and sizes the files, and says which held no byte before: their
/// pieces are zeros and need no reading. `made` is told the inode of each of
/// those files, before they get their size and again if that changed it.
fn prepare_selected_files(
    meta: &Meta,
    base: &Path,
    stop: &AtomicBool,
    selected: Option<&[bool]>,
    made: impl Fn(&BTreeMap<usize, u64>) -> Result<()>,
) -> Result<Vec<bool>> {
    let mut fresh = vec![false; meta.files.len()];
    let mut empty = BTreeMap::new();
    let mut opened = Vec::new();
    let mut identities = BTreeSet::new();
    for (index, f) in meta.files.iter().enumerate() {
        if stop.load(Ordering::Acquire) {
            return Err("Download interrupted".into());
        }
        if f.padding || selected.is_some_and(|files| !files[index]) {
            continue;
        }
        let path = confined(base, &f.path)?;
        // A file shared with another path keeps its data and its size: its
        // pieces are verified, and it is never opened for writing.
        if let Some(metadata) = shared_file(&path)? {
            use std::os::unix::fs::MetadataExt;
            if metadata.len() != f.length {
                return Err(SHARED.into());
            }
            if !identities.insert((metadata.dev(), metadata.ino())) {
                return Err("Torrent payload paths alias the same file".into());
            }
            continue;
        }
        inspect_media_file(&path)?;
        if let Some(parent) = path.parent() {
            let relative = parent
                .strip_prefix(base)
                .map_err(|_| "File path is outside the download directory")?;
            let mut current = base.to_path_buf();
            for part in relative.components() {
                current.push(part);
                if current.exists() {
                    let m = fs::symlink_metadata(&current)
                        .map_err(|_| "Media directory is inaccessible")?;
                    if !m.is_dir() || m.file_type().is_symlink() {
                        return Err("Special media directories are not allowed".into());
                    }
                } else {
                    storage::during(Root::Downloads, || fs::create_dir(&current))
                        .map_err(|_| "Could not create media directory")?;
                }
            }
        }
        let mut options = crate::store::private_options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = storage::during(Root::Downloads, || options.open(&path))
            .map_err(|_| "Could not open media file")?;
        let metadata = file.metadata().map_err(|_| "Media file is inaccessible")?;
        if !metadata.is_file() {
            return Err("Special media files are not allowed".into());
        }
        use std::os::unix::fs::MetadataExt;
        if !identities.insert((metadata.dev(), metadata.ino())) {
            return Err("Torrent payload paths alias the same file".into());
        }
        let length = metadata.len();
        fresh[index] = length == 0;
        if length == 0 {
            empty.insert(index, metadata.ino());
        }
        // Closed again at once: a torrent may list more files than this
        // process may hold open. Each one is reopened to be resized.
        if length != f.length {
            opened.push((index, path, metadata, f.length));
        }
    }
    made(&empty)?;
    // Some file systems give a file another inode with its first byte.
    let mut moved = BTreeMap::new();
    // No payload is resized until every opened path has a distinct identity.
    let mut resize = |(index, path, inspected, expected): (usize, PathBuf, fs::Metadata, u64)| {
        if stop.load(Ordering::Acquire) {
            return Err("Download interrupted".into());
        }
        let file = crate::store::private_options()
            .write(true)
            .open(&path)
            .map_err(|_| "Could not open media file")?;
        let reopened = file.metadata().map_err(|_| "Media file is inaccessible")?;
        if !crate::store::same_inode(&inspected, &reopened) {
            return Err("Media file changed while it was prepared".into());
        }
        file.set_len(expected)
            .map_err(|error| write_error(&error, "Could not resize media file"))?;
        if let Some(inode) = empty.get(&index) {
            let sized = file.metadata().map_err(|_| "Media file is inaccessible")?;
            let sized = std::os::unix::fs::MetadataExt::ino(&sized);
            if sized != *inode {
                moved.insert(index, sized);
            }
        }
        Ok(())
    };
    let resized: Result<()> = opened.into_iter().try_for_each(&mut resize);
    let recorded = made(&moved);
    resized.and(recorded).map(|()| fresh)
}

/// Which pieces the files on disk already hold, hashed on every core. A piece
/// that touches a file created empty holds zeros and is not read.
fn verify_existing(meta: &Meta, base: &Path, stop: &AtomicBool, fresh: &[bool]) -> Vec<bool> {
    let count = meta.count();
    let piece_length = meta.piece_length as u64;
    let mut skip = vec![false; count];
    for (file, _) in meta
        .files
        .iter()
        .zip(fresh)
        .filter(|(f, fresh)| **fresh && f.length > 0)
    {
        let first = (file.offset / piece_length) as usize;
        let last = ((file.offset + file.length - 1) / piece_length) as usize;
        for flag in &mut skip[first.min(count)..(last + 1).min(count)] {
            *flag = true;
        }
    }
    let next = AtomicUsize::new(0);
    let have: Vec<AtomicBool> = (0..count).map(|_| AtomicBool::new(false)).collect();
    // Each thread reads one piece in parts; eight saturate a disk.
    let threads = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8);
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count || stop.load(Ordering::Acquire) {
                        break;
                    }
                    let held = !skip[index]
                        && (meta.pieces[index].is_some() || meta.v2_pieces[index].is_some())
                        && piece_on_disk(meta, base, index);
                    have[index].store(held, Ordering::Relaxed);
                }
            });
        }
    });
    have.into_iter().map(AtomicBool::into_inner).collect()
}
/// Bytes read at once while a piece is hashed, compared or served: only a
/// download holds whole pieces, until it has verified them.
const CHUNK: usize = 1024 * 1024;

/// Passes bytes `span` of piece `index` to `sink` in order, at most `CHUNK` at
/// a time. `open` gives each file they overlap and what a short read of it
/// means; padding reads as zeros, as does a byte no file holds.
fn stream_piece(
    meta: &Meta,
    index: usize,
    span: Range<usize>,
    mut open: impl FnMut(usize) -> Result<Option<(File, &'static str)>>,
    mut sink: impl FnMut(&[u8]),
) -> Result<()> {
    fn feed(
        mut length: u64,
        buffer: &mut [u8],
        mut read: impl FnMut(&mut [u8]) -> Result<()>,
        sink: &mut impl FnMut(&[u8]),
    ) -> Result<()> {
        while length > 0 {
            let n = length.min(buffer.len() as u64) as usize;
            read(&mut buffer[..n])?;
            sink(&buffer[..n]);
            length -= n as u64;
        }
        Ok(())
    }
    let zeros = |part: &mut [u8]| -> Result<()> {
        part.fill(0);
        Ok(())
    };
    let piece = index as u64 * meta.piece_length as u64;
    let (start, end) = (piece + span.start as u64, piece + span.end as u64);
    let mut buffer = vec![0; CHUNK.min(span.len())];
    let mut position = start;
    for (file, f) in meta.files.iter().enumerate() {
        if f.offset >= end || f.offset + f.length <= start {
            continue;
        }
        let a = start.max(f.offset);
        let b = end.min(f.offset + f.length);
        feed(a.saturating_sub(position), &mut buffer, zeros, &mut sink)?;
        let source = if f.padding { None } else { open(file)? };
        match source {
            None => feed(b - a, &mut buffer, zeros, &mut sink)?,
            Some((mut reader, short)) => {
                let offset = SeekFrom::Start(a - f.offset);
                reader.seek(offset).map_err(|_| short)?;
                let read = |part: &mut [u8]| -> Result<()> {
                    reader.read_exact(part).map_err(|_| short.into())
                };
                feed(b - a, &mut buffer, read, &mut sink)?;
            }
        }
        position = b;
    }
    feed(end.saturating_sub(position), &mut buffer, zeros, &mut sink)
}
/// Opens the files of a transfer under `base` for `stream_piece`.
fn media_files(
    meta: &Meta,
    base: &Path,
) -> impl FnMut(usize) -> Result<Option<(File, &'static str)>> {
    move |index| {
        let path = confined(base, &meta.files[index].path)?;
        readable_media_file(&path)?;
        let file = storage::during(Root::Downloads, || File::open(path))
            .map_err(|_| "Could not read media file")?;
        Ok(Some((file, "Truncated media read")))
    }
}
/// Whether piece `index` of the files under `base` matches its hashes.
fn piece_on_disk(meta: &Meta, base: &Path, index: usize) -> bool {
    let mut hash = meta.hasher(index);
    let read = stream_piece(
        meta,
        index,
        0..meta.piece_size(index),
        media_files(meta, base),
        |part| hash.update(part),
    );
    read.is_ok() && hash.verify()
}
/// Bytes `span` of piece `index`, taken from a read of the whole piece that
/// verifies it; `None` when the piece does not match its hashes.
fn verified_span(
    meta: &Meta,
    index: usize,
    span: Range<usize>,
    open: impl FnMut(usize) -> Result<Option<(File, &'static str)>>,
) -> Result<Option<Vec<u8>>> {
    let mut hash = meta.hasher(index);
    let mut bytes = Vec::with_capacity(span.len());
    let mut at = 0;
    stream_piece(meta, index, 0..meta.piece_size(index), open, |part| {
        hash.update(part);
        let from = span.start.clamp(at, at + part.len());
        let to = span.end.clamp(from, at + part.len());
        bytes.extend_from_slice(&part[from - at..to - at]);
        at += part.len();
    })?;
    Ok(hash.verify().then_some(bytes))
}
/// Pieces a serving connection remembers as verified.
const SERVED: usize = 8;
/// The pieces a connection that serves blocks verified on disk. The first
/// block asked of a piece comes from the read that verifies the whole piece,
/// later ones are read alone: no connection holds a whole piece, and a peer
/// that fetches a piece block by block has it hashed once.
#[derive(Default)]
struct Served(VecDeque<usize>);
impl Served {
    fn block(
        &mut self,
        meta: &Meta,
        base: &Path,
        index: usize,
        span: Range<usize>,
    ) -> Result<Vec<u8>> {
        let length = span.len();
        let block = if self.0.contains(&index) {
            let mut block = Vec::with_capacity(length);
            stream_piece(meta, index, span, media_files(meta, base), |part| {
                block.extend_from_slice(part);
            })?;
            block
        } else {
            let Some(block) = verified_span(meta, index, span, media_files(meta, base))? else {
                return Err("Seeding data has been modified".into());
            };
            if self.0.len() == SERVED {
                self.0.pop_front();
            }
            self.0.push_back(index);
            block
        };
        if block.len() != length {
            return Err("Block request is out of bounds".into());
        }
        Ok(block)
    }
}
/// A failed payload write: on a full disk, the download waits for room
/// instead of failing.
fn write_error(error: &std::io::Error, otherwise: &str) -> String {
    if crate::disk::full(error) {
        crate::disk::full_message("of the download folder", error)
    } else {
        otherwise.into()
    }
}
/// Writes a piece that `Peer::fetch_piece` has already checked against `meta`;
/// hashing it again here would double the CPU cost of every download.
fn write_piece(meta: &Meta, base: &Path, index: usize, data: &[u8]) -> Result<()> {
    let start = index as u64 * meta.piece_length as u64;
    let end = start + data.len() as u64;
    for f in &meta.files {
        if f.offset >= end || f.offset + f.length <= start {
            continue;
        }
        let a = start.max(f.offset);
        let b = end.min(f.offset + f.length);
        let block = &data[(a - start) as usize..(b - start) as usize];
        if f.padding {
            if block.iter().any(|b| *b != 0) {
                return Err("Torrent padding is not zero".into());
            }
            continue;
        }
        let path = confined(base, &f.path)?;
        if shared_file(&path)?.is_some() {
            // Never written: a verified piece only needs the bytes it holds.
            let mut file = storage::during(Root::Downloads, || File::open(&path))
                .map_err(|_| "Could not read media file")?;
            let offset = SeekFrom::Start(a - f.offset);
            file.seek(offset).map_err(|_| SHARED)?;
            let mut held = vec![0; block.len().min(CHUNK)];
            for expected in block.chunks(CHUNK) {
                let held = &mut held[..expected.len()];
                file.read_exact(held).map_err(|_| SHARED)?;
                if *held != *expected {
                    return Err(SHARED.into());
                }
            }
            continue;
        }
        inspect_media_file(&path)?;
        let mut options = OpenOptions::new();
        options.write(true);
        let opened = storage::during(Root::Downloads, || options.open(path));
        let mut file = opened.map_err(|_| "Could not write media file")?;
        file.seek(SeekFrom::Start(a - f.offset))
            .and_then(|_| file.write_all(block))
            .map_err(|error| write_error(&error, "Could not write media file"))?;
    }
    Ok(())
}
fn sync_files(meta: &Meta, base: &Path, stop: &AtomicBool) -> Result<()> {
    sync_selected_files(meta, base, stop, None)
}
fn sync_selected_files(
    meta: &Meta,
    base: &Path,
    stop: &AtomicBool,
    selected: Option<&[bool]>,
) -> Result<()> {
    for (index, f) in meta.files.iter().enumerate() {
        if stop.load(Ordering::Acquire) {
            return Err("Download interrupted".into());
        }
        if !f.padding && selected.is_none_or(|files| files[index]) {
            let path = confined(base, &f.path)?;
            // Never written, so nothing to synchronize.
            if shared_file(&path)?.is_some() {
                continue;
            }
            inspect_media_file(&path)?;
            OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|f| crate::store::sync_file(&f))
                .map_err(|_| "Could not synchronize media files")?;
        }
    }
    File::open(base)
        .and_then(|f| crate::store::sync_file(&f))
        .map_err(|_| "Could not synchronize download")?;
    Ok(())
}
fn authenticate_v2(meta: &mut Meta, base: &Path, stop: &AtomicBool) -> Result<()> {
    authenticate_selected_v2(meta, base, stop, None)
}
fn authenticate_selected_v2(
    meta: &mut Meta,
    base: &Path,
    stop: &AtomicBool,
    selected: Option<&[bool]>,
) -> Result<()> {
    if meta.v2.is_none() {
        return Ok(());
    }
    for (index, f) in meta.files.iter().enumerate() {
        if selected.is_some_and(|files| !files[index]) {
            continue;
        }
        let Some(root) = f.root else { continue };
        let count = f.length.div_ceil(meta.piece_length as u64) as usize;
        let start = (f.offset / meta.piece_length as u64) as usize;
        let mut hashes = Vec::with_capacity(count);
        for i in 0..count {
            if stop.load(Ordering::Acquire) {
                return Err("Download interrupted".into());
            }
            let n = f
                .length
                .saturating_sub(i as u64 * meta.piece_length as u64)
                .min(meta.piece_length as u64) as usize;
            let blocks = if count == 1 {
                n.div_ceil(BLOCK).next_power_of_two()
            } else {
                meta.piece_length / BLOCK
            };
            let mut piece = metainfo::BlockHashes::new(n);
            let size = meta.piece_size(start + i);
            let files = media_files(meta, base);
            stream_piece(meta, start + i, 0..size, files, |part| piece.update(part))?;
            hashes.push(piece.root(blocks));
        }
        if metainfo::merkle_hashes(&hashes, metainfo::zero_hash(meta.piece_length / BLOCK)) != root
        {
            return Err("Downloaded data does not match its v2 root".into());
        }
        for (i, h) in hashes.into_iter().enumerate() {
            meta.v2_pieces[start + i] = Some(h);
        }
    }
    Ok(())
}
fn persist_meta(config: &DownloadConfig, id: &str, meta: &Meta) -> Result<()> {
    let mut top = BTreeMap::new();
    if !meta.trackers.is_empty() {
        top.insert(
            b"announce-list".to_vec(),
            Value::List(
                meta.trackers
                    .iter()
                    .map(|t| Value::List(vec![Value::Bytes(t.as_bytes().to_vec())]))
                    .collect(),
            ),
        );
    }
    let mut layers = BTreeMap::new();
    for f in &meta.files {
        let Some(root) = f.root else { continue };
        let n = f.length.div_ceil(meta.piece_length as u64) as usize;
        if n <= 1 {
            continue;
        }
        let start = (f.offset / meta.piece_length as u64) as usize;
        if meta.v2_pieces[start..start + n].iter().all(Option::is_some) {
            let bytes: Vec<u8> = meta.v2_pieces[start..start + n]
                .iter()
                .flatten()
                .flat_map(|h| h.iter().copied())
                .collect();
            layers.insert(root.to_vec(), Value::Bytes(bytes));
        }
    }
    if !layers.is_empty() {
        top.insert(b"piece layers".to_vec(), Value::Dict(layers));
    }
    let mut encoded = b"d".to_vec();
    let mut inserted = false;
    for (key, value) in top {
        if key.as_slice() > b"info" && !inserted {
            encoded.extend_from_slice(b"4:info");
            encoded.extend_from_slice(&meta.info);
            inserted = true;
        }
        encoded.extend(crate::bencode::encode(&Value::Bytes(key)));
        encoded.extend(crate::bencode::encode(&value));
    }
    if !inserted {
        encoded.extend_from_slice(b"4:info");
        encoded.extend_from_slice(&meta.info);
    }
    encoded.push(b'e');
    let path = config.state_dir.join(format!("{id}.torrent"));
    mkdir_private(&config.state_dir)?;
    match fs::symlink_metadata(&path) {
        Ok(inspected) => {
            private_state_file(&inspected)?;
            if inspected.len() == encoded.len() as u64 {
                let mut file = crate::store::open_inspected(&path, &inspected)
                    .map_err(|_| "Could not open persisted torrent metadata")?;
                private_state_file(
                    &file
                        .metadata()
                        .map_err(|_| "Could not inspect torrent metadata")?,
                )?;
                let mut buffer = [0; 8192];
                let mut unchanged = true;
                for chunk in encoded.chunks(buffer.len()) {
                    file.read_exact(&mut buffer[..chunk.len()])
                        .map_err(|_| "Could not read persisted torrent metadata")?;
                    if &buffer[..chunk.len()] != chunk {
                        unchanged = false;
                        break;
                    }
                }
                let after = fs::symlink_metadata(&path)
                    .map_err(|_| "Torrent metadata changed while reading")?;
                private_state_file(&after)?;
                if !crate::store::same_inode(&inspected, &after) {
                    return Err("Torrent metadata changed while reading".into());
                }
                if unchanged && after.len() == encoded.len() as u64 {
                    return Ok(());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Could not inspect torrent metadata".into()),
    }
    atomic_write(&path, &encoded)
}

fn listen_loop(
    listener: Box<dyn transport::NetworkListener>,
    mut config: DownloadConfig,
    jobs: Jobs,
    stop: Arc<AtomicBool>,
    policy: Arc<PolicyRuntime>,
    catalog: (Arc<Mutex<index::TransferIndex>>, Option<AdmissionGate>),
) {
    let (index, admission) = catalog;
    let mut peers: Vec<JoinHandle<()>> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let mut i = 0;
        while i < peers.len() {
            if peers[i].is_finished() {
                let h = peers.swap_remove(i);
                let _ = h.join();
            } else {
                i += 1;
            }
        }
        match listener.accept() {
            Ok((stream, address)) if peers.len() < 32 => {
                // A peer is served with the limits in force when it came.
                policy.tuning.apply_to(&mut config);
                let cfg = config.clone();
                let js = jobs.clone();
                let st = stop.clone();
                let policy = policy.clone();
                let index = index.clone();
                let admission = admission.clone();
                peers.push(thread::spawn(move || {
                    let _ = serve_peer(
                        (stream, address),
                        &cfg,
                        &js,
                        &st,
                        &policy,
                        (&index, admission.as_ref()),
                    );
                }));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::park_timeout(Duration::from_millis(20))
            }
            Err(_) => break,
        }
    }
    for peer in peers {
        let _ = peer.join();
    }
}
struct UploadReservation {
    jobs: Jobs,
    id: String,
    bytes: u64,
}
impl Drop for UploadReservation {
    fn drop(&mut self) {
        if let Ok(mut jobs) = self.jobs.lock()
            && let Some(job) = jobs.get_mut(&self.id)
        {
            job.upload_reserved = job.upload_reserved.saturating_sub(self.bytes);
        }
    }
}
fn peer_available(
    job: &mut Job,
    config: &DownloadConfig,
    defaults: &TransferPolicy,
    cancel: &Arc<AtomicBool>,
) -> Result<()> {
    apply_seed_limits(job, config, defaults);
    if job.persistence_failed.load(Ordering::Acquire) {
        return Err("Native transfer persistence is unavailable".into());
    }
    if !job.admitted {
        return Err("Transfer ownership has not been admitted".into());
    }
    if job.paused
        || job.seed_queued
        || job.control.user_paused
        || job.control.seed_limited
        || job.failed
        || job.check.held
        || cancel.load(Ordering::Acquire)
        || !Arc::ptr_eq(&job.cancel, cancel)
    {
        return Err("Torrent peer activity is suspended".into());
    }
    Ok(())
}
fn reserve_upload(
    jobs: &Jobs,
    id: &str,
    bytes: u64,
    config: &DownloadConfig,
    defaults: &TransferPolicy,
    cancel: &Arc<AtomicBool>,
) -> Result<UploadReservation> {
    let mut map = jobs
        .lock()
        .map_err(|_| "BitTorrent state lock is poisoned")?;
    let job = map.get_mut(id).ok_or("Unknown incoming torrent")?;
    peer_available(job, config, defaults, cancel)?;
    if !job.status.ready || !config.seed {
        return Err("Torrent payload is unavailable for seeding".into());
    }
    let reserved = job
        .upload_reserved
        .checked_add(bytes)
        .ok_or("Upload reservation overflow")?;
    if seed_budget(job, defaults).is_some_and(|limit| {
        u128::from(job.counters.uploaded.load(Ordering::Relaxed)) + u128::from(reserved)
            > u128::from(limit)
    }) {
        return Err("Block request exceeds the remaining seed payload budget".into());
    }
    job.upload_reserved = reserved;
    Ok(UploadReservation {
        jobs: jobs.clone(),
        id: id.into(),
        bytes,
    })
}
fn serve_peer(
    (mut stream, address): (Box<dyn crate::net::NetworkStream>, SocketAddr),
    config: &DownloadConfig,
    jobs: &Jobs,
    stop: &AtomicBool,
    policy: &PolicyRuntime,
    catalog: (&Arc<Mutex<index::TransferIndex>>, Option<&AdmissionGate>),
) -> Result<()> {
    let (index, admission) = catalog;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|_| "Could not configure TCP")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|_| "Could not configure TCP")?;
    let mut incoming = [0; 68];
    wire::read_exact_deadline(
        &mut stream,
        &mut incoming,
        Some(stop),
        Instant::now() + Duration::from_secs(5),
    )?;
    let plaintext =
        |incoming: &[u8; 68]| incoming[0] == 19 && &incoming[1..20] == b"BitTorrent protocol";
    if !plaintext(&incoming) {
        // Anything else may be an encrypted handshake for a torrent we hold.
        let deadline = Instant::now() + Duration::from_secs(10);
        let find = |marker: &[u8; 20]| {
            index
                .lock()
                .map_err(|_| "Native transfer index lock is poisoned")?
                .wire_matching(|wire| mse::torrent_marker(wire) == *marker)
        };
        let (encrypted, expected) = mse::respond(stream, &incoming, find, Some(stop), deadline)?;
        stream = encrypted;
        wire::read_exact_deadline(&mut stream, &mut incoming, Some(stop), deadline)?;
        if !plaintext(&incoming) || incoming[28..48] != expected {
            return Err("Invalid incoming handshake".into());
        }
    }
    let mut hash = [0; 20];
    hash.copy_from_slice(&incoming[28..48]);
    if config.seed {
        let owner = index
            .lock()
            .map_err(|_| "Native transfer index lock is poisoned")?
            .wire_alias(hash)?;
        if let Some(id) = owner {
            let mut map = jobs
                .lock()
                .map_err(|_| "BitTorrent state lock is poisoned")?;
            if !map.contains_key(&id) {
                trim_jobs(config, &mut map, config.resident(31))?;
                if working(config, &map) >= config.resident(64) {
                    return Err("Native transfer working set is busy".into());
                }
                let mut job = indexed_job(config, index, &id, &policy.tuning.defaults())?;
                // A complete transfer waiting in the seed queue is refused
                // before it takes a place in the working set; a download is not.
                if policy.seed_queue.waiting(true, &job) {
                    return Err("Torrent is waiting in the seed queue".into());
                }
                job.admitted = admit(admission, &id, &job);
                if job.needs_rehash {
                    job.status.ready = false;
                    job.status.selected_ready = false;
                    job.status.available_files.clear();
                    persist_index(&job)?;
                }
                map.insert(id, job);
            }
        }
    }
    let defaults = policy.tuning.defaults();
    let (torrent_id, meta, ready, known_peers, cancel, counters, upload_gate, reuse, inbound, base) = {
        let mut jobs = jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        jobs.iter_mut()
            .find_map(|(id, job)| {
                apply_seed_limits(job, config, &defaults);
                if job.paused
                    || !job.admitted
                    || job.persistence_failed.load(Ordering::Acquire)
                    || job.retiring
                    || (config.seed && policy.seed_queue.waiting(true, job))
                    || job.needs_rehash
                    || (job.cross_seed.is_some() && (!job.status.ready || !config.seed))
                    || job.control.user_paused
                    || job.control.seed_limited
                    || job.failed
                    || job.check.held
                    || job.check.checking
                    || (job.check.folder.is_some() && !job.check.checked)
                    || (!check::fetches(job, policy.mode.fetch) && !job.status.ready)
                    || job.cancel.load(Ordering::Acquire)
                {
                    return None;
                }
                let meta = job.meta.as_ref()?;
                let matches = meta.v1 == Some(hash) || meta.v2.is_some_and(|v| v[..20] == hash);
                if matches {
                    Some((
                        id.clone(),
                        meta.clone(),
                        job.status.ready,
                        job.peers.clone(),
                        job.cancel.clone(),
                        job.counters.clone(),
                        job.upload_gate.clone(),
                        job.cross_seed.clone(),
                        job.inbound.clone(),
                        job_base(config, job),
                    ))
                } else {
                    None
                }
            })
            .ok_or("Unknown incoming torrent")?
    };
    // A download in progress takes the peer as one of its own: an empty
    // bitfield here would leave it idle until it gives up.
    if !ready && let Some(inbound) = inbound {
        let handoff = wire::Inbound {
            stream,
            address,
            hash,
            extensions: incoming[25] & 0x10 != 0,
        };
        match inbound.try_send(handoff) {
            Ok(()) => return Ok(()),
            Err(
                std::sync::mpsc::TrySendError::Full(back)
                | std::sync::mpsc::TrySendError::Disconnected(back),
            ) => {
                stream = back.stream;
            }
        }
    }
    let v2_wire = meta.v1 != Some(hash);
    // The peer meets the transfer as its trackers do.
    let identity = jobs
        .lock()
        .map_err(|_| "BitTorrent state lock is poisoned")?
        .get(&torrent_id)
        .ok_or("Unknown incoming torrent")?
        .identity(&torrent_id, &policy.identities);
    let mut response = [0; 68];
    response[0] = 19;
    response[1..20].copy_from_slice(b"BitTorrent protocol");
    response[25] = 0x10;
    response[27] = 0;
    response[28..48].copy_from_slice(&hash);
    response[48..].copy_from_slice(&identity.peer_id);
    wire::write_all_deadline(
        &mut stream,
        &response,
        Some(&cancel),
        Instant::now() + Duration::from_secs(5),
    )?;
    let extensions = incoming[25] & 0x10 != 0;
    if extensions {
        let name = &identity.client_name;
        wire::write_message(
            &mut stream,
            20,
            &wire::extended_handshake(Some(&meta), config.listen_port, config.pex, name),
            Some(&cancel),
        )?;
    }
    let count = meta.count();
    let mut bitfield = vec![0; count.div_ceil(8)];
    if ready && config.seed {
        for i in 0..count {
            bitfield[i / 8] |= 0x80 >> (i % 8);
        }
    }
    wire::write_message(&mut stream, 5, &bitfield, Some(&cancel))?;
    // What the detail page shows of this peer, published at each message.
    let mut view = SeedingPeer {
        address,
        progress: None,
        interested: false,
        sent_bytes: 0,
        last_sent: None,
    };
    let mut have = vec![0u8; count.div_ceil(8)];
    let mut have_count = 0usize;
    let registration = if ready && config.seed {
        let mut map = jobs
            .lock()
            .map_err(|_| "BitTorrent state lock is poisoned")?;
        let job = map.get_mut(&torrent_id).ok_or("Unknown incoming torrent")?;
        let key = SEEDING_PEER_KEY.fetch_add(1, Ordering::Relaxed);
        job.seeding_peers.insert(key, view.clone());
        Some(SeedingRegistration {
            jobs,
            id: torrent_id.clone(),
            key,
        })
    } else {
        None
    };
    let publish = |job: &mut Job, view: &SeedingPeer| {
        if let Some(registration) = &registration
            && let Some(slot) = job.seeding_peers.get_mut(&registration.key)
        {
            *slot = view.clone();
        }
    };
    let mut metadata_id = None;
    let mut pex_id = None;
    let mut served = Served::default();
    while !stop.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire) {
        let (id, payload) = wire::read_message(&mut stream, Some(&cancel))?;
        match id {
            2 => view.interested = true,
            3 => view.interested = false,
            4 if payload.len() == 4 => {
                let index =
                    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                if index < count && have[index / 8] & (0x80 >> (index % 8)) == 0 {
                    have[index / 8] |= 0x80 >> (index % 8);
                    have_count += 1;
                    view.progress = Some(have_count as f64 / count as f64);
                }
            }
            5 if payload.len() == have.len() => {
                have.copy_from_slice(&payload);
                have_count = (0..count)
                    .filter(|i| have[i / 8] & (0x80 >> (i % 8)) != 0)
                    .count();
                view.progress = Some(have_count as f64 / count as f64);
            }
            _ => {}
        }
        {
            let mut map = jobs
                .lock()
                .map_err(|_| "BitTorrent state lock is poisoned")?;
            let job = map.get_mut(&torrent_id).ok_or("Unknown incoming torrent")?;
            peer_available(job, config, &policy.tuning.defaults(), &cancel)?;
            publish(job, &view);
        }
        match id {
            2 if ready && config.seed => wire::write_message(&mut stream, 1, &[], Some(&cancel))?,
            6 if ready && config.seed => {
                if payload.len() != 12 {
                    return Err("Invalid block request".into());
                }
                let index =
                    u32::from_be_bytes(payload[..4].try_into().map_err(|_| "Invalid index")?)
                        as usize;
                let offset =
                    u32::from_be_bytes(payload[4..8].try_into().map_err(|_| "Invalid offset")?)
                        as usize;
                let length =
                    u32::from_be_bytes(payload[8..12].try_into().map_err(|_| "Invalid length")?)
                        as usize;
                if index >= count
                    || length == 0
                    || length > BLOCK
                    || offset
                        .checked_add(length)
                        .is_none_or(|v| v > meta.wire_piece_size(index, v2_wire))
                {
                    return Err("Block request is out of bounds".into());
                }
                // Reused files can disappear or change between requests: each
                // block of one is read with its whole piece, which is verified.
                let block = if let Some(reuse) = &reuse {
                    match reuse.read_block(config, &meta, index, offset, length) {
                        Ok(block) => block,
                        Err(error) => {
                            let _admission = reuse
                                .activity
                                .lock()
                                .map_err(|_| "Cross-seed activity lock is poisoned")?;
                            let mut map = jobs
                                .lock()
                                .map_err(|_| "BitTorrent state lock is poisoned")?;
                            if let Some(job) = map.get_mut(&torrent_id)
                                && Arc::ptr_eq(&job.cancel, &cancel)
                            {
                                job.failed = true;
                                job.status.ready = false;
                                job.status.selected_ready = false;
                                job.status.available_files.clear();
                                job.status.progress = 0.0;
                                job.status.message = error.clone();
                                job.cancel.store(true, Ordering::Release);
                            }
                            return Err(error);
                        }
                    }
                } else {
                    served.block(&meta, &base, index, offset..offset + length)?
                };
                let reservation = reserve_upload(
                    jobs,
                    &torrent_id,
                    length as u64,
                    config,
                    &policy.tuning.defaults(),
                    &cancel,
                )?;
                wire::reserve_payload(
                    &mut stream,
                    &policy.upload,
                    &upload_gate,
                    length as u64,
                    &cancel,
                )?;
                {
                    let mut map = jobs
                        .lock()
                        .map_err(|_| "BitTorrent state lock is poisoned")?;
                    let job = map.get_mut(&torrent_id).ok_or("Unknown incoming torrent")?;
                    peer_available(job, config, &policy.tuning.defaults(), &cancel)?;
                    if seed_budget(job, &policy.tuning.defaults()).is_some_and(|limit| {
                        u128::from(job.counters.uploaded.load(Ordering::Relaxed))
                            + u128::from(job.upload_reserved)
                            > u128::from(limit)
                    }) {
                        return Err("Seeding policy changed while reserving a block".into());
                    }
                }
                // Hold only across the payload write, never while acquiring
                // the job table or waiting for a rate reservation.
                let seed_permit = policy.seed_queue.permit(&torrent_id)?;
                wire::write_payload_message(
                    &mut stream,
                    &payload[..8],
                    &block,
                    &cancel,
                    &counters.uploaded,
                )?;
                drop(seed_permit);
                drop(reservation);
                view.sent_bytes += length as u64;
                view.last_sent = Some(Instant::now());
                {
                    let mut map = jobs
                        .lock()
                        .map_err(|_| "BitTorrent state lock is poisoned")?;
                    let job = map.get_mut(&torrent_id).ok_or("Unknown incoming torrent")?;
                    apply_seed_limits(job, config, &policy.tuning.defaults());
                    publish(job, &view);
                }
            }
            20 if payload.first() == Some(&0) => {
                let v = crate::bencode::parse(&payload[1..])?;
                if let Some(m) = discovery::value_field(&v, b"m") {
                    if let Some(Value::Int(n)) = discovery::value_field(m, b"ut_metadata") {
                        metadata_id = u8::try_from(*n).ok().filter(|v| *v != 0);
                    }
                    if let Some(Value::Int(n)) = discovery::value_field(m, b"ut_pex") {
                        pex_id = u8::try_from(*n).ok().filter(|v| *v != 0);
                    }
                }
                if config.pex
                    && !meta.private
                    && let Some(ext) = pex_id
                {
                    let (mut compact, mut compact6) = (Vec::new(), Vec::new());
                    for peer in known_peers.iter().take(100) {
                        let (list, ip) = match peer.ip() {
                            std::net::IpAddr::V4(ip) => (&mut compact, ip.octets().to_vec()),
                            std::net::IpAddr::V6(ip) => (&mut compact6, ip.octets().to_vec()),
                        };
                        list.extend_from_slice(&ip);
                        list.extend_from_slice(&peer.port().to_be_bytes());
                    }
                    let value = discovery::value_dict(&[
                        (b"added", Value::Bytes(compact.clone())),
                        (b"added.f", Value::Bytes(vec![0; compact.len() / 6])),
                        (b"added6", Value::Bytes(compact6.clone())),
                        (b"added6.f", Value::Bytes(vec![0; compact6.len() / 18])),
                    ]);
                    let mut pex = vec![ext];
                    pex.extend(crate::bencode::encode(&value));
                    wire::write_message(&mut stream, 20, &pex, Some(&cancel))?;
                }
            }
            20 if payload.first() == Some(&wire::EXT_METADATA) => {
                let v = crate::bencode::parse(&payload[1..])?;
                let Some(Value::Int(kind)) = discovery::value_field(&v, b"msg_type") else {
                    continue;
                };
                if *kind != 0 {
                    continue;
                }
                let Some(Value::Int(piece)) = discovery::value_field(&v, b"piece") else {
                    return Err("Missing metadata index".into());
                };
                let piece = usize::try_from(*piece).map_err(|_| "Negative metadata index")?;
                let ext = metadata_id.ok_or("Metadata extension has not been negotiated")?;
                if piece >= meta.info.len().div_ceil(BLOCK) {
                    return Err("Metadata index is out of bounds".into());
                }
                let header = discovery::value_dict(&[
                    (b"msg_type", Value::Int(1)),
                    (b"piece", Value::Int(piece as i64)),
                    (b"total_size", Value::Int(meta.info.len() as i64)),
                ]);
                let mut reply = vec![ext];
                reply.extend(crate::bencode::encode(&header));
                let start = piece * BLOCK;
                reply.extend_from_slice(&meta.info[start..(start + BLOCK).min(meta.info.len())]);
                wire::write_message(&mut stream, 20, &reply, Some(&cancel))?;
            }
            21 if ready => match wire::hash_response(&meta, &payload, Some(&base)) {
                Ok(response) => wire::write_message(&mut stream, 22, &response, Some(&cancel))?,
                Err(_) => wire::write_message(&mut stream, 23, &payload, Some(&cancel))?,
            },
            _ => {}
        }
    }
    Ok(())
}

/// Fuzzing entries for torrent metadata and tracker replies; see
/// `crate::fuzzing`.
#[doc(hidden)]
pub(crate) fn fuzz_metainfo(data: &[u8]) {
    let _ = metainfo::Meta::parse(data);
    let _ = metainfo::raw_info(data);
}

#[doc(hidden)]
pub(crate) fn fuzz_tracker(data: &[u8]) {
    discovery::fuzz(data);
}

#[doc(hidden)]
pub(crate) fn fuzz_utp(data: &[u8]) {
    utp::fuzz(data);
}

#[doc(hidden)]
pub(crate) fn fuzz_dht(data: &[u8]) {
    dht_node::fuzz(data);
}

/// Peers the DHT knows for `hash`, without announcing: for
/// `examples/peer_connect_probe.rs`, which times connections to them.
#[doc(hidden)]
pub fn probe_dht_peers(
    network: &dyn transport::Network,
    hash: &[u8; 20],
) -> Result<Vec<std::net::SocketAddr>> {
    discovery::dht_lookup(network, hash, 6881, false, &AtomicBool::new(false), &[])
}

#[cfg(test)]
#[path = "torrent/source_network_tests.rs"]
mod source_network_tests;

#[cfg(test)]
mod control_runtime_tests {
    use super::*;

    #[test]
    fn full_peer_sets_admit_fresh_hints_and_keep_active_addresses() {
        let peer = |port| SocketAddr::from(([192, 0, 2, 1], port));
        let mut addresses: BTreeSet<_> = (1..=1024).map(peer).collect();
        let before = addresses.clone();
        merge_peers(&mut addresses, [peer(0), peer(100)]);
        assert_eq!(
            addresses, before,
            "invalid and repeated hints evict nothing"
        );
        merge_peers(&mut addresses, [peer(1025)]);
        assert_eq!(addresses.len(), 1024);
        assert!(addresses.contains(&peer(1025)));

        let active = *addresses.first().unwrap();
        merge_peers_kept(&mut addresses, [peer(1026)], |address| *address == active);
        assert_eq!(addresses.len(), 1024);
        assert!(addresses.contains(&active));
        assert!(addresses.contains(&peer(1026)));
        let before = addresses.clone();
        merge_peers_kept(&mut addresses, [peer(1027)], |_| true);
        assert_eq!(addresses, before, "active peers cannot be evicted");
    }

    #[test]
    fn unresolved_magnet_hints_do_not_abort_peer_resolution() {
        struct Hints;
        impl transport::Network for Hints {
            fn connect(
                &self,
                _: SocketAddr,
                _: Duration,
            ) -> Result<Box<dyn crate::net::NetworkStream>> {
                unreachable!()
            }
            fn resolve(&self, authority: &str, _: Instant) -> Result<Vec<SocketAddr>> {
                authority
                    .parse()
                    .map(|address| vec![address])
                    .map_err(|_| "Unresolvable hint".into())
            }
            fn datagram(&self, _: bool) -> Result<Box<dyn crate::net::NetworkDatagram>> {
                unreachable!()
            }
            fn http(&self) -> crate::net::HttpClient {
                unreachable!()
            }
            fn listen(&self, _: SocketAddr) -> Result<Box<dyn transport::NetworkListener>> {
                unreachable!()
            }
        }
        let source = Source::parse_magnet_with_deadline(
            "magnet:?xt=urn:btih:1111111111111111111111111111111111111111&x.pe=missing.invalid:6881&x.pe=192.0.2.1:6881",
            None,
        ).unwrap();
        assert_eq!(
            source
                .peer_addresses(&Hints, Instant::now() + Duration::from_secs(1))
                .unwrap(),
            ["192.0.2.1:6881".parse::<SocketAddr>().unwrap()]
        );
        assert!(source.peer_addresses(&Hints, Instant::now()).is_err());
        // Trackers still find peers when every hint fails.
        let tracked = Source::parse_magnet_with_deadline(
            "magnet:?xt=urn:btih:1111111111111111111111111111111111111111&tr=http%3A%2F%2Ftracker.invalid%2Fannounce&x.pe=missing.invalid:6881",
            None,
        ).unwrap();
        assert!(!tracked.trackers.is_empty());
        assert_eq!(
            tracked
                .peer_addresses(&Hints, Instant::now() + Duration::from_secs(1))
                .unwrap(),
            []
        );
    }

    #[test]
    fn unchanged_metadata_skips_durable_rewrites_and_rejects_a_swapped_file() {
        let root = std::env::temp_dir().join(format!(
            "mynou-meta-flush-{}",
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        fs::create_dir(&root).unwrap();
        let mut config = discovery_configuration();
        config.state_dir = root.clone();
        let info = discovery::value_dict(&[
            (b"name", Value::Bytes(b"payload.bin".to_vec())),
            (b"length", Value::Int(BLOCK as i64)),
            (b"piece length", Value::Int(BLOCK as i64)),
            (b"pieces", Value::Bytes(vec![0; 20])),
        ]);
        let mut meta = Meta::parse(&crate::bencode::encode(&discovery::value_dict(&[(
            b"info", info,
        )])))
        .unwrap();
        let id = hex(&meta.v1.unwrap());
        persist_meta(&config, &id, &meta).unwrap();
        let initial_flushes = crate::store::flushes();
        persist_meta(&config, &id, &meta).unwrap();
        assert_eq!(
            crate::store::flushes(),
            initial_flushes,
            "unchanged metadata already has durable storage"
        );
        meta.trackers.push("http://127.0.0.1:1/announce".into());
        persist_meta(&config, &id, &meta).unwrap();
        assert!(crate::store::flushes() > initial_flushes);
        let path = root.join(format!("{id}.torrent"));
        assert_eq!(
            Meta::parse(&fs::read(&path).unwrap()).unwrap().trackers,
            meta.trackers
        );
        let outside = root.join("unrelated");
        fs::write(&outside, b"must remain unchanged").unwrap();
        crate::store::BEFORE_PRIVATE_OPEN.with(|hook| {
            let (path, outside) = (path.clone(), outside.clone());
            *hook.borrow_mut() = Some(Box::new(move |opening| {
                if opening == path {
                    fs::remove_file(&path).unwrap();
                    std::os::unix::fs::symlink(&outside, &path).unwrap();
                }
            }));
        });
        let swapped = persist_meta(&config, &id, &meta);
        crate::store::BEFORE_PRIVATE_OPEN.with(|hook| *hook.borrow_mut() = None);
        assert!(swapped.is_err());
        assert_eq!(fs::read(outside).unwrap(), b"must remain unchanged");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restored_magnet_parser_cannot_fetch_metadata_locations() {
        let root = std::env::temp_dir().join(format!(
            "mynou-restored-magnet-{}",
            hex(&crate::crypto::random_bytes::<16>().unwrap())
        ));
        mkdir_private(&root).unwrap();
        let path = root.join("valid.torrent");
        let info = Value::Dict(BTreeMap::from([
            (b"name".to_vec(), Value::Bytes(b"empty.bin".to_vec())),
            (b"length".to_vec(), Value::Int(0)),
            (b"piece length".to_vec(), Value::Int(16_384)),
            (b"pieces".to_vec(), Value::Bytes(Vec::new())),
        ]));
        fs::write(
            &path,
            crate::bencode::encode(&Value::Dict(BTreeMap::from([(b"info".to_vec(), info)]))),
        )
        .unwrap();
        assert!(
            Source::parse(&transport::Direct, path.to_str().unwrap())
                .unwrap()
                .meta
                .is_some()
        );
        let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        trap.set_nonblocking(true).unwrap();
        for location in [
            path.to_str().unwrap().to_owned(),
            format!("http://{}/metadata", trap.local_addr().unwrap()),
            format!("https://{}/metadata", trap.local_addr().unwrap()),
        ] {
            assert!(
                Source::parse_magnet_with_deadline(
                    &location,
                    Some(Instant::now() + Duration::from_millis(100))
                )
                .is_err()
            );
        }
        assert!(
            matches!(trap.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        let magnet = format!("magnet:?xt=urn:btih:{}", "1".repeat(40));
        let parsed = Source::parse_magnet_with_deadline(&magnet, None).unwrap();
        assert_eq!(parsed.v1, Some([0x11; 20]));
        assert!(parsed.meta.is_none());
        assert!(Source::parse_magnet_with_deadline(&magnet, Some(Instant::now())).is_err());
        assert!(
            Source::parse_magnet_with_deadline(
                &format!("{magnet}&dn={}", "x".repeat(64 * 1024)),
                None
            )
            .is_err()
        );
        assert!(
            Source::parse_magnet_with_deadline(
                &format!("magnet:?xt=urn:btih:{}", "0".repeat(40)),
                None
            )
            .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }
    use metainfo::MediaFile;

    fn geometry(lengths: &[(u64, bool)]) -> Meta {
        let mut offset = 0;
        let files = lengths
            .iter()
            .enumerate()
            .map(|(index, (length, padding))| {
                let file = MediaFile {
                    path: PathBuf::from(format!("file-{index}")),
                    offset,
                    length: *length,
                    padding: *padding,
                    root: None,
                };
                offset += length;
                file
            })
            .collect();
        Meta {
            info: Vec::new(),
            encoded: Vec::new(),
            v1: Some([0; 20]),
            v2: None,
            private: false,
            piece_length: BLOCK,
            pieces: vec![None; offset.div_ceil(BLOCK as u64) as usize],
            v2_pieces: vec![None; offset.div_ceil(BLOCK as u64) as usize],
            files,
            total: offset,
            trackers: Vec::new(),
        }
    }

    #[test]
    fn payload_aliases_are_rejected_before_any_resize() {
        let root = std::env::temp_dir().join(format!(
            "mynou-payload-alias-{}",
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        fs::create_dir(&root).unwrap();
        // Two names a case-insensitive volume (APFS by default) gives one file.
        let mut meta = geometry(&[(BLOCK as u64, false), (2 * BLOCK as u64, false)]);
        meta.files[0].path = PathBuf::from("Film.mkv");
        meta.files[1].path = PathBuf::from("film.mkv");
        fs::write(root.join("Film.mkv"), b"original").unwrap();
        if !root.join("film.mkv").exists() {
            // A case-sensitive volume keeps them apart: nothing to alias.
            fs::remove_dir_all(root).unwrap();
            return;
        }
        let result = prepare_files(&meta, &root, &AtomicBool::new(false));
        let contents = fs::read(root.join("Film.mkv")).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(
            result.unwrap_err(),
            "Torrent payload paths alias the same file"
        );
        assert_eq!(contents, b"original");
    }

    #[test]
    fn mixed_file_piece_uses_highest_priority_and_keeps_every_piece() {
        let meta = geometry(&[
            (BLOCK as u64, false),
            (BLOCK as u64 / 2, false),
            (BLOCK as u64 / 2, false),
            (BLOCK as u64, false),
            (BLOCK as u64, true),
        ]);
        let priorities = BTreeMap::from([
            (0, FilePriority::Low),
            (2, FilePriority::High),
            (3, FilePriority::Low),
        ]);
        assert_eq!(piece_order(&meta, &priorities), vec![1, 0, 2, 3]);
        assert_eq!(piece_order(&meta, &BTreeMap::new()), vec![0, 1, 2, 3]);
    }

    #[test]
    fn verified_payload_accounting_excludes_padding_and_empty_files() {
        let meta = geometry(&[(9_000, false), (7_384, true), (0, false), (16_433, false)]);
        assert_eq!(verified_piece_bytes(&meta, 0), 9_000);
        assert_eq!(verified_piece_bytes(&meta, 1), BLOCK as u64);
        assert_eq!(verified_piece_bytes(&meta, 2), 49);
        assert_eq!(
            (0..meta.count())
                .map(|index| verified_piece_bytes(&meta, index))
                .sum::<u64>(),
            25_433
        );
    }

    #[test]
    fn pieces_are_hashed_compared_and_served_in_parts() {
        let root = std::env::temp_dir().join(format!(
            "mynou-piece-parts-{}",
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        fs::create_dir(&root).unwrap();
        // One piece of several reads: a file, padding, an empty file and another.
        let first: Vec<u8> = (0..CHUNK + 100).map(|n| (n % 251) as u8).collect();
        let last: Vec<u8> = (0..2 * CHUNK).map(|n| (n % 241) as u8).collect();
        let mut payload = first.clone();
        payload.extend_from_slice(&[0; BLOCK]);
        payload.extend_from_slice(&last);
        let mut meta = geometry(&[
            (first.len() as u64, false),
            (BLOCK as u64, true),
            (0, false),
            (last.len() as u64, false),
        ]);
        meta.piece_length = 4 * CHUNK;
        meta.pieces = vec![Some(crate::crypto::sha1(&payload))];
        meta.v2_pieces = vec![None];
        fs::write(root.join("file-0"), first).unwrap();
        fs::write(root.join("file-2"), b"").unwrap();
        fs::write(root.join("file-3"), &last).unwrap();
        assert!(piece_on_disk(&meta, &root, 0));

        // The first block asked of a piece comes from the read that verifies
        // it: this one ends a file and starts its padding. Later ones are
        // read alone.
        let mut served = Served::default();
        let span = CHUNK + 50..CHUNK + 50 + BLOCK;
        let block = served.block(&meta, &root, 0, span.clone()).unwrap();
        assert_eq!(block, payload[span]);
        let span = payload.len() - BLOCK - 7..payload.len() - 7;
        let block = served.block(&meta, &root, 0, span.clone()).unwrap();
        assert_eq!(block, payload[span]);

        // A file with other links is compared in parts, never written.
        fs::hard_link(root.join("file-3"), root.join("linked")).unwrap();
        write_piece(&meta, &root, 0, &payload).unwrap();
        let mut other = payload.clone();
        *other.last_mut().unwrap() ^= 1;
        assert_eq!(write_piece(&meta, &root, 0, &other).unwrap_err(), SHARED);

        // A byte changed past the first read fails the piece.
        let mut changed = last.clone();
        changed[CHUNK + 1] ^= 1;
        fs::write(root.join("file-3"), changed).unwrap();
        assert!(!piece_on_disk(&meta, &root, 0));
        let refused = Served::default().block(&meta, &root, 0, 0..BLOCK);
        assert_eq!(refused.unwrap_err(), "Seeding data has been modified");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn payload_totals_saturate_without_wrapping() {
        let counter = AtomicU64::new(u64::MAX - 3);
        add_payload(&counter, 2);
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX - 1);
        add_payload(&counter, 16_384);
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }

    fn discovery_job(byte: u8, trackers: usize) -> Job {
        let id: String = [byte; 20]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut meta = geometry(&[(BLOCK as u64, false)]);
        meta.v1 = Some([byte; 20]);
        Job {
            index: None,
            persistence_failed: AtomicBool::new(false),
            retiring: false,
            removing: None,
            live_peers: Vec::new(),
            known_peers: 0,
            seeding_peers: BTreeMap::new(),
            inbound: None,
            admitted: true,
            needs_rehash: false,
            seed_queued: false,
            cross_seed: None,
            fresh: false,
            source: Source {
                original: format!("magnet:?xt=urn:btih:{id}"),
                v1: meta.v1,
                v2: None,
                trackers: (0..trackers)
                    .map(|index| format!("http://tracker.invalid/{index}"))
                    .collect(),
                peers: Vec::new(),
                meta: None,
            },
            meta: Some(Arc::new(meta)),
            status: DownloadStatus {
                id: id.clone(),
                progress: 0.0,
                ready: false,
                selected_ready: false,
                available_files: Vec::new(),
                files: Vec::new(),
                message: String::new(),
            },
            running: false,
            paused: false,
            failed: false,
            cancel: Arc::new(AtomicBool::new(false)),
            peers: Vec::new(),
            tracker_peers: BTreeSet::new(),
            counters: Arc::new(TransferCounters::default()),
            announcements: (0..trackers)
                .map(|index| {
                    let due = Instant::now() - Duration::from_secs(1);
                    (
                        format!("http://tracker.invalid/{index}"),
                        AnnounceState {
                            next: due,
                            retry_after: due,
                            ..AnnounceState::default()
                        },
                    )
                })
                .collect(),
            announce_hash: None,
            dht_next: Instant::now(),
            dht_in_flight: false,
            control: TorrentControl::new(id, u64::from(byte) + 1).unwrap(),
            piece_order: Arc::new(vec![0]),
            download_gate: Arc::new(RateGate::default()),
            upload_gate: Arc::new(RateGate::default()),
            seed_clock: None,
            seed_partial: Duration::ZERO,
            upload_reserved: 0,
            saved_control: Vec::new(),
            kept_announces: schedule::Kept::default(),
            check: check::State::default(),
        }
    }

    fn discovery_configuration() -> DownloadConfig {
        DownloadConfig {
            data_dir: "data".into(),
            state_dir: "state".into(),
            listen_port: 0,
            seed: true,
            dht: true,
            pex: false,
            max_active: 1,
            max_seeding: 0,
            max_peers: 4,
            min_free_bytes: 0,
        }
    }

    #[test]
    fn a_full_or_short_disk_holds_downloads_instead_of_failing_them() {
        let context = "Could not write media file";
        let full = write_error(&std::io::Error::from_raw_os_error(28), context);
        assert!(crate::disk::waits(&full), "{full}");
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(write_error(&denied, context), context);
        let mut config = discovery_configuration();
        config.data_dir = std::env::temp_dir();
        let held = download_room(&config, crate::store::now()).unwrap();
        assert!(crate::disk::waits(&held), "{held}");
        assert!(download_room(&config, 0).is_none());
        config.min_free_bytes = u64::MAX;
        let short = download_room(&config, 0).unwrap();
        assert!(short.contains("free in the download folder"), "{short}");
    }

    #[test]
    fn a_tracker_refusal_and_warning_reach_the_transfer_details() {
        use std::io::{Read as _, Write as _};
        let config = discovery_configuration();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/announce", server.local_addr().unwrap());
        let replies: [&'static [u8]; 3] = [
            b"d14:failure reason20:Unregistered torrente",
            b"d14:failure reason20:Unregistered torrente",
            b"d8:intervali1800e15:warning message9:Slow downe",
        ];
        let worker = thread::spawn(move || {
            for body in replies {
                let (mut stream, _) = server.accept().unwrap();
                crate::net::blocking(&stream).unwrap();
                let timeout = Some(Duration::from_secs(5));
                stream.set_read_timeout(timeout).unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let length = body.len();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n").unwrap();
                stream.write_all(b"Connection: close\r\n\r\n").unwrap();
                stream.write_all(body).unwrap();
            }
        });
        let mut job = discovery_job(7, 0);
        job.source.trackers = vec![url.clone()];
        let state = AnnounceState::default();
        job.announcements.insert(url.clone(), state);
        let id = job.status.id.clone();
        let jobs: Jobs = Arc::new(Mutex::new(BTreeMap::from([(id.clone(), job)])));
        let ask = || {
            if let Some(job) = jobs.lock().unwrap().get_mut(&id) {
                let state = job.announcements.get_mut(&url).unwrap();
                state.next = Instant::now() - Duration::from_secs(1);
                state.retry_after = state.next;
            }
            let task = select_announce(&config, &jobs, &mut None).unwrap();
            announce(&transport::Direct, task, 6881, &mynou(), &jobs);
            let map = jobs.lock().unwrap();
            let mut value = crate::json::Value::object();
            transfer_details(&map[&id], &config, &mut value);
            let trackers = value.get("trackers").and_then(|t| t.as_array());
            let tracker = trackers.unwrap()[0].clone();
            let field = |key| tracker.get(key).and_then(|v| v.as_str()).map(String::from);
            (field("status"), field("error"), field("warning"))
        };
        let reason = "Tracker rejected announcement: Unregistered torrent";
        // The same refusal twice: it stays as it is.
        for _ in 0..2 {
            let (status, error, warning) = ask();
            assert_eq!(status.as_deref(), Some("error"));
            assert_eq!(error.as_deref(), Some(reason));
            assert_eq!(warning, None);
        }
        let (status, error, warning) = ask();
        assert_eq!(status.as_deref(), Some("working"));
        assert_eq!(error, None);
        assert_eq!(warning.as_deref(), Some("Slow down"));
        worker.join().unwrap();
    }

    #[test]
    fn a_refusing_tracker_is_asked_again_later_and_later() {
        use std::io::{Read as _, Write as _};
        let config = discovery_configuration();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/announce", server.local_addr().unwrap());
        let replies: [&'static [u8]; 4] = [
            b"d14:failure reason7:Refusede",
            b"d14:failure reason7:Refusede",
            b"d14:failure reason7:Refused12:min intervali900ee",
            b"d8:intervali1800ee",
        ];
        let worker = thread::spawn(move || {
            for body in replies {
                let (mut stream, _) = server.accept().unwrap();
                crate::net::blocking(&stream).unwrap();
                let timeout = Some(Duration::from_secs(5));
                stream.set_read_timeout(timeout).unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let length = body.len();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n").unwrap();
                stream.write_all(b"Connection: close\r\n\r\n").unwrap();
                stream.write_all(body).unwrap();
            }
        });
        // Restored from an earlier run: no quick retries for a new torrent.
        let mut job = discovery_job(7, 0);
        job.fresh = false;
        job.source.trackers = vec![url.clone()];
        let state = AnnounceState::default();
        job.announcements.insert(url.clone(), state);
        let id = job.status.id.clone();
        let jobs: Jobs = Arc::new(Mutex::new(BTreeMap::from([(id.clone(), job)])));
        let ask = || {
            if let Some(job) = jobs.lock().unwrap().get_mut(&id) {
                let state = job.announcements.get_mut(&url).unwrap();
                state.next = Instant::now() - Duration::from_secs(1);
                state.retry_after = state.next;
            }
            let task = select_announce(&config, &jobs, &mut None).unwrap();
            announce(&transport::Direct, task, 6881, &mynou(), &jobs);
            let map = jobs.lock().unwrap();
            let state = &map[&id].announcements[&url];
            let wait = state.next.saturating_duration_since(Instant::now());
            (wait, state.refusals)
        };
        let about = |wait: Duration, seconds: u64| {
            wait <= Duration::from_secs(seconds) && wait > Duration::from_secs(seconds - 5)
        };
        let (wait, refusals) = ask();
        assert!(about(wait, 30) && refusals == 1, "{wait:?}");
        let (wait, refusals) = ask();
        assert!(about(wait, 60) && refusals == 2, "{wait:?}");
        // The tracker asked for a longer wait: it gets it.
        let (wait, refusals) = ask();
        assert!(about(wait, 900) && refusals == 3, "{wait:?}");
        // A working answer ends the run.
        let (wait, refusals) = ask();
        assert!(about(wait, 1800) && refusals == 0, "{wait:?}");
        worker.join().unwrap();
    }

    #[test]
    fn announce_retries_double_up_to_an_hour_and_honour_the_tracker() {
        let secs = Duration::from_secs;
        assert_eq!(announce_retry(0, None), secs(30));
        assert_eq!(announce_retry(1, None), secs(30));
        assert_eq!(announce_retry(3, None), secs(120));
        assert_eq!(announce_retry(8, None), secs(3600));
        assert_eq!(announce_retry(u32::MAX, None), secs(3600));
        assert_eq!(announce_retry(1, Some(secs(300))), secs(300));
        assert_eq!(announce_retry(9, Some(secs(7200))), secs(7200));
    }

    /// Mynou's own identity, as a client without client identities has it.
    fn mynou() -> identity::Identities {
        identity::Identities::new(&[], &[0; 12])
    }

    /// An entry of `downloads.client_identities` for `trackers`.
    fn example_identity(trackers: &[&str]) -> ClientIdentity {
        ClientIdentity {
            trackers: trackers.iter().map(|name| (*name).to_owned()).collect(),
            user_agent: "ExampleClient/1.0".into(),
            peer_id_prefix: "-XX1234-".into(),
            client_name: None,
        }
    }

    #[test]
    fn the_announce_schedule_survives_a_restart() {
        use std::io::{Read as _, Write as _};
        let mut config = discovery_configuration();
        config.state_dir = std::env::temp_dir().join(format!(
            "mynou-schedule-{}",
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let url = format!("http://{address}/announce?passkey=secret");
        let worker = thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            crate::net::blocking(&stream).unwrap();
            let timeout = Some(Duration::from_secs(5));
            stream.set_read_timeout(timeout).unwrap();
            let mut head = Vec::new();
            let mut byte = [0; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let body = b"d8:intervali1800e12:min intervali900e5:peers0:e";
            let length = body.len();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n").unwrap();
            stream.write_all(b"Connection: close\r\n\r\n").unwrap();
            stream.write_all(body).unwrap();
            String::from_utf8_lossy(&head).into_owned()
        });
        // The transfer as a start finds it: added in this run, or restored.
        let start = |fresh: bool| -> (Jobs, String) {
            let mut job = discovery_job(7, 0);
            job.fresh = fresh;
            job.source.trackers = vec![url.clone()];
            job.kept_announces.records = schedule::load(&config, &job.status.id);
            let id = job.status.id.clone();
            (
                Arc::new(Mutex::new(BTreeMap::from([(id.clone(), job)]))),
                id,
            )
        };
        // A manager's first turn lists the trackers; the next asks those due.
        let ask = |jobs: &Jobs| {
            select_announce(&config, jobs, &mut None)
                .or_else(|| select_announce(&config, jobs, &mut None))
        };
        let (jobs, id) = start(true);
        let task = ask(&jobs).unwrap();
        assert_eq!(task.event, discovery::TrackerEvent::Started);
        announce(&transport::Direct, task, 6881, &mynou(), &jobs);
        assert!(worker.join().unwrap().contains("event=started"));
        // Saved with the transfer, without the tracker's address or passkey.
        {
            let mut map = jobs.lock().unwrap();
            let job = map.get_mut(&id).unwrap();
            assert!(job.kept_announces.changed);
            persist_control(&config, job).unwrap();
            assert!(!job.kept_announces.changed);
        }
        let kept = fs::read(config.state_dir.join(format!("{id}.announce"))).unwrap();
        let leaked = |text: &[u8]| kept.windows(text.len()).any(|part| part == text);
        assert!(!leaked(b"secret") && !leaked(b"127.0.0.1"));

        // Restarted at once: the tracker is not asked before its min interval.
        let (jobs, id) = start(false);
        assert!(ask(&jobs).is_none());
        {
            let mut map = jobs.lock().unwrap();
            let job = map.get_mut(&id).unwrap();
            let state = job.announcements.get_mut(&url).unwrap();
            let wait = state.next.saturating_duration_since(Instant::now());
            let secs = Duration::from_secs;
            assert!(wait > secs(890) && wait <= secs(900), "{wait:?}");
            // Not started in this run: removing it would wait for nothing.
            assert!(state.listed && !state.started);
            state.next = Instant::now();
            state.retry_after = state.next;
        }
        // Then it hears from the peer it still lists, not from a new one.
        let task = select_announce(&config, &jobs, &mut None).unwrap();
        assert_eq!(task.event, discovery::TrackerEvent::None);

        // Restarted after the tracker forgot the peer: `started`, at once.
        let (jobs, id) = start(false);
        if let Some(job) = jobs.lock().unwrap().get_mut(&id) {
            for record in job.kept_announces.records.values_mut() {
                record.answered -= 7200;
            }
        }
        let task = ask(&jobs).unwrap();
        assert_eq!(task.event, discovery::TrackerEvent::Started);
        fs::remove_dir_all(&config.state_dir).unwrap();
    }

    #[test]
    fn the_peer_id_survives_a_restart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "mynou-peer-id-{}",
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        mkdir_private(&dir).unwrap();
        let settings = [example_identity(&["tracker.example"])];
        // Mynou's own peer ID and the client identity's, as a start makes them.
        let ids = |dir: &Path| {
            let identities = identity::Identities::new(&settings, &peer_random(dir).unwrap());
            let entry = identities.of("ab", ["https://tracker.example/announce"]);
            (identities.own().peer_id, entry.peer_id)
        };
        let (first, entry) = ids(&dir);
        assert!(first.starts_with(b"-MY0600-"));
        assert!(entry.starts_with(b"-XX1234-"));
        assert_eq!(ids(&dir), (first, entry));
        let metadata = fs::metadata(dir.join("peer-id")).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        // A damaged record is replaced, and the new IDs kept in turn.
        fs::write(dir.join("peer-id"), b"short").unwrap();
        let (second, other) = ids(&dir);
        assert_ne!(second, first);
        assert_ne!(other, entry);
        assert!(second.starts_with(b"-MY0600-"));
        assert!(other.starts_with(b"-XX1234-"));
        assert_eq!(ids(&dir), (second, other));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The head of one HTTP request to `server`, answered with an empty
    /// peer list.
    fn tracker_request(server: &std::net::TcpListener) -> String {
        use std::io::{Read as _, Write as _};
        let (mut stream, _) = server.accept().unwrap();
        crate::net::blocking(&stream).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let body = b"d8:intervali1800e5:peers0:e";
        let length = body.len();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n").unwrap();
        stream.write_all(b"Connection: close\r\n\r\n").unwrap();
        stream.write_all(body).unwrap();
        String::from_utf8(head).unwrap()
    }

    #[test]
    fn a_transfer_with_a_chosen_tracker_announces_with_its_client_identity() {
        let config = discovery_configuration();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/announce", server.local_addr().unwrap());
        let worker = thread::spawn(move || [tracker_request(&server), tracker_request(&server)]);
        // One transfer also lists a tracker of the client identity, which
        // is never asked here: all of its announces use that identity.
        let other = "http://tracker.example/announce";
        let mut chosen = discovery_job(7, 0);
        chosen.source.trackers = vec![url.clone(), other.into()];
        let later = Instant::now() + Duration::from_secs(3600);
        let waiting = AnnounceState {
            next: later,
            retry_after: later,
            ..AnnounceState::default()
        };
        let fresh = AnnounceState::default;
        chosen.announcements.insert(other.into(), waiting);
        chosen.announcements.insert(url.clone(), fresh());
        let mut plain = discovery_job(8, 0);
        plain.source.trackers = vec![url.clone()];
        plain.announcements.insert(url.clone(), fresh());
        let ids = [chosen.status.id.clone(), plain.status.id.clone()];
        let jobs: Jobs = Arc::new(Mutex::new(BTreeMap::from([
            (ids[0].clone(), chosen),
            (ids[1].clone(), plain),
        ])));
        let settings = [example_identity(&["example"])];
        let identities = identity::Identities::new(&settings, &[5; 12]);
        for id in &ids {
            let task = select_announce(&config, &jobs, &mut None).unwrap();
            assert_eq!((&task.id, &task.url), (id, &url));
            announce(&transport::Direct, task, 6881, &identities, &jobs);
        }
        let [chosen, plain] = worker.join().unwrap();
        let peer_id = |head: &str| {
            let query = head.split_whitespace().nth(1).unwrap();
            let id = query.split("peer_id=").nth(1).unwrap();
            url_decode(id.split('&').next().unwrap()).unwrap()
        };
        let agent = "\r\nUser-Agent: ExampleClient/1.0\r\n";
        assert!(chosen.contains(agent), "{chosen}");
        assert!(!chosen.contains("Mynou"), "{chosen}");
        assert!(peer_id(&chosen).starts_with("-XX1234-"));
        assert_eq!(peer_id(&chosen).len(), 20);
        let own = format!("\r\nUser-Agent: {}\r\n", identity::MYNOU);
        assert!(plain.contains(&own), "{plain}");
        assert!(peer_id(&plain).starts_with("-MY0600-"));
        // The details say which client identity a transfer uses.
        let map = jobs.lock().unwrap();
        let report = |id: &str| identities.report(&map[id].identity(id, &identities));
        let chosen = report(&ids[0]);
        assert_eq!(chosen.get("index").and_then(|v| v.as_u64()), Some(0));
        assert_eq!(report(&ids[1]), crate::json::Value::Null);
    }

    #[test]
    fn a_udp_announce_carries_the_client_identitys_peer_id() {
        let config = discovery_configuration();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let url = format!("udp://{}/announce", socket.local_addr().unwrap());
        let worker = thread::spawn(move || {
            let mut packet = [0; 1024];
            let (length, from) = socket.recv_from(&mut packet).unwrap();
            assert_eq!(length, 16);
            let mut reply = [0; 16];
            reply[4..8].copy_from_slice(&packet[12..16]);
            reply[8..].copy_from_slice(&[3; 8]);
            socket.send_to(&reply, from).unwrap();
            let (length, from) = socket.recv_from(&mut packet).unwrap();
            assert_eq!(length, 98);
            let mut reply = [0; 20];
            reply[..4].copy_from_slice(&1u32.to_be_bytes());
            reply[4..8].copy_from_slice(&packet[12..16]);
            reply[8..12].copy_from_slice(&1800u32.to_be_bytes());
            socket.send_to(&reply, from).unwrap();
            packet[36..56].to_vec()
        });
        let mut job = discovery_job(7, 0);
        job.source.trackers = vec![url.clone()];
        let state = AnnounceState::default();
        job.announcements.insert(url.clone(), state);
        let id = job.status.id.clone();
        let jobs: Jobs = Arc::new(Mutex::new(BTreeMap::from([(id.clone(), job)])));
        let settings = [example_identity(&["127.0.0.1"])];
        let identities = identity::Identities::new(&settings, &[5; 12]);
        let task = select_announce(&config, &jobs, &mut None).unwrap();
        announce(&transport::Direct, task, 6881, &identities, &jobs);
        let peer_id = worker.join().unwrap();
        assert!(peer_id.starts_with(b"-XX1234-"));
        assert_eq!(peer_id, identities.of(&id, [url.as_str()]).peer_id);
        let map = jobs.lock().unwrap();
        let state = &map[&id].announcements[&url];
        assert_eq!(state.last_error, None);
        assert_ne!(state.last_at, 0);
    }

    #[test]
    fn a_new_transfer_asks_its_erroring_tracker_again_quickly_then_backs_off() {
        let config = discovery_configuration();
        // An unsupported scheme fails at once, as an unregistered torrent does.
        let url = "wss://tracker.example/announce";
        let jobs_with = |fresh| -> (Jobs, String) {
            let mut job = discovery_job(7, 0);
            job.fresh = fresh;
            job.source.trackers = vec![url.into()];
            let due = Instant::now() - Duration::from_secs(1);
            job.announcements.insert(
                url.into(),
                AnnounceState {
                    next: due,
                    retry_after: due,
                    ..AnnounceState::default()
                },
            );
            let id = job.status.id.clone();
            (
                Arc::new(Mutex::new(BTreeMap::from([(id.clone(), job)]))),
                id,
            )
        };
        let ask = |jobs: &Jobs, id: &str| {
            let task = select_announce(&config, jobs, &mut None).unwrap();
            announce(&transport::Direct, task, 6881, &mynou(), jobs);
            let map = jobs.lock().unwrap();
            let state = &map[id].announcements[url];
            assert!(state.last_error.is_some());
            state.next.saturating_duration_since(Instant::now())
        };
        let (jobs, id) = jobs_with(true);
        let wait = ask(&jobs, &id);
        assert!(
            wait > Duration::from_secs(5) && wait <= FAST_ANNOUNCE,
            "{wait:?}"
        );
        // Still unknown once the window is over: the usual wait.
        {
            let mut map = jobs.lock().unwrap();
            let state = map
                .get_mut(&id)
                .unwrap()
                .announcements
                .get_mut(url)
                .unwrap();
            state.first = Some(
                Instant::now()
                    .checked_sub(FAST_ANNOUNCE_WINDOW)
                    .expect("uptime exceeds the window"),
            );
            state.next = Instant::now();
            state.retry_after = Instant::now();
        }
        let wait = ask(&jobs, &id);
        assert!(wait > Duration::from_secs(25), "{wait:?}");
        // A transfer restored from an earlier run waits as usual at once.
        let (jobs, id) = jobs_with(false);
        let wait = ask(&jobs, &id);
        assert!(wait > Duration::from_secs(25), "{wait:?}");
    }

    #[test]
    fn seed_queue_pages_past_paused_heads_and_reorders_without_payload_hydration() {
        let root = std::env::temp_dir().join(format!(
            "mynou-seed-queue-{}",
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let mut config = discovery_configuration();
        config.state_dir = root.join("state");
        config.data_dir = root.join("data");
        mkdir_private(&config.state_dir).unwrap();
        mkdir_private(&config.data_dir).unwrap();
        let mut index = index::TransferIndex::open(&mut config).unwrap();
        for n in 1..=202u8 {
            let mut job = discovery_job(n, 0);
            job.status.ready = true;
            job.control.user_paused = n <= 200;
            index.save(&job).unwrap();
        }
        let index = Arc::new(Mutex::new(index));
        let queue = queue::SeedQueue::new(1);
        let mut scan = queue::SeedScan::default();
        let first = discovery_job(201, 0).status.id;
        let second = discovery_job(202, 0).status.id;
        queue.advance(&index, &mut scan, None).unwrap();
        assert!(!queue.allowed(&first));
        queue.advance(&index, &mut scan, None).unwrap();
        assert!(queue.allowed(&first));
        assert!(!queue.allowed(&second));
        let mut promoted = discovery_job(202, 0);
        promoted.status.ready = true;
        promoted.control.priority = 10;
        index.lock().unwrap().save(&promoted).unwrap();
        queue.advance(&index, &mut scan, None).unwrap();
        assert!(queue.allowed(&second));
        assert!(!queue.allowed(&first));
        let busy: AdmissionGate = Arc::new(|_| Ok(false));
        queue.advance(&index, &mut scan, Some(&busy)).unwrap();
        assert!(queue.allowed(&second));
        promoted.control.user_paused = true;
        index.lock().unwrap().save(&promoted).unwrap();
        queue.advance(&index, &mut scan, None).unwrap();
        queue.advance(&index, &mut scan, None).unwrap();
        assert!(queue.allowed(&first));
        assert!(!queue.allowed(&second));
        promoted.control.user_paused = false;
        index.lock().unwrap().save(&promoted).unwrap();
        let denied = second.clone();
        let admission: AdmissionGate = Arc::new(move |id| Ok(id != denied));
        queue.advance(&index, &mut scan, Some(&admission)).unwrap();
        queue.advance(&index, &mut scan, Some(&admission)).unwrap();
        assert!(queue.allowed(&first));
        assert!(!queue.allowed(&second));
        // Settings change the limit while the client runs. Without one,
        // every seed goes on at once.
        queue.set_limit(0);
        assert!(queue.allowed(&first) && queue.allowed(&second));
        // A new limit chooses as a start does, once its scan is complete.
        queue.set_limit(1);
        let mut scan = queue::SeedScan::default();
        queue.advance(&index, &mut scan, Some(&admission)).unwrap();
        assert!(queue.allowed(&second));
        queue.advance(&index, &mut scan, Some(&admission)).unwrap();
        assert!(queue.allowed(&first));
        assert!(!queue.allowed(&second));
        queue.set_limit(2);
        let mut scan = queue::SeedScan::default();
        queue.advance(&index, &mut scan, None).unwrap();
        assert!(!queue.allowed(&second));
        queue.advance(&index, &mut scan, None).unwrap();
        assert!(queue.allowed(&first) && queue.allowed(&second));
        drop(index);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_encrypted_handshake_finds_its_torrent_past_the_first_index_page() {
        let root = std::env::temp_dir().join(format!(
            "mynou-wire-marker-{}",
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let mut config = discovery_configuration();
        config.state_dir = root.join("state");
        config.data_dir = root.join("data");
        mkdir_private(&config.state_dir).unwrap();
        mkdir_private(&config.data_dir).unwrap();
        let mut index = index::TransferIndex::open(&mut config).unwrap();
        for n in 1..=202u8 {
            index.save(&discovery_job(n, 0)).unwrap();
        }
        let marker = mse::torrent_marker(&[202; 20]);
        let found = index.wire_matching(|wire| mse::torrent_marker(wire) == marker);
        assert_eq!(found.unwrap(), Some([202; 20]));
        assert_eq!(index.wire_matching(|_| false).unwrap(), None);
        drop(index);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_many_tracker_job_does_not_monopolize_discovery_selection() {
        let first = discovery_job(1, 3);
        let second = discovery_job(2, 1);
        let ids = [first.status.id.clone(), second.status.id.clone()];
        let jobs = Arc::new(Mutex::new(BTreeMap::from([
            (ids[0].clone(), first),
            (ids[1].clone(), second),
        ])));
        let mut cursor = None;
        let config = discovery_configuration();
        assert_eq!(
            select_announce(&config, &jobs, &mut cursor).unwrap().id,
            ids[0]
        );
        assert_eq!(
            select_announce(&config, &jobs, &mut cursor).unwrap().id,
            ids[1]
        );
        assert_eq!(
            select_announce(&config, &jobs, &mut cursor).unwrap().id,
            ids[0]
        );
    }

    #[test]
    fn ready_torrents_share_seed_discovery_even_when_the_first_is_due_again() {
        let mut first = discovery_job(1, 0);
        let mut second = discovery_job(2, 0);
        first.status.ready = true;
        second.status.ready = true;
        let ids = [first.status.id.clone(), second.status.id.clone()];
        let jobs = Arc::new(Mutex::new(BTreeMap::from([
            (ids[0].clone(), first),
            (ids[1].clone(), second),
        ])));
        let config = discovery_configuration();
        let mut cursor = None;
        assert_eq!(
            select_seed_dht(&config, &jobs, &mut cursor).unwrap().id,
            ids[0]
        );
        jobs.lock().unwrap().get_mut(&ids[0]).unwrap().dht_in_flight = false;
        assert_eq!(
            select_seed_dht(&config, &jobs, &mut cursor).unwrap().id,
            ids[1]
        );
    }
    #[test]
    fn retained_inventory_stays_cold_and_pages_survive_mutations_and_restart() {
        let root = std::env::temp_dir().join(format!(
            "mynou-transfer-cold-{}-{}",
            std::process::id(),
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let state = root.join("state");
        mkdir_private(&root).unwrap();
        mkdir_private(&state).unwrap();
        let config = DownloadConfig {
            data_dir: root.join("data"),
            state_dir: state.clone(),
            listen_port: 0,
            seed: false,
            dht: false,
            pex: false,
            max_active: 1,
            max_seeding: 0,
            max_peers: 1,
            min_free_bytes: 0,
        };
        const RETAINED: usize = 384;
        for n in 1..=RETAINED {
            let id = format!("{n:040x}");
            atomic_write(
                &state.join(format!("{id}.source")),
                format!("magnet:?xt=urn:btih:{id}").as_bytes(),
            )
            .unwrap();
            let mut control = TorrentControl::new(id.clone(), n as u64).unwrap();
            control.user_paused = true;
            control.downloaded_bytes = n as u64;
            atomic_write(
                &state.join(format!("{id}.control")),
                &control.encode().unwrap(),
            )
            .unwrap();
        }
        {
            // Retained transfers as an earlier run of this client left them.
            let mut index = index::TransferIndex::open(&mut config.clone()).unwrap();
            for n in 1..=RETAINED {
                index
                    .save(&load_job(&config, &format!("{n:040x}")).unwrap())
                    .unwrap();
            }
        }
        let mut client = Client::open(config.clone()).unwrap();
        assert_eq!(
            client.jobs.lock().unwrap().len(),
            0,
            "startup must not hydrate retained paused transfers"
        );
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        loop {
            let (page, next) = client.statuses_page(cursor.as_deref(), 31).unwrap();
            assert!(page.len() <= 31);
            for status in page {
                assert!(seen.insert(status.id.clone()));
                client.set_priority(&status.id, 7).unwrap();
                assert!(client.controls(&status.id).unwrap().user_paused);
            }
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen.len(), RETAINED);
        assert!(client.jobs.lock().unwrap().len() <= config.resident(33));
        assert_eq!(
            client.aggregate_stats().unwrap(),
            (RETAINED as u64, (RETAINED * (RETAINED + 1) / 2) as u64, 0)
        );
        client.stop.store(true, Ordering::Release);
        if let Some(manager) = client.manager.take() {
            manager.join().unwrap();
        }
        drop(client);
        // Routine open ignores state files the index does not name.
        atomic_write(
            &state.join("ffffffffffffffffffffffffffffffffffffffff.source"),
            b"invalid ignored unindexed file",
        )
        .unwrap();
        let client = Client::open(config).unwrap();
        assert_eq!(client.jobs.lock().unwrap().len(), 0);
        let id = format!("{:040x}", RETAINED);
        assert_eq!(client.controls(&id).unwrap().priority, 7);
        assert!(client.contains(&id).unwrap());
        assert_eq!(client.transfer_stats(&id).unwrap(), (RETAINED as u64, 0));
        drop(client);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_running_client_takes_new_limits_without_reopening() {
        let root = std::env::temp_dir().join(format!(
            "mynou-transfer-tuning-{}-{}",
            std::process::id(),
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let config = DownloadConfig {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            listen_port: 0,
            seed: true,
            dht: false,
            pex: false,
            max_active: 1,
            max_seeding: 0,
            max_peers: 4,
            min_free_bytes: 0,
        };
        let allowed: AdmissionGate = Arc::new(|_| Ok(true));
        let client = Client::open_with_policy_and_admission(
            config.clone(),
            TransferPolicy::default(),
            allowed,
            transport::direct(),
        )
        .unwrap();
        let port = client.listen_port();
        let id = "0123456789012345678901234567890123456789";
        client.ensure(&format!("magnet:?xt=urn:btih:{id}")).unwrap();
        let tuned = DownloadConfig {
            max_active: 3,
            max_seeding: 2,
            max_peers: 9,
            min_free_bytes: 7,
            ..config.clone()
        };
        let policy = TransferPolicy {
            download_limit_bps: 1_000_000,
            upload_limit_bps: 500_000,
            seed_ratio_milli: Some(1_500),
            seed_time_secs: Some(3_600),
        };
        let mode = ClientMode {
            fetch: true,
            check_limit_bps: 4_096,
            ..ClientMode::default()
        };
        client.reconfigure(&tuned, &policy, &mode).unwrap();
        let now = client.tuned();
        assert_eq!((now.max_active, now.max_seeding, now.max_peers), (3, 2, 9));
        assert_eq!(now.min_free_bytes, 7);
        assert_eq!(client.policy.tuning.defaults(), policy);
        assert_eq!(client.policy.download.limit(), 1_000_000);
        assert_eq!(client.policy.upload.limit(), 500_000);
        assert_eq!(client.policy.tuning.check_limit_bps(), 4_096);
        // The transfer and the listener stay as they were.
        assert!(client.contains(id).unwrap());
        assert_eq!(client.listen_port(), port);
        // What needs the client opened again is refused, and changes nothing.
        for refused in [
            DownloadConfig {
                data_dir: root.join("elsewhere"),
                ..tuned.clone()
            },
            DownloadConfig {
                seed: false,
                ..tuned.clone()
            },
            DownloadConfig {
                dht: true,
                ..tuned.clone()
            },
        ] {
            let lowered = DownloadConfig {
                max_active: 1,
                ..refused
            };
            assert!(client.reconfigure(&lowered, &policy, &mode).is_err());
        }
        let seed_only = ClientMode {
            fetch: false,
            ..mode.clone()
        };
        assert!(client.reconfigure(&tuned, &policy, &seed_only).is_err());
        // A transfer running when identities changed would show two.
        let identity = ClientIdentity {
            trackers: vec!["tracker.invalid".into()],
            user_agent: "Example/1.0".into(),
            peer_id_prefix: "-EX0100-".into(),
            client_name: None,
        };
        let shown = ClientMode {
            identities: vec![identity],
            ..mode.clone()
        };
        assert!(client.reconfigure(&tuned, &policy, &shown).is_err());
        let invalid = TransferPolicy {
            seed_ratio_milli: Some(0),
            ..policy.clone()
        };
        assert!(client.reconfigure(&config, &invalid, &mode).is_err());
        assert_eq!(client.tuned().max_active, 3);
        assert_eq!(client.policy.tuning.defaults(), policy);
        drop(client);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_lowered_download_limit_queues_the_last_downloads_in_order() {
        let id = |byte: u8| discovery_job(byte, 0).status.id;
        let mut jobs = BTreeMap::new();
        for byte in 1..=4u8 {
            let mut job = discovery_job(byte, 0);
            job.running = true;
            job.control.queue_order = u64::from(byte);
            jobs.insert(job.status.id.clone(), job);
        }
        jobs.get_mut(&id(4)).unwrap().control.priority = 10;
        jobs.get_mut(&id(3)).unwrap().check.checking = true;
        let cancelled =
            |jobs: &BTreeMap<String, Job>, byte| jobs[&id(byte)].cancel.load(Ordering::Acquire);
        queue_excess(&mut jobs, 2);
        // The higher priority and the first in the queue go on; a check
        // finishes; the other download waits for its turn.
        assert!(!cancelled(&jobs, 4) && !cancelled(&jobs, 1));
        assert!(!cancelled(&jobs, 3));
        assert!(cancelled(&jobs, 2));
        assert_eq!(jobs[&id(2)].status.message, "Download queued");
        assert!(!jobs[&id(2)].paused && !jobs[&id(2)].failed);
        // Within the limit, nothing else stops.
        queue_excess(&mut jobs, 3);
        assert!(!cancelled(&jobs, 1) && !cancelled(&jobs, 3));
    }

    #[test]
    fn offline_pause_fences_cold_admission_and_reserved_marker_identity_never_writes() {
        let root = std::env::temp_dir().join(format!(
            "mynou-transfer-offline-{}-{}",
            std::process::id(),
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let config = DownloadConfig {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            listen_port: 0,
            seed: false,
            dht: false,
            pex: false,
            max_active: 1,
            max_seeding: 0,
            max_peers: 1,
            min_free_bytes: 0,
        };
        let denied: AdmissionGate = Arc::new(|_| Ok(false));
        let client = Client::open_with_policy_and_admission(
            config.clone(),
            TransferPolicy::default(),
            denied,
            transport::direct(),
        )
        .unwrap();
        let id = "0123456789012345678901234567890123456789";
        client.ensure(&format!("magnet:?xt=urn:btih:{id}")).unwrap();
        let reserved = "0000000000000000000000000000000000000000";
        assert!(
            client
                .ensure(&format!("magnet:?xt=urn:btih:{reserved}"))
                .is_err()
        );
        assert!(!config.state_dir.join(format!("{reserved}.source")).exists());
        assert!(
            !config
                .state_dir
                .join(format!("{reserved}.control"))
                .exists()
        );
        drop(client);
        pause_persisted(&config, id).unwrap();
        let client = Client::open(config.clone()).unwrap();
        let status = client.check(id).unwrap();
        assert_eq!(status.message, "Download paused");
        assert!(!client.controls(id).unwrap().user_paused);
        thread::sleep(Duration::from_millis(75));
        let map = client.jobs.lock().unwrap();
        let job = map.get(id).unwrap();
        assert!(job.paused);
        assert!(!job.running);
        drop(map);
        drop(client);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_private_transfer_with_payload_runs_whatever_its_requests_say() {
        let root = std::env::temp_dir().join(format!(
            "mynou-transfer-owed-{}-{}",
            std::process::id(),
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let config = DownloadConfig {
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
        };
        // A one-piece torrent that names no tracker, retained with `downloaded`
        // payload bytes counted.
        let retain = |name: &[u8], private: bool, downloaded: u64, order: u64| {
            let mut info = vec![
                (&b"name"[..], Value::Bytes(name.to_vec())),
                (b"length", Value::Int(BLOCK as i64)),
                (b"piece length", Value::Int(BLOCK as i64)),
                (b"pieces", Value::Bytes(vec![0; 20])),
            ];
            if private {
                info.push((b"private", Value::Int(1)));
            }
            let info = discovery::value_dict(&info);
            let metainfo = crate::bencode::encode(&discovery::value_dict(&[(b"info", info)]));
            let id = hex(&Meta::parse(&metainfo).unwrap().v1.unwrap());
            atomic_write(&config.state_dir.join(format!("{id}.torrent")), &metainfo).unwrap();
            let mut control = TorrentControl::new(id.clone(), order).unwrap();
            control.downloaded_bytes = downloaded;
            atomic_write(
                &config.state_dir.join(format!("{id}.control")),
                &control.encode().unwrap(),
            )
            .unwrap();
            index_handmade_transfer(&config, &id).unwrap();
            id
        };
        let owed = retain(b"owed.bin", true, 1, 1);
        let empty = retain(b"empty.bin", true, 0, 2);
        let public = retain(b"public.bin", false, 1, 3);
        // Every request of every transfer was cancelled.
        let client = Client::open_with_policy_and_admission(
            config.clone(),
            TransferPolicy::default(),
            Arc::new(|_| Ok(false)),
            transport::direct(),
        )
        .unwrap();
        let admitted = |id: &str| {
            client.check(id).unwrap();
            client.jobs.lock().unwrap().get(id).unwrap().admitted
        };
        assert!(admitted(&owed));
        assert!(!admitted(&empty));
        assert!(!admitted(&public));
        assert!(client.release(&owed).unwrap());
        assert!(!client.release(&empty).unwrap());
        assert!(!client.release(&public).unwrap());
        let paused = |id: &str| client.jobs.lock().unwrap().get(id).unwrap().paused;
        assert!(!paused(&owed));
        assert!(paused(&empty) && paused(&public));
        assert!(!config.state_dir.join(format!("{owed}.paused")).exists());
        // A pause by hand outlasts any release.
        client.pause(&owed).unwrap();
        assert!(client.release(&owed).unwrap());
        assert!(client.controls(&owed).unwrap().user_paused);
        drop(client);
        // A restart keeps both answers.
        let client = Client::open_with_policy_and_admission(
            config.clone(),
            TransferPolicy::default(),
            Arc::new(|_| Ok(false)),
            transport::direct(),
        )
        .unwrap();
        client.check(&owed).unwrap();
        client.check(&public).unwrap();
        let jobs = client.jobs.lock().unwrap();
        assert!(jobs.get(&owed).unwrap().admitted);
        assert!(!jobs.get(&public).unwrap().admitted);
        assert!(jobs.get(&public).unwrap().paused);
        drop(jobs);
        drop(client);
        fs::remove_dir_all(root).unwrap();
    }

    /// One scripted inbound connection; records how much was read and when the
    /// client drops it.
    struct Inbound {
        input: Vec<u8>,
        read: Arc<AtomicU64>,
        dropped: Arc<AtomicBool>,
    }

    impl Read for Inbound {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.input.is_empty() {
                return Ok(0);
            }
            let n = buffer.len().min(self.input.len());
            buffer[..n].copy_from_slice(&self.input[..n]);
            self.input.drain(..n);
            self.read.fetch_add(n as u64, Ordering::SeqCst);
            Ok(n)
        }
    }

    impl Write for Inbound {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl crate::net::NetworkStream for Inbound {
        fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }

        fn set_write_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Drop for Inbound {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct InboundListener(Mutex<Option<Inbound>>);

    impl transport::NetworkListener for InboundListener {
        fn accept(&self) -> std::io::Result<(Box<dyn crate::net::NetworkStream>, SocketAddr)> {
            match self.0.lock().unwrap().take() {
                Some(stream) => Ok((Box::new(stream), "198.51.100.9:6881".parse().unwrap())),
                None => Err(std::io::ErrorKind::WouldBlock.into()),
            }
        }

        fn port(&self) -> u16 {
            51413
        }
    }

    /// A network with only a listener: any outbound attempt is an error.
    struct ListenOnly {
        bound: Mutex<Vec<SocketAddr>>,
        inbound: Mutex<Option<Inbound>>,
    }

    impl transport::Network for ListenOnly {
        fn connect(
            &self,
            _: SocketAddr,
            _: Duration,
        ) -> Result<Box<dyn crate::net::NetworkStream>> {
            Err("No peer connection in this fixture".into())
        }

        fn resolve(&self, _: &str, _: Instant) -> Result<Vec<SocketAddr>> {
            Err("No resolver in this fixture".into())
        }

        fn datagram(&self, _: bool) -> Result<Box<dyn crate::net::NetworkDatagram>> {
            Err("No UDP in this fixture".into())
        }

        fn http(&self) -> crate::net::HttpClient {
            unreachable!("the listener fixture never uses HTTP")
        }

        fn listen(&self, address: SocketAddr) -> Result<Box<dyn transport::NetworkListener>> {
            self.bound.lock().unwrap().push(address);
            Ok(Box::new(InboundListener(Mutex::new(
                self.inbound.lock().unwrap().take(),
            ))))
        }
    }

    #[test]
    fn inbound_peers_arrive_through_the_client_network() {
        let root = std::env::temp_dir().join(format!(
            "mynou-inbound-network-{}-{}",
            std::process::id(),
            hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        let config = DownloadConfig {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            listen_port: 6999,
            seed: true,
            dht: false,
            pex: false,
            max_active: 1,
            max_seeding: 0,
            max_peers: 1,
            min_free_bytes: 0,
        };
        let mut handshake = vec![19];
        handshake.extend_from_slice(b"BitTorrent protocol");
        handshake.extend_from_slice(&[0; 8]);
        handshake.extend_from_slice(&[0x5a; 20]);
        handshake.extend_from_slice(&[0x33; 20]);
        let read = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let network = Arc::new(ListenOnly {
            bound: Mutex::new(Vec::new()),
            inbound: Mutex::new(Some(Inbound {
                input: handshake,
                read: read.clone(),
                dropped: dropped.clone(),
            })),
        });
        let client = Client::open_with_policy_and_admission(
            config,
            TransferPolicy::default(),
            Arc::new(|_| Ok(true)),
            network.clone(),
        )
        .unwrap();
        assert_eq!(
            *network.bound.lock().unwrap(),
            vec![SocketAddr::from(([0, 0, 0, 0], 6999))]
        );
        assert_eq!(client.listen_port(), 51413);
        let end = Instant::now() + Duration::from_secs(5);
        while !dropped.load(Ordering::SeqCst) && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(read.load(Ordering::SeqCst), 68);
        drop(client);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
#[path = "torrent/tunnel_tests.rs"]
mod tunnel_tests;

#[cfg(test)]
#[path = "torrent/load_tests.rs"]
mod load_tests;
