//! File system calls on the folders Mynou keeps media and transfer state in,
//! watched for ones that do not return.
//!
//! A volume can stop answering: a disk or a network share that hangs, or the
//! system holding every call on it until someone answers a privacy prompt for
//! this program. Each call then blocks its thread, and any lock that thread
//! holds, for as long as that lasts. The few helpers that open, create or
//! change files and folders for transfers, imports and the transfer state note
//! each call here while it runs, in a fixed table of start times: no
//! allocation and no thread per call. Status names a root whose calls have not
//! returned for `BLOCKED_AFTER`, a watchdog logs it once and again when it
//! answers, and an API answer that gave up waiting for a lock says why.
use crate::{Result, json::Value};
use std::{
    sync::{
        Mutex, MutexGuard, Once, OnceLock, TryLockError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// A folder Mynou's files live in, as status and the log name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Root {
    /// The download folder: the transfers' files.
    Downloads,
    /// The movies and series folders.
    Library,
    /// The transfers' state folder.
    State,
}

impl Root {
    const ALL: [Self; 3] = [Self::Downloads, Self::Library, Self::State];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Downloads => "download folder",
            Self::Library => "library",
            Self::State => "transfer state folder",
        }
    }
}

/// How long calls on a root go unanswered before Mynou says so.
pub(crate) const BLOCKED_AFTER: Duration = Duration::from_secs(30);
/// How long an API answer waits for a lock before it gives up with 503.
pub(crate) const API_WAIT: Duration = Duration::from_secs(5);
/// How often the watchdog looks.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// Calls noted at once. Beyond, a call is not noted: the ones noted tell.
const SLOTS: usize = 64;
/// The bits of a slot that hold when its call started.
const MILLIS: u64 = (1 << 56) - 1;
/// What a blocked root may be waiting for, as the owner reads it.
const CAUSE: &str = "the volume may be unresponsive or the OS may be waiting for a privacy permission for this program";

/// What a failed API answer starts with when it gave up waiting for a lock.
const BUSY: &str = "Busy: ";
/// The same, when a root does not answer.
const BLOCKED: &str = "Storage is not answering: ";
/// What a transfer call answers while the native client is not open yet.
pub(crate) const STARTING: &str = "Native transfers are starting";
/// The same, once opening it failed.
pub(crate) const NOT_STARTED: &str = "Native transfers did not start: ";

/// The file system calls in flight.
pub(crate) struct Calls {
    /// Each call in flight: its root's number plus one in the top byte, the
    /// millisecond it started at, counted from `epoch`, below. Zero is free.
    slots: [AtomicU64; SLOTS],
    next: AtomicUsize,
    epoch: OnceLock<Instant>,
}

static CALLS: Calls = Calls::new();

/// A root whose calls have not returned for a while.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Blocked {
    pub(crate) root: Root,
    /// How long its oldest call has waited.
    pub(crate) waited: Duration,
    /// Its calls that have waited that long or more.
    pub(crate) calls: u32,
}

impl Blocked {
    /// What to tell the owner, without a file name: lowercase, to follow a
    /// colon.
    pub(crate) fn hint(&self) -> String {
        format!(
            "file system calls on the {} have not returned for {} s; {CAUSE}",
            self.root.name(),
            self.waited.as_secs()
        )
    }
}

/// A call in flight: dropping it frees its slot.
#[must_use]
pub(crate) struct Call<'a>(Option<&'a AtomicU64>);

impl Drop for Call<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            slot.store(0, Ordering::Release);
        }
    }
}

impl Calls {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [const { AtomicU64::new(0) }; SLOTS],
            next: AtomicUsize::new(0),
            epoch: OnceLock::new(),
        }
    }

    fn now(&self) -> u64 {
        let elapsed = self.epoch.get_or_init(Instant::now).elapsed();
        u64::try_from(elapsed.as_millis()).unwrap_or(MILLIS) & MILLIS
    }

    /// Notes a call on `root` until the returned guard drops.
    pub(crate) fn enter(&self, root: Root) -> Call<'_> {
        let value = ((root as u64 + 1) << 56) | self.now();
        let first = self.next.fetch_add(1, Ordering::Relaxed);
        for offset in 0..SLOTS {
            let slot = &self.slots[first.wrapping_add(offset) % SLOTS];
            if slot
                .compare_exchange(0, value, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Call(Some(slot));
            }
        }
        Call(None)
    }

    /// Every root with a call in flight for `after` or longer, the longest
    /// waiting first.
    pub(crate) fn blocked(&self, after: Duration) -> Vec<Blocked> {
        let now = self.now();
        let mut found: [Option<Blocked>; Root::ALL.len()] = [None; Root::ALL.len()];
        for slot in &self.slots {
            let value = slot.load(Ordering::Acquire);
            let Some(root) = (value >> 56)
                .checked_sub(1)
                .and_then(|number| Root::ALL.get(number as usize).copied())
            else {
                continue;
            };
            let waited = Duration::from_millis(now.saturating_sub(value & MILLIS));
            if waited < after {
                continue;
            }
            let entry = found[root as usize].get_or_insert(Blocked {
                root,
                waited,
                calls: 0,
            });
            entry.waited = entry.waited.max(waited);
            entry.calls += 1;
        }
        let mut blocked: Vec<Blocked> = found.into_iter().flatten().collect();
        blocked.sort_by_key(|root| std::cmp::Reverse(root.waited));
        blocked
    }

    /// Fine while no call has waited `after`. Else the error of what must
    /// not start before every root answers, such as a stop that would wait
    /// on those calls: `then` says what becomes of it.
    pub(crate) fn answering(&self, after: Duration, then: &str) -> Result<()> {
        match self.blocked(after).first() {
            Some(blocked) => Err(format!("{BLOCKED}{}; {then}", blocked.hint())),
            None => Ok(()),
        }
    }
}

/// Notes a call on `root` until the returned guard drops.
pub(crate) fn enter(root: Root) -> Call<'static> {
    CALLS.enter(root)
}

/// Runs `call`, noted as a call on `root`.
pub(crate) fn during<T>(root: Root, call: impl FnOnce() -> T) -> T {
    let _call = enter(root);
    call()
}

/// Every root whose calls have not returned for `BLOCKED_AFTER`, the longest
/// waiting first.
pub(crate) fn blocked() -> Vec<Blocked> {
    blocked_after(BLOCKED_AFTER)
}

/// Every root with a call in flight for `after` or longer.
pub(crate) fn blocked_after(after: Duration) -> Vec<Blocked> {
    CALLS.blocked(after)
}

/// Fine while every root answers; else an error that answers 503 with the
/// code `storage_blocked`, ending with `then`.
pub(crate) fn answering(then: &str) -> Result<()> {
    CALLS.answering(BLOCKED_AFTER, then)
}

/// What status says of storage: null while every root answers, else the
/// root waiting longest, with every blocked root listed. `now` is in seconds
/// since the epoch.
pub(crate) fn report(now: u64) -> Value {
    let blocked = blocked();
    let Some(first) = blocked.first() else {
        return Value::Null;
    };
    let waited = first.waited.as_secs();
    let mut value = Value::object();
    value.insert("root", first.root.name());
    value.insert("since", Value::Number(now.saturating_sub(waited) as f64));
    value.insert("waited_secs", Value::Number(waited as f64));
    value.insert("operations", first.calls);
    value.insert(
        "roots",
        Value::Array(blocked.iter().map(|b| b.root.name().into()).collect()),
    );
    value.insert("hint", sentence(&first.hint()));
    value
}

/// `text` with a capital first letter.
fn sentence(text: &str) -> String {
    let mut text = text.to_owned();
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text
}

/// The roots the log reported blocked: each episode is logged once, then
/// again when it ends.
#[derive(Default)]
struct Episodes {
    /// The longest wait seen of each root reported blocked.
    reported: [Option<Duration>; Root::ALL.len()],
}

impl Episodes {
    /// Logs each root that stopped or started answering since the last look,
    /// and returns them.
    fn look(&mut self, calls: &Calls, after: Duration) -> Vec<Root> {
        let blocked = calls.blocked(after);
        let mut changes = Vec::new();
        for root in Root::ALL {
            let reported = &mut self.reported[root as usize];
            match (blocked.iter().find(|b| b.root == root), *reported) {
                (Some(now), None) => {
                    crate::warn!(
                        "File system calls on the {} have not returned for {} s ({} waiting); {CAUSE}",
                        root.name(),
                        now.waited.as_secs(),
                        now.calls
                    );
                    *reported = Some(now.waited);
                    changes.push(root);
                }
                (Some(now), Some(longest)) => *reported = Some(longest.max(now.waited)),
                (None, Some(longest)) => {
                    crate::info!(
                        "File system calls on the {} return again, after at least {} s",
                        root.name(),
                        longest.as_secs()
                    );
                    *reported = None;
                    changes.push(root);
                }
                (None, None) => {}
            }
        }
        changes
    }
}

/// Starts, once per process, the watchdog that logs each root that stops
/// answering and answers again.
pub(crate) fn watch() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let spawned = thread::Builder::new().spawn(|| {
            let mut episodes = Episodes::default();
            loop {
                episodes.look(&CALLS, BLOCKED_AFTER);
                thread::sleep(LOOK_EVERY);
            }
        });
        if let Err(error) = spawned {
            crate::warn!("Could not watch storage for calls that do not return: {error}");
        }
    });
}

/// When an API answer stops waiting for a lock.
pub(crate) fn deadline() -> Instant {
    Instant::now() + API_WAIT
}

/// `mutex`, waited for until `deadline` at most: an API answer gives up then,
/// rather than wait behind a call that may never return. `poisoned` is the
/// error of a poisoned lock.
pub(crate) fn lock_until<'a, T>(
    mutex: &'a Mutex<T>,
    deadline: Instant,
    poisoned: &str,
) -> Result<MutexGuard<'a, T>> {
    let mut pause = Duration::from_millis(1);
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => return Err(poisoned.to_owned()),
            Err(TryLockError::WouldBlock) => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(gave_up());
        }
        thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(Duration::from_millis(25));
    }
}

/// Why an answer gave up waiting: a root that does not answer, or else a
/// long operation.
pub(crate) fn gave_up() -> String {
    match blocked().first() {
        Some(blocked) => format!("{BLOCKED}{}", blocked.hint()),
        None => {
            format!("{BUSY}another operation holds what this answer reads; try again in a moment")
        }
    }
}

/// Whether a failed API call could not be served for now: 503.
fn unavailable(error: &str) -> bool {
    [BUSY, BLOCKED, STARTING, NOT_STARTED]
        .iter()
        .any(|start| error.starts_with(start))
}

/// The HTTP status of a failed API call.
pub fn status(error: &str) -> u16 {
    if unavailable(error) {
        503
    } else {
        crate::exclusions::status(error)
    }
}

/// The body of a failed API call: its error and, for one that could not be
/// served for now, a code to tell why, with the reason transfers still wait.
pub fn failure(error: &str) -> Value {
    let mut value = Value::object();
    value.insert("error", error);
    let code = if error.starts_with(BUSY) {
        "busy"
    } else if error.starts_with(BLOCKED) {
        "storage_blocked"
    } else if let Some(rest) = error.strip_prefix(STARTING) {
        let reason = rest.strip_prefix(": ").filter(|reason| !reason.is_empty());
        value.insert("reason", reason.map_or(Value::Null, Value::from));
        "starting"
    } else if error.starts_with(NOT_STARTED) {
        "not_started"
    } else {
        return value;
    };
    value.insert("code", code);
    value
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{fs, os::unix::fs::OpenOptionsExt, path::Path};

    /// A folder of its own, removed when the test ends.
    pub(crate) struct Directory(pub(crate) std::path::PathBuf);
    impl Directory {
        pub(crate) fn new(name: &str) -> Self {
            let suffix: String = crate::crypto::random_bytes::<8>()
                .unwrap()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let path = std::env::temp_dir().join(format!("mynou-{name}-{suffix}"));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Lets a call blocked opening the FIFO at `path` for reading return: a
    /// writer opens it, and is returned to keep it open. The writer never
    /// waits, so a reader not there yet is waited for, ten seconds at most.
    pub(crate) fn release(path: &Path) -> fs::File {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let writer = fs::OpenOptions::new()
                .write(true)
                .custom_flags(crate::store::O_NONBLOCK)
                .open(path);
            match writer {
                Ok(writer) => return writer,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(error) => panic!("no reader opened the FIFO: {error}"),
            }
        }
    }

    /// Waits until `done` holds, for ten seconds at most.
    pub(crate) fn until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_call_blocked_on_a_volume_is_reported_once_then_cleared() {
        // Opening a FIFO for reading blocks until a writer comes, as a call on
        // a volume that does not answer.
        let directory = Directory::new("storage-watch");
        let fifo = directory.0.join("volume");
        crate::store::open_tests::fifo(&fifo);
        let calls = Calls::new();
        let mut episodes = Episodes::default();
        thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let _call = calls.enter(Root::Downloads);
                fs::File::open(&fifo).map(drop)
            });
            until(|| !calls.blocked(Duration::ZERO).is_empty());
            thread::sleep(Duration::from_millis(50));
            assert!(calls.blocked(Duration::from_secs(3600)).is_empty());
            let blocked = calls.blocked(Duration::from_millis(20));
            assert_eq!(blocked.len(), 1);
            assert_eq!(blocked[0].root, Root::Downloads);
            assert_eq!(blocked[0].calls, 1);
            assert!(blocked[0].waited >= Duration::from_millis(50));
            let hint = blocked[0].hint();
            assert!(hint.starts_with("file system calls on the download folder"));
            assert!(hint.ends_with(CAUSE), "{hint}");
            // Another call, quick, on another root: never reported.
            drop(calls.enter(Root::Library));
            let after = Duration::from_millis(20);
            assert_eq!(episodes.look(&calls, after), [Root::Downloads]);
            assert!(episodes.reported[Root::Downloads as usize].is_some());
            // One warning per episode.
            assert!(episodes.look(&calls, after).is_empty());
            let writer = release(&fifo);
            reader.join().unwrap().unwrap();
            drop(writer);
            assert!(calls.blocked(Duration::ZERO).is_empty());
            assert_eq!(episodes.look(&calls, after), [Root::Downloads]);
            assert!(episodes.reported.iter().all(Option::is_none));
            assert!(episodes.look(&calls, after).is_empty());
        });
    }

    #[test]
    fn an_install_is_refused_while_a_call_does_not_return() {
        let directory = Directory::new("storage-install");
        let fifo = directory.0.join("volume");
        crate::store::open_tests::fifo(&fifo);
        let calls = Calls::new();
        let after = Duration::from_millis(50);
        let then = crate::update::WAITS_FOR_STORAGE;
        assert!(calls.answering(after, then).is_ok());
        thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let _call = calls.enter(Root::State);
                fs::File::open(&fifo).map(drop)
            });
            until(|| calls.answering(after, then).is_err());
            let error = calls.answering(after, then).unwrap_err();
            assert_eq!(status(&error), 503);
            let body = failure(&error);
            assert_eq!(
                body.get("code").and_then(Value::as_str),
                Some("storage_blocked")
            );
            assert!(error.contains("on the transfer state folder"), "{error}");
            assert!(error.ends_with(then), "{error}");
            assert!(!error.contains(&*directory.0.to_string_lossy()));
            let writer = release(&fifo);
            reader.join().unwrap().unwrap();
            drop(writer);
        });
        assert!(calls.answering(after, then).is_ok());
    }

    #[test]
    fn calls_beyond_the_table_are_not_noted_and_free_slots_are_reused() {
        let calls = Calls::new();
        let held: Vec<_> = (0..SLOTS).map(|_| calls.enter(Root::State)).collect();
        let extra = calls.enter(Root::Library);
        assert!(extra.0.is_none());
        let blocked = calls.blocked(Duration::ZERO);
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].calls, SLOTS as u32);
        drop(held);
        assert!(calls.blocked(Duration::ZERO).is_empty());
        let again = calls.enter(Root::Library);
        assert!(again.0.is_some());
    }

    #[test]
    fn an_answer_that_gave_up_is_unavailable_with_a_code() {
        let busy = gave_up();
        // Other tests' calls never stay blocked for half a minute.
        assert!(busy.starts_with(BUSY), "{busy}");
        assert_eq!(status(&busy), 503);
        let body = failure(&busy);
        assert_eq!(body.get("code").and_then(Value::as_str), Some("busy"));
        let blocked = Blocked {
            root: Root::Library,
            waited: Duration::from_secs(42),
            calls: 2,
        };
        let text = format!("{BLOCKED}{}", blocked.hint());
        assert_eq!(status(&text), 503);
        let body = failure(&text);
        assert_eq!(
            body.get("code").and_then(Value::as_str),
            Some("storage_blocked")
        );
        let error = body.get("error").and_then(Value::as_str).unwrap();
        assert!(error.contains("on the library have not returned for 42 s"));
        let starting = format!("{STARTING}: waiting for the VPN to connect");
        assert_eq!(status(&starting), 503);
        let body = failure(&starting);
        assert_eq!(body.get("code").and_then(Value::as_str), Some("starting"));
        assert_eq!(
            body.get("reason").and_then(Value::as_str),
            Some("waiting for the VPN to connect")
        );
        assert_eq!(failure(STARTING).get("reason"), Some(&Value::Null));
        // Everything else keeps its status and body.
        assert_eq!(status("Native downloads are disabled"), 400);
        let plain = failure("Native downloads are disabled");
        assert!(plain.get("code").is_none());
    }

    #[test]
    fn a_lock_held_too_long_is_given_up_on() {
        let mutex = Mutex::new(());
        let guard = mutex.lock().unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(100);
        let error = lock_until(&mutex, deadline, "poisoned").unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(status(&error), 503);
        drop(guard);
        assert!(lock_until(&mutex, Instant::now(), "poisoned").is_ok());
    }
}
