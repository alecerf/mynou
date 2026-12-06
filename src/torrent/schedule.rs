//! When a restored transfer announces again. What each tracker last said
//! about it is kept beside it in the state directory, so that a restart
//! neither asks a tracker sooner than it allows nor asks every tracker at
//! once.
use super::{AnnounceState, DownloadConfig, Job, atomic_write, hex, private_state_file};
use crate::bencode::{self, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

/// The first announces of restored transfers are spread out, about four a
/// second, over at most [`STARTUP_SPREAD`].
const STARTUP_PACE: Duration = Duration::from_millis(250);
const STARTUP_SPREAD: Duration = Duration::from_secs(120);
/// The longest a kept record makes an announce wait, in seconds.
const LONGEST_WAIT: u64 = 86_400;
/// A transfer has at most 256 trackers, of a few dozen bytes each here.
const MAX_FILE: u64 = 64 * 1024;

/// What a tracker last said about a transfer. Times are unix seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Record {
    /// When it last took an announce, 0 for never.
    pub answered: u64,
    /// The interval it asked for, and the shortest it allows, 0 if unsaid.
    pub interval: u64,
    pub min_interval: u64,
    /// Refusals in a row, and when it may be asked again.
    pub refusals: u32,
    pub retry_at: u64,
    /// Whether it took the transfer's `completed`, and `stopped` last.
    pub completed: bool,
    pub stopped: bool,
}

/// The records kept for a transfer's trackers.
#[derive(Default)]
pub(super) struct Kept {
    /// As read when the transfer was loaded, by [`key`].
    pub records: BTreeMap<String, Record>,
    /// Whether a tracker's record changed since the last save.
    pub changed: bool,
}

/// The name a tracker's record is kept under: its URL may hold a passkey,
/// which this file need not repeat.
pub(super) fn key(url: &str) -> String {
    hex(&crate::crypto::sha256(url.as_bytes())[..8])
}

/// A tracker's state when a restored transfer is first asked about, from its
/// kept record, at `now`. The next announce waits for what the tracker
/// allows, then for `jitter`. While the tracker still lists this peer, it is
/// a regular announce rather than `started`. Nothing counts as started in
/// this run until then, so pausing or removing the transfer never waits for
/// a `stopped` held back by that schedule.
pub(super) fn restore(record: Option<&Record>, now: u64, jitter: Duration) -> AnnounceState {
    let mut state = AnnounceState::default();
    let mut due = now;
    if let Some(record) = record {
        state.record = *record;
        state.refusals = record.refusals;
        // A tracker that took `completed` is not told again.
        state.completed = record.completed;
        due = due.max(record.retry_at);
        if record.answered != 0 {
            // An answer dated later, by a clock set back since, counts as now.
            let answered = record.answered.min(now);
            let interval = record.interval.min(LONGEST_WAIT);
            // Without a `min interval`, the tracker expects its interval. A
            // stopped peer is no longer listed: it may start again at once.
            let allowed = match record.min_interval.min(LONGEST_WAIT) {
                0 if record.stopped => 0,
                0 => interval,
                min_interval => min_interval,
            };
            due = due.max(answered + allowed);
            // A tracker forgets a peer some time after its interval.
            state.listed = !record.stopped && due <= answered + interval;
        }
    }
    let wait = Duration::from_secs(due.saturating_sub(now).min(LONGEST_WAIT));
    state.next = Instant::now() + wait + jitter;
    state.retry_after = state.next;
    state
}

/// A random delay before a restored transfer's first announces, so that
/// those of the `loaded` transfers are spread out: below a quarter of a
/// second for each other one, and below two minutes.
pub(super) fn jitter(loaded: usize) -> Duration {
    let others = u32::try_from(loaded.saturating_sub(1)).unwrap_or(u32::MAX);
    let window = STARTUP_PACE.saturating_mul(others).min(STARTUP_SPREAD);
    let window = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    if window == 0 {
        return Duration::ZERO;
    }
    let random = crate::crypto::random_bytes::<8>().map_or(0, u64::from_le_bytes);
    Duration::from_millis(random % window)
}

/// The records kept for transfer `id`. None when there are none or they
/// cannot be read: they only spare trackers early announces.
pub(super) fn load(config: &DownloadConfig, id: &str) -> BTreeMap<String, Record> {
    read(&config.state_dir.join(format!("{id}.announce"))).unwrap_or_default()
}

/// Saves a transfer's records when one changed. Best effort: without them,
/// the next start announces at once, as it did before they were kept.
pub(super) fn save(config: &DownloadConfig, job: &mut Job) {
    if !job.kept_announces.changed || job.removing.is_some() {
        return;
    }
    let records: BTreeMap<_, _> = job
        .announcements
        .iter()
        .filter(|(_, state)| state.record != Record::default())
        .map(|(url, state)| (key(url), state.record))
        .collect();
    let path = config.state_dir.join(format!("{}.announce", job.status.id));
    match atomic_write(&path, &encode(&records)) {
        Ok(()) => job.kept_announces.changed = false,
        Err(error) => crate::debug!("Could not keep the tracker schedule: {error}"),
    }
}

fn read(path: &Path) -> Option<BTreeMap<String, Record>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    private_state_file(&metadata).ok()?;
    let mut data = Vec::new();
    crate::store::open_inspected(path, &metadata)
        .ok()?
        .take(MAX_FILE + 1)
        .read_to_end(&mut data)
        .ok()?;
    decode(&data)
}

/// Format 1: each tracker's record by key, with one-letter field names.
fn encode(records: &BTreeMap<String, Record>) -> Vec<u8> {
    let number = |n: u64| Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
    let trackers: BTreeMap<_, _> = records
        .iter()
        .map(|(key, record)| {
            let fields = [
                (b"a", number(record.answered)),
                (b"c", number(u64::from(record.completed))),
                (b"i", number(record.interval)),
                (b"m", number(record.min_interval)),
                (b"r", number(u64::from(record.refusals))),
                (b"s", number(u64::from(record.stopped))),
                (b"w", number(record.retry_at)),
            ];
            let fields = fields.map(|(name, value)| (name.to_vec(), value));
            (key.as_bytes().to_vec(), Value::Dict(fields.into()))
        })
        .collect();
    bencode::encode(&Value::Dict(BTreeMap::from([
        (b"t".to_vec(), Value::Dict(trackers)),
        (b"v".to_vec(), Value::Int(1)),
    ])))
}

fn decode(data: &[u8]) -> Option<BTreeMap<String, Record>> {
    let Value::Dict(file) = bencode::parse(data).ok()? else {
        return None;
    };
    if file.get(b"v".as_slice()) != Some(&Value::Int(1)) {
        return None;
    }
    let Some(Value::Dict(trackers)) = file.get(b"t".as_slice()) else {
        return None;
    };
    let mut records = BTreeMap::new();
    for (key, fields) in trackers.iter().take(256) {
        let (Ok(key), Value::Dict(fields)) = (String::from_utf8(key.clone()), fields) else {
            continue;
        };
        let number = |name: &[u8]| match fields.get(name) {
            Some(Value::Int(n)) => u64::try_from(*n).unwrap_or(0),
            _ => 0,
        };
        let record = Record {
            answered: number(b"a"),
            interval: number(b"i"),
            min_interval: number(b"m"),
            refusals: u32::try_from(number(b"r")).unwrap_or(u32::MAX),
            retry_at: number(b"w"),
            completed: number(b"c") != 0,
            stopped: number(b"s") != 0,
        };
        records.insert(key, record);
    }
    Some(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const NOW: u64 = 1_800_000_000;

    /// A tracker's answer `ago` seconds before `NOW`.
    fn answer(ago: u64, interval: u64, min_interval: u64) -> Record {
        Record {
            answered: NOW - ago,
            interval,
            min_interval,
            ..Record::default()
        }
    }
    fn wait(state: &AnnounceState) -> Duration {
        state.next.saturating_duration_since(Instant::now())
    }
    /// Whether `wait` is `seconds`, give or take the time the test takes.
    fn about(wait: Duration, seconds: u64) -> bool {
        wait <= Duration::from_secs(seconds) && wait > Duration::from_secs(seconds - 5)
    }

    #[test]
    fn a_restart_within_the_min_interval_waits_and_stays_the_same_peer() {
        // Restarted 1167 seconds after an answer asking for 1800.
        let state = restore(Some(&answer(1167, 1800, 0)), NOW, Duration::ZERO);
        assert!(about(wait(&state), 633), "{:?}", wait(&state));
        assert_eq!(state.retry_after, state.next);
        // The tracker still lists this peer: a regular announce, not `started`.
        assert!(state.listed && !state.started && !state.stopped);
        // A shorter `min interval` is all it waits for.
        let state = restore(Some(&answer(100, 1800, 900)), NOW, Duration::ZERO);
        assert!(about(wait(&state), 800), "{:?}", wait(&state));
        assert!(state.listed);
        // A clock set back since does not make it wait longer than that.
        let later = Record {
            answered: NOW + 3600,
            ..answer(0, 1800, 900)
        };
        let state = restore(Some(&later), NOW, Duration::ZERO);
        assert!(about(wait(&state), 900), "{:?}", wait(&state));
        // Nor does a damaged record make it wait more than a day.
        let state = restore(Some(&answer(1, u64::MAX, u64::MAX)), NOW, Duration::ZERO);
        assert!(about(wait(&state), LONGEST_WAIT), "{:?}", wait(&state));
    }

    #[test]
    fn a_restart_after_a_long_gap_announces_started_at_once() {
        let stopped = Record {
            stopped: true,
            ..answer(60, 1800, 0)
        };
        for kept in [Some(answer(7200, 1800, 900)), Some(stopped), None] {
            let state = restore(kept.as_ref(), NOW, Duration::ZERO);
            assert!(wait(&state).is_zero(), "{kept:?}");
            assert!(!state.listed && !state.started, "{kept:?}");
        }
        // A stopped peer still waits for the tracker's `min interval`.
        let stopped = Record {
            stopped: true,
            ..answer(60, 1800, 900)
        };
        let state = restore(Some(&stopped), NOW, Duration::ZERO);
        assert!(about(wait(&state), 840), "{:?}", wait(&state));
        assert!(!state.listed);
    }

    #[test]
    fn a_restart_keeps_the_backoff_and_the_completed_event() {
        let refused = Record {
            refusals: 3,
            retry_at: NOW + 600,
            ..Record::default()
        };
        let state = restore(Some(&refused), NOW, Duration::ZERO);
        assert!(about(wait(&state), 600), "{:?}", wait(&state));
        assert_eq!(state.refusals, 3);
        assert!(!state.listed);
        // Either way, a tracker that took `completed` is not told again.
        for ago in [100, 7200] {
            let done = Record {
                completed: true,
                ..answer(ago, 1800, 900)
            };
            assert!(restore(Some(&done), NOW, Duration::ZERO).completed);
        }
    }

    #[test]
    fn the_first_announces_are_spread_over_a_bounded_window() {
        assert_eq!(jitter(0), Duration::ZERO);
        assert_eq!(jitter(1), Duration::ZERO);
        for (loaded, window) in [(2, 250), (5, 1000), (900, 120_000)] {
            let delays: BTreeSet<_> = (0..200).map(|_| jitter(loaded)).collect();
            let longest = *delays.last().unwrap();
            assert!(longest < Duration::from_millis(window), "{longest:?}");
            // Spread out, not all at the same time.
            assert!(delays.len() > 1, "{loaded}");
        }
        assert!(jitter(usize::MAX) < STARTUP_SPREAD);
        let state = restore(None, NOW, Duration::from_secs(90));
        assert!(about(wait(&state), 90), "{:?}", wait(&state));
    }

    #[test]
    fn kept_records_read_back_and_damaged_ones_are_ignored() {
        let records = BTreeMap::from([
            (key("https://a.example/announce"), answer(5, 1800, 900)),
            (
                key("udp://b.example:6969/announce"),
                Record {
                    refusals: u32::MAX,
                    retry_at: NOW + 30,
                    completed: true,
                    stopped: true,
                    ..Record::default()
                },
            ),
        ]);
        let encoded = encode(&records);
        assert_eq!(decode(&encoded), Some(records));
        assert!(!encoded.windows(7).any(|part| part == b"example"));
        for damaged in [&b""[..], b"le", b"d1:tde1:vi2ee", b"d1:tdee", &encoded[1..]] {
            assert_eq!(decode(damaged), None, "{damaged:?}");
        }
    }
}
