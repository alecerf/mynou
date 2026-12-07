//! The transfer table: one compact row per transfer, every transfer at once,
//! for a list that sorts, filters and searches them all, as a torrent client
//! does.
//!
//! A loaded transfer is read from memory. Another is read from its catalog
//! record, again only when that record changed, and its metadata is read
//! once: name, size, trackers and folder never change for a torrent. Speeds
//! are measured here, between two readings of each transfer's counters at
//! least `SAMPLE` apart, whoever asks. The transfers that seed the same data
//! are grouped here too, again only when one of them came, left or moved.
#[path = "rows/shares.rs"]
mod shares;

use super::*;
use crate::json::Value as Json;
use std::cmp::Ordering as Cmp;

/// Rows of one reply; a larger catalog is reported as truncated.
pub(crate) const MAX_ROWS: usize = 10_000;
/// Bytes of a name or a message in a row.
const MAX_TEXT: usize = 512;
/// The shortest time between two readings of a transfer's counters.
const SAMPLE: Duration = Duration::from_millis(750);
/// A longer time between two readings gives an average, not a speed.
const STALE_SAMPLE: Duration = Duration::from_secs(10);
/// Characters of a search.
const MAX_SEARCH: usize = 200;

/// What the table knows of a transfer between two replies.
#[derive(Default)]
pub(crate) struct Cache {
    /// What never changes for a torrent, read once.
    summaries: BTreeMap<String, Summary>,
    /// The catalog records of transfers not loaded, by snapshot digest.
    stored: BTreeMap<String, Stored>,
    /// Every transfer in catalog order, as of `revision`.
    ids: Vec<String>,
    revision: Option<u64>,
    meters: BTreeMap<String, Meter>,
    /// The device and inode of each transfer's files, from its checkpoint.
    identities: BTreeMap<String, Identity>,
    /// The transfers that seed the same data, as of the summaries and
    /// identities above, unless `regroup` says they changed since.
    groups: shares::Groups,
    regroup: bool,
}

/// The device and inode of a transfer's files, as its checkpoint says.
struct Identity {
    /// Whether the transfer was complete, and checking, when it was read:
    /// a check that ends or a download that completes saves another.
    read_when: (bool, bool),
    inodes: Vec<(u64, u64)>,
}

/// A torrent's identity, files and place, read once.
#[derive(Clone, Default)]
struct Summary {
    name: Option<String>,
    /// Bytes of every file, padding left out.
    total: u64,
    /// Each file's path and length, for a selection of some files.
    files: Vec<(String, u64)>,
    /// The host of the first tracker; none for a trackerless torrent.
    tracker: Option<String>,
    /// How many trackers it names; unknown when its state was unreadable.
    trackers: Option<usize>,
    folder: String,
    added_at: Option<u64>,
    /// Added to a folder to seed only what is there.
    seed_only: bool,
    /// The transfer whose files a cross-seed reuses.
    source_id: Option<String>,
    /// Downloaded by Mynou into a folder of its own, not added to a folder
    /// and not a cross-seed.
    own: bool,
    /// Built from the metadata: a magnet still waiting for it is read again.
    complete: bool,
}

impl Summary {
    /// Whether the two say the same of where the transfer's data is.
    fn same_place(&self, other: &Self) -> bool {
        self.folder == other.folder
            && self.files == other.files
            && self.source_id == other.source_id
            && self.own == other.own
            && self.tracker == other.tracker
    }
}

/// What a catalog record says of a transfer that is not loaded.
#[derive(Clone)]
struct Stored {
    digest: [u8; 32],
    paused: bool,
    failed: bool,
    ready: bool,
    selected_ready: bool,
    seed_limited: bool,
    progress: f64,
    message: String,
    downloaded: u64,
    uploaded: u64,
    priority: i32,
    selection: FileSelection,
    cross_seed: bool,
}

/// Two readings of a transfer's payload counters, and the speeds between.
struct Meter {
    at: Instant,
    down: u64,
    up: u64,
    down_bps: f64,
    up_bps: f64,
}

/// What a transfer's trackers said lately, as one status.
#[derive(Clone, Default)]
struct Trackers {
    status: &'static str,
    message: Option<String>,
    seeds: Option<u64>,
    peers: Option<u64>,
}

/// One transfer, as the table shows it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Row {
    pub id: String,
    pub name: Option<String>,
    /// What the transfer was downloaded for, from the requests it serves.
    pub title: Option<String>,
    /// `movie` or `series`, from the same requests.
    pub category: Option<&'static str>,
    /// The transfer's own status, as `GET /api/transfers` names it.
    pub status: &'static str,
    pub paused: bool,
    pub running: bool,
    pub seed_only: bool,
    /// The transfer a cross-seed reuses, whose requests label it too.
    pub source_id: Option<String>,
    pub progress: f64,
    /// Bytes of the selected files.
    pub size: u64,
    pub done: u64,
    pub left: u64,
    pub down_bps: u64,
    pub up_bps: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    /// Peers connected now: those with every piece, then the others.
    pub seeds: u64,
    pub peers: u64,
    /// The largest counts a tracker gave for the whole swarm.
    pub swarm_seeds: Option<u64>,
    pub swarm_peers: Option<u64>,
    pub tracker: Option<String>,
    pub tracker_status: &'static str,
    pub tracker_message: Option<String>,
    pub added_at: Option<u64>,
    pub folder: String,
    pub message: String,
    pub priority: i32,
    /// The key of the transfers that seed the same data as this one.
    pub shared_group: Option<String>,
    /// How many other transfers seed the same data.
    pub shared_count: usize,
    /// A loaded transfer that finishes and seeds even once no request owns
    /// it; the requests say whether none does.
    pub owes_seeding: bool,
    /// Its tracker host is the only one its data is on: no transfer that
    /// seeds the same data is on another tracker host.
    pub only_tracker: bool,
}

/// Every row, and what all of them move together.
#[derive(Default)]
pub(crate) struct Table {
    pub rows: Vec<Row>,
    pub truncated: bool,
}

impl Row {
    /// The group a status belongs to, as the table's filters name it. A
    /// transfer whose trackers last answered with an error, and none without,
    /// is errored, whatever it does: that swarm no longer lists it. Only the
    /// report changes; the transfer runs as before. A paused transfer
    /// contacts no tracker, so it stays paused unless the last answer it had
    /// was an error.
    pub fn state(&self) -> &'static str {
        if self.tracker_status == "error" {
            "errored"
        } else {
            state_of(self.status)
        }
    }
    /// Downloading, with bytes left, but receiving none at the last reading.
    pub fn stalled(&self) -> bool {
        self.status == "downloading" && self.running && self.left > 0 && self.down_bps == 0
    }
    /// Seconds left at the current download speed, while downloading.
    pub fn eta(&self) -> Option<u64> {
        (self.status == "downloading" && self.down_bps > 0 && self.left > 0)
            .then(|| self.left.div_ceil(self.down_bps))
    }
    /// Uploaded over downloaded. A torrent that came complete, such as a
    /// seed added over files already here, counts what it holds instead.
    pub fn ratio(&self) -> Option<f64> {
        let base = if self.downloaded.saturating_mul(100) < self.done {
            self.done
        } else {
            self.downloaded
        };
        if base == 0 {
            return None;
        }
        let ratio = self.uploaded as f64 / base as f64;
        Some((ratio * 1000.0).round() / 1000.0)
    }
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
    fn to_json(&self) -> Json {
        let text = |value: &Option<String>| value.clone().map_or(Json::Null, Json::String);
        let count = |value: Option<u64>| value.map_or(Json::Null, |n| Json::Number(n as f64));
        let mut value = Json::object();
        value.insert("id", self.id.as_str());
        value.insert("name", text(&self.name));
        value.insert("title", text(&self.title));
        value.insert("category", self.category.map_or(Json::Null, Json::from));
        value.insert("status", self.status);
        value.insert("state", self.state());
        value.insert("paused", self.paused);
        value.insert("running", self.running);
        value.insert("seed_only", self.seed_only);
        let progress = (self.progress.clamp(0.0, 1.0) * 10_000.0).round() / 10_000.0;
        value.insert("progress", Json::Number(progress));
        value.insert("size_bytes", self.size.to_string());
        value.insert("done_bytes", self.done.to_string());
        value.insert("left_bytes", self.left.to_string());
        value.insert("down_bps", Json::Number(self.down_bps as f64));
        value.insert("up_bps", Json::Number(self.up_bps as f64));
        value.insert("eta_secs", count(self.eta()));
        value.insert("ratio", self.ratio().map_or(Json::Null, Json::Number));
        value.insert("downloaded_bytes", self.downloaded.to_string());
        value.insert("uploaded_bytes", self.uploaded.to_string());
        value.insert("seeds", Json::Number(self.seeds as f64));
        value.insert("peers", Json::Number(self.peers as f64));
        value.insert("swarm_seeds", count(self.swarm_seeds));
        value.insert("swarm_peers", count(self.swarm_peers));
        value.insert("tracker", text(&self.tracker));
        value.insert("tracker_status", self.tracker_status);
        value.insert("tracker_message", text(&self.tracker_message));
        value.insert("added_at", count(self.added_at));
        value.insert("folder", self.folder.as_str());
        value.insert("message", self.message.as_str());
        value.insert("priority", Json::Number(f64::from(self.priority)));
        value.insert("shared_group", text(&self.shared_group));
        value.insert("shared_count", Json::Number(self.shared_count as f64));
        value.insert("only_tracker", self.only_tracker);
        value
    }
}

/// The group of a transfer status: what the table's filters count.
pub(crate) fn state_of(status: &str) -> &'static str {
    match status {
        "downloading" => "downloading",
        "ready" | "selected_ready" => "seeding",
        "paused" => "paused",
        "verifying" => "checking",
        "failed" => "errored",
        "seed_limited" => "finished",
        _ => "queued",
    }
}

const STATES: [&str; 7] = [
    "downloading",
    "seeding",
    "paused",
    "checking",
    "queued",
    "errored",
    "finished",
];
/// Filters over every status: transfers added to seed only, and those whose
/// data other transfers seed too.
const EXTRA_STATES: [&str; 2] = ["seed_only", "cross_seeded"];
const TRACKER_STATES: [&str; 7] = [
    "working",
    "warning",
    "error",
    "announcing",
    "waiting",
    "idle",
    "none",
];

/// Text kept to a bound, without control characters.
fn clean(text: &str, limit: usize) -> String {
    let mut result = String::new();
    for character in text.chars().filter(|character| !character.is_control()) {
        if result.len() + character.len_utf8() > limit {
            break;
        }
        result.push(character);
    }
    result
}

/// The host of a tracker, without its scheme, port, path or query: the path
/// and query often carry a private passkey, which never leaves the service.
fn tracker_name(url: &str) -> Option<String> {
    let host = tracker_host(url);
    let host = match host.split_once("://") {
        Some((_, rest)) => rest,
        None => host.as_str(),
    };
    let host = match host.strip_prefix('[') {
        Some(address) => address.split(']').next().unwrap_or_default(),
        None => match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
            _ => host,
        },
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// The display name a magnet gives, until its metadata names the torrent.
fn magnet_name(source: &str) -> Option<String> {
    let query = source.strip_prefix("magnet:?")?;
    let value = query.split('&').find_map(|part| part.strip_prefix("dn="))?;
    let name = clean(&url_decode(value).ok()?, MAX_TEXT);
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// When a transfer was added: its oldest state file was written then.
fn added_at(config: &DownloadConfig, id: &str) -> Option<u64> {
    ["source", "torrent", "seed"]
        .iter()
        .filter_map(|suffix| {
            let path = config.state_dir.join(format!("{id}.{suffix}"));
            fs::symlink_metadata(path).ok()
        })
        .filter_map(|metadata| metadata.created().or_else(|_| metadata.modified()).ok())
        .filter_map(|at| at.duration_since(UNIX_EPOCH).ok())
        .map(|age| age.as_secs())
        .min()
}

/// What never changes for a loaded transfer; `added_at` is read apart, out
/// of every lock.
fn summary_of(config: &DownloadConfig, job: &Job) -> Summary {
    let (name, files) = match &job.meta {
        Some(meta) => (
            meta.files
                .iter()
                .find(|file| !file.padding)
                .and_then(|file| file.path.components().next())
                .map(|part| clean(&part.as_os_str().to_string_lossy(), MAX_TEXT)),
            meta.files
                .iter()
                .filter(|file| !file.padding)
                .map(|file| (file.path.to_string_lossy().into_owned(), file.length))
                .collect::<Vec<_>>(),
        ),
        None => (magnet_name(&job.source.original), Vec::new()),
    };
    let tracker = job.source.trackers.first().map(String::as_str);
    Summary {
        name,
        total: files.iter().map(|(_, length)| *length).sum(),
        files,
        tracker: tracker.and_then(tracker_name),
        trackers: Some(job.source.trackers.len()),
        folder: payload_base(config, &job.status.id, job.check.folder.as_deref())
            .to_string_lossy()
            .into_owned(),
        added_at: None,
        seed_only: job.check.seed_only,
        source_id: job.cross_seed.as_ref().map(|seed| seed.source_id.clone()),
        own: job.check.folder.is_none() && job.cross_seed.is_none(),
        complete: job.meta.is_some(),
    }
}

/// Bytes of the selected files.
fn selected(summary: &Summary, selection: &FileSelection) -> u64 {
    match selection {
        FileSelection::All => summary.total,
        FileSelection::Paths(paths) => summary
            .files
            .iter()
            .filter(|(path, _)| paths.contains(path))
            .map(|(_, length)| *length)
            .sum(),
    }
}

/// The trackers of a loaded transfer as one status: working when one
/// answers, with its warning if it gave one; otherwise the first error.
fn trackers_of(job: &Job) -> Trackers {
    if job.source.trackers.is_empty() {
        return Trackers {
            status: "none",
            ..Trackers::default()
        };
    }
    let mut working = false;
    let mut announcing = false;
    let mut warning = None;
    let mut error = None;
    let mut seeds: Option<u64> = None;
    let mut peers: Option<u64> = None;
    for url in job.source.trackers.iter().take(64) {
        let Some(state) = job.announcements.get(url) else {
            continue;
        };
        announcing |= state.in_flight;
        if let Some(message) = &state.last_error {
            error.get_or_insert_with(|| clean(message, MAX_TEXT));
        } else if state.last_at != 0 {
            working = true;
            if let Some(message) = &state.last_warning {
                warning.get_or_insert_with(|| clean(message, MAX_TEXT));
            }
        }
        seeds = seeds.max(state.seeders);
        peers = peers.max(state.leechers);
    }
    let (status, message) = if working {
        match warning {
            Some(warning) => ("warning", Some(warning)),
            None => ("working", None),
        }
    } else if error.is_some() {
        ("error", error)
    } else if announcing {
        ("announcing", None)
    } else if job.running || job.status.ready || job.status.selected_ready {
        ("waiting", None)
    } else {
        ("idle", None)
    };
    Trackers {
        status,
        message,
        seeds,
        peers,
    }
}

impl Meter {
    fn new(at: Instant, down: u64, up: u64) -> Self {
        Self {
            at,
            down,
            up,
            down_bps: 0.0,
            up_bps: 0.0,
        }
    }
    /// Takes a reading at least `SAMPLE` after the last one; returns the
    /// download and upload speeds, in bytes per second.
    fn read(&mut self, at: Instant, down: u64, up: u64) -> (u64, u64) {
        let elapsed = at.saturating_duration_since(self.at);
        if elapsed >= SAMPLE {
            let seconds = elapsed.as_secs_f64();
            let fresh = elapsed > STALE_SAMPLE;
            let speed = |before: u64, after: u64, last: f64| {
                let now = after.saturating_sub(before) as f64 / seconds;
                let speed = if fresh || last == 0.0 {
                    now
                } else {
                    last * 0.5 + now * 0.5
                };
                if speed < 1.0 { 0.0 } else { speed }
            };
            self.down_bps = speed(self.down, down, self.down_bps);
            self.up_bps = speed(self.up, up, self.up_bps);
            self.at = at;
            self.down = down;
            self.up = up;
        }
        (self.down_bps.round() as u64, self.up_bps.round() as u64)
    }
}

/// A loaded transfer's row before its summary and speeds are known.
struct Live {
    id: String,
    status: &'static str,
    paused: bool,
    running: bool,
    seed_only: bool,
    /// Every selected piece verified.
    complete: bool,
    progress: f64,
    verified: u64,
    left: Option<u64>,
    downloaded: u64,
    uploaded: u64,
    seeds: u64,
    peers: u64,
    trackers: Trackers,
    message: String,
    priority: i32,
    selection: FileSelection,
    owes_seeding: bool,
}

/// A transfer's row before its summary and speeds are known.
enum Raw {
    Loaded(Box<Live>),
    Stored(String),
}

impl Raw {
    fn loaded(client: &Client, job: &Job) -> Self {
        let seed_queued = client.policy.seed_queue.waiting(client.config.seed, job);
        let queued = seed_queued
            && !job.paused
            && !job.control.user_paused
            && !job.failed
            && !job.control.seed_limited;
        let connected = |seed: bool| {
            if !job.running {
                return 0;
            }
            job.live_peers
                .iter()
                .filter(|peer| peer.connected && peer.progress.is_some_and(|p| p >= 1.0) == seed)
                .count() as u64
        };
        let left = job.counters.selected_left.load(Ordering::Relaxed);
        Self::Loaded(Box::new(Live {
            id: job.status.id.clone(),
            status: if queued {
                "queued_seed"
            } else {
                transfer_state(job)
            },
            paused: job.paused || job.control.user_paused || job.check.held,
            running: job.running,
            seed_only: job.cross_seed.is_some() || job.check.seed_only,
            complete: job.status.ready || job.status.selected_ready,
            progress: job.status.progress,
            verified: job.counters.verified.load(Ordering::Relaxed),
            left: (left != UNKNOWN_LEFT).then_some(left),
            downloaded: job.counters.downloaded.load(Ordering::Relaxed),
            uploaded: job.counters.uploaded.load(Ordering::Relaxed),
            seeds: connected(true),
            peers: connected(false) + job.seeding_peers.len() as u64,
            trackers: trackers_of(job),
            message: clean(
                if queued {
                    "Waiting for a seed queue slot"
                } else {
                    &job.status.message
                },
                MAX_TEXT,
            ),
            priority: job.control.priority,
            selection: job.control.file_selection.clone(),
            owes_seeding: owes_swarm(job),
        }))
    }
}

impl Stored {
    fn of(digest: [u8; 32], record: &index::Record) -> Self {
        let paused = record.paused || record.control.user_paused;
        let message = if paused {
            "Download paused"
        } else if !record.current && !record.failed {
            "Verification required after restart"
        } else {
            &record.status.message
        };
        Self {
            digest,
            paused,
            failed: record.failed,
            ready: record.current && record.status.ready,
            selected_ready: record.current && record.status.selected_ready,
            seed_limited: record.control.seed_limited,
            progress: if record.current {
                record.status.progress
            } else {
                0.0
            },
            message: clean(message, MAX_TEXT),
            downloaded: record.control.downloaded_bytes,
            uploaded: record.control.uploaded_bytes,
            priority: record.control.priority,
            selection: record.control.file_selection.clone(),
            cross_seed: record.cross_seed,
        }
    }
    /// A record that could not be read: the transfer shows as failed.
    fn unreadable(digest: [u8; 32], error: &str) -> Self {
        Self {
            digest,
            paused: false,
            failed: true,
            ready: false,
            selected_ready: false,
            seed_limited: false,
            progress: 0.0,
            message: clean(error, MAX_TEXT),
            downloaded: 0,
            uploaded: 0,
            priority: 0,
            selection: FileSelection::All,
            cross_seed: false,
        }
    }
    fn status(&self, client: &Client, id: &str) -> &'static str {
        if self.paused {
            "paused"
        } else if self.failed {
            "failed"
        } else if self.ready && self.seed_limited {
            "seed_limited"
        } else if (self.ready || self.selected_ready)
            && client.config.seed
            && !client.policy.seed_queue.allowed(id)
        {
            "queued_seed"
        } else if self.ready {
            "ready"
        } else if self.selected_ready {
            "selected_ready"
        } else {
            "queued"
        }
    }
}

impl Client {
    /// Every transfer as a row of the transfer table, in catalog order. It
    /// gives up at `deadline` behind a lock another call holds, as one that
    /// waits on a disk that does not answer.
    pub(crate) fn rows(&self, deadline: Instant) -> Result<Table> {
        use crate::storage::lock_until;
        let mut cache = lock_until(&self.rows, deadline, "Transfer table lock is poisoned")?;
        let cache = &mut *cache;
        let now = Instant::now();
        let mut fresh = Vec::new();
        let mut raws = Vec::new();
        let truncated;
        {
            let jobs = lock_until(&self.jobs, deadline, "BitTorrent state lock is poisoned")?;
            let poisoned = "Native transfer index lock is poisoned";
            let mut index = lock_until(&self.index, deadline, poisoned)?;
            let revision = index.revision()?;
            let changed = cache.revision != Some(revision);
            if changed {
                cache.ids.clear();
                let mut after: Option<String> = None;
                loop {
                    let (ids, next, _, _) =
                        index.page(after.as_deref(), crate::inventory::MAX_PAGE_ROWS)?;
                    cache.ids.extend(ids);
                    match next {
                        Some(next) if cache.ids.len() <= MAX_ROWS => after = Some(next),
                        _ => break,
                    }
                }
                cache.revision = Some(revision);
            }
            truncated = cache.ids.len() > MAX_ROWS;
            for id in cache.ids.iter().take(MAX_ROWS) {
                if let Some(job) = jobs.get(id) {
                    let known = cache.summaries.get(id);
                    if known.is_none_or(|summary| !summary.complete) {
                        let summary = summary_of(&self.config, job);
                        cache.regroup |= known.is_none_or(|known| !known.same_place(&summary));
                        cache.summaries.insert(id.clone(), summary);
                        fresh.push(id.clone());
                    }
                    raws.push(Raw::loaded(self, job));
                    continue;
                }
                if changed || !cache.stored.contains_key(id) {
                    let Some(digest) = index.snapshot_digest(id)? else {
                        continue;
                    };
                    let known = cache.stored.get(id);
                    if known.is_none_or(|stored| stored.digest != digest) {
                        let stored = match index.get(id) {
                            Ok(Some(record)) => Stored::of(digest, &record),
                            Ok(None) => continue,
                            Err(error) => Stored::unreadable(digest, &error),
                        };
                        cache.stored.insert(id.clone(), stored);
                    }
                }
                raws.push(Raw::Stored(id.clone()));
            }
        }
        // What the catalog alone cannot say is read from the transfer's
        // state files, once, out of the transfer locks.
        for raw in &raws {
            let Raw::Stored(id) = raw else { continue };
            if cache.summaries.contains_key(id) {
                continue;
            }
            let summary = match load_job(&self.config, id) {
                Ok(job) => summary_of(&self.config, &job),
                Err(_) => Summary {
                    folder: payload_base(&self.config, id, None)
                        .to_string_lossy()
                        .into_owned(),
                    ..Summary::default()
                },
            };
            cache.summaries.insert(id.clone(), summary);
            cache.regroup = true;
            fresh.push(id.clone());
        }
        for id in fresh {
            let at = added_at(&self.config, &id);
            if let Some(summary) = cache.summaries.get_mut(&id) {
                summary.added_at = at;
            }
        }
        // The device and inode of a transfer's files are read from its
        // checkpoint again only once a check ended or a download completed.
        let mut unread = Vec::new();
        for raw in &raws {
            let (id, when) = match raw {
                Raw::Loaded(live) => (&live.id, (live.complete, live.status == "verifying")),
                Raw::Stored(id) => {
                    let stored = cache.stored.get(id);
                    let complete = stored.is_some_and(|known| known.ready || known.selected_ready);
                    (id, (complete, false))
                }
            };
            if cache
                .identities
                .get(id)
                .is_none_or(|known| known.read_when != when)
            {
                unread.push((id.clone(), when));
            }
        }
        for (id, read_when) in unread {
            let inodes = check::identities(&self.config, &id);
            let known = cache.identities.get(&id);
            cache.regroup |= known.map_or(!inodes.is_empty(), |known| known.inodes != inodes);
            cache.identities.insert(id, Identity { read_when, inodes });
        }
        let listed: BTreeSet<&str> = cache.ids.iter().map(String::as_str).collect();
        let summaries = cache.summaries.len();
        cache.summaries.retain(|id, _| listed.contains(id.as_str()));
        cache.regroup |= cache.summaries.len() != summaries;
        cache
            .identities
            .retain(|id, _| listed.contains(id.as_str()));
        cache.stored.retain(|id, _| listed.contains(id.as_str()));
        if cache.regroup {
            let places: Vec<shares::Place> = cache
                .ids
                .iter()
                .take(MAX_ROWS)
                .filter_map(|id| {
                    let summary = cache.summaries.get(id)?;
                    let inodes = cache.identities.get(id);
                    Some(shares::Place {
                        id,
                        folder: &summary.folder,
                        files: &summary.files,
                        source_id: summary.source_id.as_deref(),
                        own: summary.own,
                        inodes: inodes.map_or(&[][..], |known| known.inodes.as_slice()),
                        added_at: summary.added_at,
                        tracker: summary.tracker.as_deref(),
                    })
                })
                .collect();
            cache.groups = shares::Groups::build(&places);
            cache.regroup = false;
        }
        let loaded: BTreeSet<String> = raws
            .iter()
            .filter_map(|raw| match raw {
                Raw::Loaded(live) => Some(live.id.clone()),
                Raw::Stored(_) => None,
            })
            .collect();
        cache.meters.retain(|id, _| loaded.contains(id));
        let mut rows = Vec::with_capacity(raws.len());
        for raw in raws {
            rows.push(match raw {
                Raw::Loaded(live) => {
                    let Live {
                        id,
                        status,
                        paused,
                        running,
                        seed_only,
                        complete,
                        progress,
                        verified,
                        left,
                        downloaded,
                        uploaded,
                        seeds,
                        peers,
                        trackers,
                        message,
                        priority,
                        selection,
                        owes_seeding,
                    } = *live;
                    let summary = cache.summaries.get(&id).cloned().unwrap_or_default();
                    let size = selected(&summary, &selection);
                    let (down_bps, up_bps) = match cache.meters.get_mut(&id) {
                        Some(meter) => meter.read(now, downloaded, uploaded),
                        None => {
                            cache
                                .meters
                                .insert(id.clone(), Meter::new(now, downloaded, uploaded));
                            (0, 0)
                        }
                    };
                    let done = if complete { size } else { verified.min(size) };
                    Row {
                        name: summary.name,
                        status,
                        paused,
                        running,
                        seed_only: seed_only || summary.seed_only,
                        source_id: summary.source_id,
                        progress: if complete { 1.0 } else { progress },
                        size,
                        done,
                        left: if complete {
                            0
                        } else {
                            left.unwrap_or_else(|| size.saturating_sub(done))
                        },
                        down_bps,
                        up_bps,
                        downloaded,
                        uploaded,
                        seeds,
                        peers,
                        swarm_seeds: trackers.seeds,
                        swarm_peers: trackers.peers,
                        tracker: summary.tracker,
                        tracker_status: trackers.status,
                        tracker_message: trackers.message,
                        added_at: summary.added_at,
                        folder: summary.folder,
                        message,
                        priority,
                        owes_seeding,
                        id,
                        ..Row::default()
                    }
                }
                Raw::Stored(id) => {
                    let Some(stored) = cache.stored.get(&id) else {
                        continue;
                    };
                    let summary = cache.summaries.get(&id).cloned().unwrap_or_default();
                    let status = stored.status(self, &id);
                    let size = selected(&summary, &stored.selection);
                    let complete = stored.ready || stored.selected_ready;
                    let done = if complete {
                        size
                    } else {
                        ((size as f64) * stored.progress.clamp(0.0, 1.0)).round() as u64
                    };
                    Row {
                        name: summary.name,
                        status,
                        paused: stored.paused,
                        running: false,
                        seed_only: stored.cross_seed || summary.seed_only,
                        source_id: summary.source_id,
                        progress: if complete { 1.0 } else { stored.progress },
                        size,
                        done,
                        left: size.saturating_sub(done),
                        downloaded: stored.downloaded,
                        uploaded: stored.uploaded,
                        tracker: summary.tracker,
                        tracker_status: if summary.trackers == Some(0) {
                            "none"
                        } else {
                            "idle"
                        },
                        added_at: summary.added_at,
                        folder: summary.folder,
                        message: stored.message.clone(),
                        priority: stored.priority,
                        id,
                        ..Row::default()
                    }
                }
            });
        }
        for row in &mut rows {
            let group = cache.groups.of(&row.id);
            if let Some(group) = group {
                row.shared_group = Some(group.key.clone());
                row.shared_count = group.members.len() - 1;
            }
            row.only_tracker = row.tracker.is_some() && group.is_none_or(|group| group.hosts <= 1);
        }
        Ok(Table { rows, truncated })
    }

    /// What `GET /api/transfers/{id}` says of the transfers that seed the
    /// same data as `id`: its own role among them, and each of the others,
    /// the oldest first. The table is read again first when the catalog
    /// changed since it was last read. It gives up at `deadline` behind a
    /// lock another call holds.
    pub(crate) fn shares(&self, id: &str, deadline: Instant) -> Result<(Json, Json)> {
        use crate::storage::lock_until;
        const TABLE: &str = "Transfer table lock is poisoned";
        let current = {
            let cache = lock_until(&self.rows, deadline, TABLE)?;
            let poisoned = "Native transfer index lock is poisoned";
            let revision = lock_until(&self.index, deadline, poisoned)?.revision()?;
            cache.revision == Some(revision) && !cache.regroup
        };
        if !current {
            self.rows(deadline)?;
        }
        let cache = lock_until(&self.rows, deadline, TABLE)?;
        let Some(group) = cache.groups.of(id) else {
            return Ok((Json::Null, Json::Array(Vec::new())));
        };
        let role = |member: &shares::Member| member.role.map_or(Json::Null, Json::from);
        let text = |value: Option<&String>| value.cloned().map_or(Json::Null, Json::String);
        let mut own = Json::Null;
        let mut others = Vec::new();
        for member in &group.members {
            if member.id == id {
                own = role(member);
                continue;
            }
            let summary = cache.summaries.get(&member.id);
            let added = summary.and_then(|summary| summary.added_at);
            let mut value = Json::object();
            value.insert("id", member.id.as_str());
            // A host only: an announce URL may carry a private passkey.
            value.insert(
                "tracker_host",
                text(summary.and_then(|summary| summary.tracker.as_ref())),
            );
            value.insert(
                "name",
                text(summary.and_then(|summary| summary.name.as_ref())),
            );
            value.insert(
                "added_at",
                added.map_or(Json::Null, |at| Json::Number(at as f64)),
            );
            value.insert("role", role(member));
            others.push(value);
        }
        Ok((own, Json::Array(others)))
    }
}

/// How the table's rows are ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sort {
    Name,
    Size,
    Progress,
    Status,
    Down,
    Up,
    Eta,
    Ratio,
    Uploaded,
    Downloaded,
    Seeds,
    Peers,
    Tracker,
    TrackerStatus,
    Added,
    Category,
    Folder,
    Priority,
}

impl Sort {
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "name" => Self::Name,
            "size" => Self::Size,
            "progress" => Self::Progress,
            "status" => Self::Status,
            "down" => Self::Down,
            "up" => Self::Up,
            "eta" => Self::Eta,
            "ratio" => Self::Ratio,
            "uploaded" => Self::Uploaded,
            "downloaded" => Self::Downloaded,
            "seeds" => Self::Seeds,
            "peers" => Self::Peers,
            "tracker" => Self::Tracker,
            "tracker_status" => Self::TrackerStatus,
            "added" => Self::Added,
            "category" => Self::Category,
            "folder" => Self::Folder,
            "priority" => Self::Priority,
            _ => return None,
        })
    }
}

/// The filters, order and page of a `GET /api/transfers/rows`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RowQuery {
    /// A group of `STATES`, `seed_only`, or `cross_seeded` for the
    /// transfers whose data other transfers seed too.
    pub state: Option<String>,
    /// A tracker host, matched whole and in any case.
    pub tracker: Option<String>,
    /// Only the transfers whose tracker host is the only one their data is
    /// on: with `tracker`, what would be lost if that tracker closed.
    pub only: bool,
    pub tracker_status: Option<String>,
    /// `movie`, `series` or `other`.
    pub category: Option<String>,
    /// Words to find in the name, title, tracker or identity, in any case.
    pub text: Option<String>,
    pub sort: Option<Sort>,
    pub descending: bool,
    pub offset: usize,
    pub limit: Option<usize>,
}

impl RowQuery {
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 2048 {
            return Err("Transfer table query is too large".into());
        }
        let mut query = Self::default();
        let mut seen = BTreeSet::new();
        for pair in text.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').ok_or("Invalid transfer table query")?;
            if !seen.insert(name) {
                return Err("Duplicate transfer table query field".into());
            }
            let value = url_decode(value).map_err(|_| "Invalid transfer table query")?;
            let number = |limit: usize| {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= limit && (value == "0" || !value.starts_with('0')))
            };
            match name {
                "state"
                    if EXTRA_STATES.contains(&value.as_str())
                        || STATES.contains(&value.as_str()) =>
                {
                    query.state = Some(value);
                }
                "state" if value == "all" => {}
                "tracker" if !value.is_empty() && value.len() <= 255 => {
                    query.tracker = Some(value.to_ascii_lowercase());
                }
                "only" if matches!(value.as_str(), "0" | "1") => {
                    query.only = value == "1";
                }
                "tracker_status" if TRACKER_STATES.contains(&value.as_str()) => {
                    query.tracker_status = Some(value);
                }
                "category" if matches!(value.as_str(), "movie" | "series" | "other") => {
                    query.category = Some(value);
                }
                "q" if value.chars().count() <= MAX_SEARCH => {
                    let value = value.trim().to_lowercase();
                    query.text = (!value.is_empty()).then_some(value);
                }
                "sort" => {
                    query.sort = Some(Sort::parse(&value).ok_or("Unknown transfer table sort")?);
                }
                "order" if matches!(value.as_str(), "asc" | "desc") => {
                    query.descending = value == "desc";
                }
                "offset" => {
                    query.offset =
                        number(10_000_000).ok_or("Transfer table offset must be 0 to 10000000")?;
                }
                "limit" => {
                    query.limit = Some(
                        number(MAX_ROWS)
                            .filter(|limit| *limit > 0)
                            .ok_or("Transfer table limit must be 1 to 10000")?,
                    );
                }
                "state" | "tracker" | "only" | "tracker_status" | "category" | "q" | "order" => {
                    return Err(format!("Invalid transfer table {name}"));
                }
                _ => return Err("Unknown transfer table query field".into()),
            }
        }
        Ok(query)
    }

    fn keeps(&self, row: &Row) -> bool {
        if let Some(state) = &self.state {
            let kept = match state.as_str() {
                "seed_only" => row.seed_only,
                "cross_seeded" => row.shared_count > 0,
                state => row.state() == state,
            };
            if !kept {
                return false;
            }
        }
        if let Some(tracker) = &self.tracker
            && row.tracker.as_deref() != Some(tracker.as_str())
        {
            return false;
        }
        if self.only && !row.only_tracker {
            return false;
        }
        if let Some(status) = &self.tracker_status
            && row.tracker_status != status.as_str()
        {
            return false;
        }
        if let Some(category) = &self.category
            && row.category.unwrap_or("other") != category.as_str()
        {
            return false;
        }
        let Some(text) = &self.text else {
            return true;
        };
        let hit = |field: &String| field.to_lowercase().contains(text.as_str());
        let mut fields = [&row.name, &row.title, &row.tracker].into_iter().flatten();
        row.id.starts_with(text.as_str()) || fields.any(hit)
    }
}

/// Rank of a group in a sort by status: what moves first.
fn state_rank(row: &Row) -> usize {
    const RANKS: [&str; 7] = [
        "downloading",
        "checking",
        "queued",
        "seeding",
        "paused",
        "finished",
        "errored",
    ];
    let state = row.state();
    RANKS.iter().position(|rank| *rank == state).unwrap_or(7)
}

/// Rank of a tracker status in a sort by it: working first.
fn tracker_rank(status: &str) -> Option<usize> {
    TRACKER_STATES.iter().position(|state| *state == status)
}

/// Orders two values, a missing one last whichever the direction.
fn by<T: PartialOrd>(a: Option<T>, b: Option<T>, descending: bool) -> Cmp {
    match (a, b) {
        (Some(a), Some(b)) => {
            let order = a.partial_cmp(&b).unwrap_or(Cmp::Equal);
            if descending { order.reverse() } else { order }
        }
        (Some(_), None) => Cmp::Less,
        (None, Some(_)) => Cmp::Greater,
        (None, None) => Cmp::Equal,
    }
}

fn compare(a: &Row, b: &Row, sort: Sort, descending: bool) -> Cmp {
    let name = |row: &Row| row.label().to_lowercase();
    let order = match sort {
        Sort::Name => by(Some(name(a)), Some(name(b)), descending),
        Sort::Size => by(Some(a.size), Some(b.size), descending),
        Sort::Progress => by(Some(a.progress), Some(b.progress), descending),
        Sort::Status => by(
            Some((state_rank(a), a.status)),
            Some((state_rank(b), b.status)),
            descending,
        ),
        Sort::Down => by(Some(a.down_bps), Some(b.down_bps), descending),
        Sort::Up => by(Some(a.up_bps), Some(b.up_bps), descending),
        Sort::Eta => by(a.eta(), b.eta(), descending),
        Sort::Ratio => by(a.ratio(), b.ratio(), descending),
        Sort::Uploaded => by(Some(a.uploaded), Some(b.uploaded), descending),
        Sort::Downloaded => by(Some(a.downloaded), Some(b.downloaded), descending),
        Sort::Seeds => by(
            Some((a.seeds, a.swarm_seeds.unwrap_or(0))),
            Some((b.seeds, b.swarm_seeds.unwrap_or(0))),
            descending,
        ),
        Sort::Peers => by(
            Some((a.peers, a.swarm_peers.unwrap_or(0))),
            Some((b.peers, b.swarm_peers.unwrap_or(0))),
            descending,
        ),
        Sort::Tracker => by(a.tracker.as_deref(), b.tracker.as_deref(), descending),
        Sort::TrackerStatus => by(
            tracker_rank(a.tracker_status),
            tracker_rank(b.tracker_status),
            descending,
        ),
        Sort::Added => by(a.added_at, b.added_at, descending),
        Sort::Category => by(a.category, b.category, descending),
        Sort::Folder => by(Some(a.folder.as_str()), Some(b.folder.as_str()), descending),
        Sort::Priority => by(Some(a.priority), Some(b.priority), descending),
    };
    order
        .then_with(|| name(a).cmp(&name(b)))
        .then_with(|| a.id.cmp(&b.id))
}

/// The reply of `GET /api/transfers/rows`: the rows the query keeps, in its
/// order and page, with counts and speeds over every transfer, and how many
/// have a tracker error or wait for data that does not come.
pub(crate) fn respond(table: Table, query: &RowQuery, free_bytes: Option<u64>) -> Json {
    let mut counts = BTreeMap::new();
    for state in STATES.iter().chain(EXTRA_STATES.iter()) {
        counts.insert((*state).to_owned(), Json::Number(0.0));
    }
    let mut down = 0_u64;
    let mut up = 0_u64;
    // Each tracker host: its transfers, and those only on it.
    let mut trackers: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    let mut tracker_errors = 0_u64;
    let mut stalled = 0_u64;
    for row in &table.rows {
        down = down.saturating_add(row.down_bps);
        up = up.saturating_add(row.up_bps);
        tracker_errors += u64::from(row.tracker_status == "error");
        stalled += u64::from(row.stalled());
        if let Some(host) = &row.tracker {
            let (total, only) = trackers.entry(host.as_str()).or_default();
            *total += 1;
            *only += u64::from(row.only_tracker);
        }
        let extra = [
            row.seed_only.then_some("seed_only"),
            (row.shared_count > 0).then_some("cross_seeded"),
        ];
        for state in [Some(row.state())].into_iter().chain(extra).flatten() {
            if let Some(Json::Number(count)) = counts.get_mut(state) {
                *count += 1.0;
            }
        }
    }
    let mut hosts = BTreeMap::new();
    for (host, (total, only)) in trackers {
        let mut counted = Json::object();
        counted.insert("total", Json::Number(total as f64));
        counted.insert("only", Json::Number(only as f64));
        hosts.insert(host.to_owned(), counted);
    }
    let total = table.rows.len();
    let mut rows: Vec<Row> = table
        .rows
        .into_iter()
        .filter(|row| query.keeps(row))
        .collect();
    if let Some(sort) = query.sort {
        rows.sort_by(|a, b| compare(a, b, sort, query.descending));
    } else if query.descending {
        rows.reverse();
    }
    let matched = rows.len();
    let end = match query.limit {
        Some(limit) => query.offset.saturating_add(limit).min(matched),
        None => matched,
    };
    let page: Vec<Json> = rows
        .iter()
        .skip(query.offset)
        .take(end.saturating_sub(query.offset))
        .map(Row::to_json)
        .collect();
    let mut value = Json::object();
    value.insert("rows", Json::Array(page));
    value.insert("total", Json::Number(total as f64));
    value.insert("matched", Json::Number(matched as f64));
    value.insert("offset", Json::Number(query.offset as f64));
    value.insert(
        "next",
        if end < matched && query.offset < end {
            Json::Number(end as f64)
        } else {
            Json::Null
        },
    );
    value.insert("truncated", table.truncated);
    value.insert("counts", Json::Object(counts));
    value.insert("trackers", Json::Object(hosts));
    value.insert("down_bps", Json::Number(down as f64));
    value.insert("up_bps", Json::Number(up as f64));
    value.insert("tracker_errors", Json::Number(tracker_errors as f64));
    value.insert("stalled", Json::Number(stalled as f64));
    value.insert(
        "free_bytes",
        free_bytes.map_or(Json::Null, |bytes| Json::String(bytes.to_string())),
    );
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, name: &str, status: &'static str) -> Row {
        Row {
            id: id.repeat(40 / id.len()),
            name: Some(name.into()),
            status,
            tracker_status: "working",
            ..Row::default()
        }
    }

    fn ids(value: &Json) -> Vec<String> {
        value
            .get("rows")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row.get("name").unwrap().as_str().unwrap().to_owned())
            .collect()
    }

    fn table() -> Table {
        let mut a = row("a", "Synthetic Alpha", "ready");
        a.size = 300;
        a.done = 300;
        a.uploaded = 600;
        a.up_bps = 2_000;
        a.tracker = Some("tracker-one.example".into());
        a.category = Some("movie");
        a.added_at = Some(30);
        let mut b = row("b", "synthetic bravo", "downloading");
        b.size = 1_000;
        b.done = 250;
        b.left = 750;
        b.down_bps = 50;
        b.downloaded = 250;
        b.tracker = Some("tracker-two.example".into());
        b.tracker_status = "error";
        b.tracker_message = Some("Unregistered torrent".into());
        b.category = Some("series");
        b.title = Some("Synthetic Show S01".into());
        b.added_at = Some(10);
        let mut c = row("c", "Synthetic Charlie", "paused");
        c.size = 200;
        c.paused = true;
        c.seed_only = true;
        c.tracker = Some("tracker-one.example".into());
        c.added_at = None;
        let mut d = row("d", "Synthetic Delta", "seed_limited");
        d.size = 100;
        d.done = 100;
        d.tracker = None;
        d.tracker_status = "none";
        d.added_at = Some(20);
        Table {
            rows: vec![a, b, c, d],
            truncated: false,
        }
    }

    #[test]
    fn states_group_every_transfer_status() {
        for (status, state) in [
            ("downloading", "downloading"),
            ("ready", "seeding"),
            ("selected_ready", "seeding"),
            ("paused", "paused"),
            ("verifying", "checking"),
            ("queued", "queued"),
            ("queued_seed", "queued"),
            ("failed", "errored"),
            ("seed_limited", "finished"),
        ] {
            assert_eq!(state_of(status), state, "{status}");
        }
    }

    #[test]
    fn a_running_download_that_receives_nothing_is_stalled() {
        let mut waiting = row("e", "Synthetic Echo", "downloading");
        waiting.running = true;
        waiting.left = 500;
        let mut moving = waiting.clone();
        moving.id = "f".repeat(40);
        moving.down_bps = 10;
        let mut stopped = waiting.clone();
        stopped.id = "0".repeat(40);
        stopped.running = false;
        let mut done = waiting.clone();
        done.id = "1".repeat(40);
        done.left = 0;
        let mut seeding = waiting.clone();
        seeding.id = "2".repeat(40);
        seeding.status = "ready";
        let rows = vec![waiting, moving, stopped, done, seeding];
        let flags: Vec<bool> = rows.iter().map(Row::stalled).collect();
        assert_eq!(flags, [true, false, false, false, false]);
        let table = Table {
            rows,
            truncated: false,
        };
        let all = respond(table, &RowQuery::parse("limit=1").unwrap(), None);
        assert_eq!(all.get("stalled").and_then(Json::as_u64), Some(1));
        assert_eq!(all.get("tracker_errors").and_then(Json::as_u64), Some(0));
        // The counts hold over every transfer, whatever the page shows.
        assert_eq!(all.get("rows").unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn eta_and_ratio_follow_the_counters() {
        let rows = table().rows;
        assert_eq!(rows[1].eta(), Some(15));
        assert_eq!(rows[0].eta(), None);
        // Seeded from files already here: the ratio counts what it holds.
        assert_eq!(rows[0].ratio(), Some(2.0));
        assert_eq!(rows[1].ratio(), Some(0.0));
        assert_eq!(rows[2].ratio(), None);
    }

    #[test]
    fn every_transfer_counts_and_the_query_filters_sorts_and_pages() {
        let all = respond(table(), &RowQuery::default(), Some(5_000));
        assert_eq!(all.get("total").and_then(Json::as_u64), Some(4));
        assert_eq!(all.get("matched").and_then(Json::as_u64), Some(4));
        assert_eq!(all.get("next"), Some(&Json::Null));
        assert_eq!(all.get("free_bytes").and_then(Json::as_str), Some("5000"));
        assert_eq!(all.get("down_bps").and_then(Json::as_u64), Some(50));
        assert_eq!(all.get("up_bps").and_then(Json::as_u64), Some(2_000));
        assert_eq!(all.get("tracker_errors").and_then(Json::as_u64), Some(1));
        assert_eq!(all.get("stalled").and_then(Json::as_u64), Some(0));
        let counts = all.get("counts").unwrap();
        // Its tracker's error makes the transfer that downloads errored.
        for (state, count) in [
            ("seeding", 1),
            ("downloading", 0),
            ("paused", 1),
            ("finished", 1),
            ("errored", 1),
            ("seed_only", 1),
            ("cross_seeded", 0),
        ] {
            let found = counts.get(state).and_then(Json::as_u64);
            assert_eq!(found, Some(count), "{state}");
        }
        // Catalog order without a sort.
        assert_eq!(
            ids(&all),
            [
                "Synthetic Alpha",
                "synthetic bravo",
                "Synthetic Charlie",
                "Synthetic Delta"
            ]
        );
        let second = &all.get("rows").unwrap().as_array().unwrap()[1];
        let text = |key: &str| second.get(key).and_then(Json::as_str);
        assert_eq!(text("state"), Some("errored"));
        assert_eq!(text("status"), Some("downloading"));
        assert_eq!(text("size_bytes"), Some("1000"));
        assert_eq!(text("tracker_message"), Some("Unregistered torrent"));
        assert_eq!(text("category"), Some("series"));
        assert_eq!(second.get("eta_secs").and_then(Json::as_u64), Some(15));

        let query = |text: &str| respond(table(), &RowQuery::parse(text).unwrap(), None);
        // Names sort in any case.
        assert_eq!(
            ids(&query("sort=name&order=desc")),
            [
                "Synthetic Delta",
                "Synthetic Charlie",
                "synthetic bravo",
                "Synthetic Alpha"
            ]
        );
        assert_eq!(
            ids(&query("sort=size")),
            [
                "Synthetic Delta",
                "Synthetic Charlie",
                "Synthetic Alpha",
                "synthetic bravo"
            ]
        );
        // A missing value goes last in both directions.
        for order in ["asc", "desc"] {
            assert_eq!(
                ids(&query(&format!("sort=added&order={order}")))
                    .last()
                    .unwrap(),
                "Synthetic Charlie"
            );
            assert_eq!(
                ids(&query(&format!("sort=eta&order={order}")))[0],
                "synthetic bravo"
            );
        }
        assert_eq!(
            ids(&query("sort=added&order=desc"))[..3],
            ["Synthetic Alpha", "Synthetic Delta", "synthetic bravo"]
        );
        assert_eq!(
            ids(&query("tracker=Tracker-One.example&sort=name")),
            ["Synthetic Alpha", "Synthetic Charlie"]
        );
        assert_eq!(ids(&query("tracker_status=error")), ["synthetic bravo"]);
        assert_eq!(ids(&query("tracker_status=none")), ["Synthetic Delta"]);
        assert_eq!(ids(&query("state=seed_only")), ["Synthetic Charlie"]);
        assert_eq!(ids(&query("state=finished")), ["Synthetic Delta"]);
        assert_eq!(ids(&query("state=all")).len(), 4);
        assert_eq!(ids(&query("category=movie")), ["Synthetic Alpha"]);
        assert_eq!(
            ids(&query("category=other&sort=name")),
            ["Synthetic Charlie", "Synthetic Delta"]
        );
        // Search: name, title or tracker, in any case, and an identity's start.
        assert_eq!(ids(&query("q=CHAR")), ["Synthetic Charlie"]);
        assert_eq!(ids(&query("q=show%20s01")), ["synthetic bravo"]);
        assert_eq!(ids(&query("q=tracker-two")), ["synthetic bravo"]);
        assert_eq!(ids(&query("q=dddd")), ["Synthetic Delta"]);
        assert!(ids(&query("q=nothing")).is_empty());
        // Pages.
        let page = query("sort=name&offset=1&limit=2");
        assert_eq!(ids(&page), ["synthetic bravo", "Synthetic Charlie"]);
        assert_eq!(page.get("matched").and_then(Json::as_u64), Some(4));
        assert_eq!(page.get("next").and_then(Json::as_u64), Some(3));
        let last = query("sort=name&offset=3&limit=2");
        assert_eq!(ids(&last), ["Synthetic Delta"]);
        assert_eq!(last.get("next"), Some(&Json::Null));
        assert!(ids(&query("offset=9")).is_empty());
        // Counts stay over every transfer whatever the filter.
        assert_eq!(
            query("state=paused")
                .get("counts")
                .unwrap()
                .get("seeding")
                .and_then(Json::as_u64),
            Some(1)
        );
    }

    #[test]
    fn a_tracker_error_makes_a_transfer_errored_while_it_keeps_its_status() {
        let mut refused = row("e", "Synthetic Echo", "ready");
        refused.tracker_status = "error";
        refused.tracker_message = Some("Synthetic refusal".into());
        let mut warned = row("f", "Synthetic Foxtrot", "ready");
        warned.tracker_status = "warning";
        // Paused: no tracker is contacted, so only an error it last had counts.
        let mut quiet = row("g", "Synthetic Golf", "paused");
        quiet.tracker_status = "idle";
        let mut refused_before = row("h", "Synthetic Hotel", "paused");
        refused_before.tracker_status = "error";
        let table = || Table {
            rows: vec![
                refused.clone(),
                warned.clone(),
                quiet.clone(),
                refused_before.clone(),
            ],
            truncated: false,
        };
        let all = respond(table(), &RowQuery::default(), None);
        let counts = all.get("counts").unwrap();
        for (state, count) in [("errored", 2), ("seeding", 1), ("paused", 1)] {
            let found = counts.get(state).and_then(Json::as_u64);
            assert_eq!(found, Some(count), "{state}");
        }
        let rows = all.get("rows").and_then(Json::as_array).unwrap();
        let field = |at: usize, key: &str| rows[at].get(key).and_then(Json::as_str).unwrap();
        assert_eq!(
            (field(0, "state"), field(0, "status")),
            ("errored", "ready")
        );
        assert_eq!(field(0, "tracker_message"), "Synthetic refusal");
        assert_eq!(
            (field(1, "state"), field(1, "status")),
            ("seeding", "ready")
        );
        assert_eq!(
            (field(2, "state"), field(2, "status")),
            ("paused", "paused")
        );
        assert_eq!(
            (field(3, "state"), field(3, "status")),
            ("errored", "paused")
        );
        // The filter the pages use agrees with the counts.
        let query = |text: &str| respond(table(), &RowQuery::parse(text).unwrap(), None);
        let errored = query("state=errored&sort=name");
        assert_eq!(ids(&errored), ["Synthetic Echo", "Synthetic Hotel"]);
        assert_eq!(errored.get("matched").and_then(Json::as_u64), Some(2));
        assert_eq!(ids(&query("state=seeding")), ["Synthetic Foxtrot"]);
        assert_eq!(ids(&query("state=paused")), ["Synthetic Golf"]);
        // A sort by status puts them with the other errors, last.
        assert_eq!(
            ids(&query("sort=status")),
            [
                "Synthetic Foxtrot",
                "Synthetic Golf",
                "Synthetic Hotel",
                "Synthetic Echo"
            ]
        );
    }

    #[test]
    fn rows_name_the_group_of_the_transfers_that_seed_their_data() {
        let shared = || {
            let mut table = table();
            let key = table.rows[0].id.clone();
            for at in [0, 2] {
                table.rows[at].shared_group = Some(key.clone());
                table.rows[at].shared_count = 1;
            }
            table
        };
        let key = "a".repeat(40);
        let all = respond(shared(), &RowQuery::default(), None);
        let counts = all.get("counts").unwrap();
        assert_eq!(counts.get("cross_seeded").and_then(Json::as_u64), Some(2));
        let rows = all.get("rows").and_then(Json::as_array).unwrap();
        for (at, group, count) in [(0, Some(key.as_str()), 1), (1, None, 0), (2, Some(&key), 1)] {
            assert_eq!(rows[at].get("shared_group").and_then(Json::as_str), group);
            assert_eq!(
                rows[at].get("shared_count").and_then(Json::as_u64),
                Some(count)
            );
        }
        assert_eq!(rows[1].get("shared_group"), Some(&Json::Null));
        let query = RowQuery::parse("state=cross_seeded").unwrap();
        let kept = respond(shared(), &query, None);
        assert_eq!(ids(&kept), ["Synthetic Alpha", "Synthetic Charlie"]);
    }

    #[test]
    fn each_tracker_counts_the_transfers_whose_data_is_only_on_it() {
        // Alpha and Charlie are on tracker one only; Bravo's data is also
        // on another tracker; Delta has none.
        let table = || {
            let mut table = table();
            table.rows[0].only_tracker = true;
            table.rows[2].only_tracker = true;
            table
        };
        let all = respond(table(), &RowQuery::default(), None);
        let trackers = all.get("trackers").unwrap();
        let count = |host: &str, key: &str| {
            trackers
                .get(host)
                .and_then(|counted| counted.get(key))
                .and_then(Json::as_u64)
        };
        assert_eq!(count("tracker-one.example", "total"), Some(2));
        assert_eq!(count("tracker-one.example", "only"), Some(2));
        assert_eq!(count("tracker-two.example", "total"), Some(1));
        assert_eq!(count("tracker-two.example", "only"), Some(0));
        assert_eq!(trackers.as_object().map(BTreeMap::len), Some(2));
        let rows = all.get("rows").and_then(Json::as_array).unwrap();
        assert_eq!(rows[0].get("only_tracker"), Some(&Json::Bool(true)));
        assert_eq!(rows[1].get("only_tracker"), Some(&Json::Bool(false)));
        let query = |text: &str| respond(table(), &RowQuery::parse(text).unwrap(), None);
        let lost = query("tracker=tracker-one.example&only=1&sort=name");
        assert_eq!(ids(&lost), ["Synthetic Alpha", "Synthetic Charlie"]);
        assert_eq!(lost.get("matched").and_then(Json::as_u64), Some(2));
        // The counts stay over every transfer.
        let kept = lost.get("trackers").unwrap().get("tracker-two.example");
        assert_eq!(
            kept.and_then(|counted| counted.get("total"))
                .and_then(Json::as_u64),
            Some(1)
        );
        assert!(ids(&query("tracker=tracker-two.example&only=1")).is_empty());
        assert_eq!(
            ids(&query("only=1&sort=name")),
            ["Synthetic Alpha", "Synthetic Charlie"]
        );
        assert_eq!(ids(&query("only=0")).len(), 4);
    }

    #[test]
    fn invalid_queries_are_refused() {
        for text in [
            "state=unknown",
            "sort=unknown",
            "order=up",
            "limit=0",
            "limit=10001",
            "limit=01",
            "offset=-1",
            "offset=x",
            "category=film",
            "tracker_status=broken",
            "tracker=",
            "only=",
            "only=2",
            "only=true",
            "only=1&only=0",
            "unknown=1",
            "sort=name&sort=size",
            "q",
            "q=%zz",
        ] {
            assert!(RowQuery::parse(text).is_err(), "{text}");
        }
        assert!(RowQuery::parse(&format!("q={}", "x".repeat(201))).is_err());
        let query = RowQuery::parse("q=%20Two%20&tracker=A.Example&limit=5&offset=0").unwrap();
        assert_eq!(query.text.as_deref(), Some("two"));
        assert_eq!(query.tracker.as_deref(), Some("a.example"));
        assert_eq!(query.limit, Some(5));
        assert_eq!(RowQuery::parse("").unwrap(), RowQuery::default());
    }

    #[test]
    fn tracker_hosts_never_carry_a_path_query_or_port() {
        for (url, host) in [
            (
                "udp://Tracker.Example:6969/announce",
                Some("tracker.example"),
            ),
            (
                "https://user:secret@tracker.example/0123456789abcdef/announce?passkey=x",
                Some("tracker.example"),
            ),
            ("http://tracker.example.:80", Some("tracker.example")),
            ("http://[2001:db8::1]:8080/announce", Some("2001:db8::1")),
            ("http:///announce", None),
        ] {
            assert_eq!(tracker_name(url).as_deref(), host, "{url}");
        }
    }

    #[test]
    fn a_magnet_names_its_torrent_until_the_metadata_does() {
        let hash = "0".repeat(40);
        assert_eq!(
            magnet_name(&format!(
                "magnet:?xt=urn:btih:{hash}&dn=Synthetic+Name%20One&tr=udp%3A%2F%2Fa.example"
            ))
            .as_deref(),
            Some("Synthetic Name One")
        );
        assert_eq!(magnet_name(&format!("magnet:?xt=urn:btih:{hash}")), None);
        let blank = format!("magnet:?xt=urn:btih:{hash}&dn=%20");
        assert_eq!(magnet_name(&blank), None);
        assert_eq!(magnet_name("/state/one.torrent"), None);
    }

    #[test]
    fn speeds_come_from_readings_far_enough_apart() {
        let start = Instant::now();
        let mut meter = Meter::new(start, 0, 0);
        // Too soon: the speeds wait for the next reading.
        let at = |millis: u64| start + Duration::from_millis(millis);
        assert_eq!(meter.read(at(100), 500, 0), (0, 0));
        assert_eq!(meter.read(at(1_000), 1_000, 4_000), (1_000, 4_000));
        assert_eq!(meter.read(at(2_000), 3_000, 4_000), (1_500, 2_000));
        assert_eq!(meter.read(at(2_100), 9_000, 9_000), (1_500, 2_000));
        // After a long silence, the average over it.
        assert_eq!(meter.read(at(32_000), 9_000, 9_000), (200, 167));
        // A counter that went back never gives a negative speed.
        assert_eq!(meter.read(at(33_000), 0, 0), (100, 83));
    }

    #[test]
    fn a_selection_counts_only_its_files() {
        let summary = Summary {
            total: 30,
            files: vec![("a".into(), 10), ("b".into(), 20)],
            ..Summary::default()
        };
        assert_eq!(selected(&summary, &FileSelection::All), 30);
        let paths = FileSelection::Paths(["b".to_owned()].into_iter().collect());
        assert_eq!(selected(&summary, &paths), 20);
    }
}
