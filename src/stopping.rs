//! A stop that cannot wait forever.
//!
//! Stopping Mynou, to exit, to restart or to install an update, waits for its
//! API requests, its workers and its native transfers to end. A thread blocked
//! in a file system call on a volume that does not answer never ends, and the
//! stop behind it would wait as long, with the API closed. Each wait here ends
//! at the stop's deadline: what did not stop by then is named in the log and
//! left to the end of the process, which exits or restarts all the same.
//!
//! Ending the process with such a call in flight keeps state whole: transfer
//! state is written to a temporary file and renamed over the old one, so a
//! write cut short leaves the old file and a stray temporary that nothing
//! reads, as when launchd stops a process that does not exit in time.
use crate::{json::Value, storage};
use std::{
    sync::{Mutex, MutexGuard, Once, PoisonError, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How long stopping may take before Mynou goes on without what did not stop.
pub const STOP_WITHIN: Duration = Duration::from_secs(60);
/// How long installing a staged update may take once Mynou stopped.
pub const INSTALL_WITHIN: Duration = Duration::from_secs(60);
/// How long the guard leaves the process past its deadline before it acts.
const GRACE: Duration = Duration::from_secs(15);
/// How long the guard waits for its log record: the log may be on a volume
/// that does not answer either.
const LOG_WAIT: Duration = Duration::from_secs(2);
/// A call in flight this long when a stop gives up is named as its cause.
const STUCK_CALL: Duration = Duration::from_secs(5);
/// What work on a thread of its own gets past its deadline: a drop that
/// only lets go of a reference is not mistaken for one that hangs.
const MOMENT: Duration = Duration::from_millis(100);

/// A thread a stop waits for, named by the part of Mynou it runs.
pub(crate) type Part = (&'static str, JoinHandle<()>);

/// What the guard does with a process that did not end in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    /// Exits with this status.
    Exit(i32),
    /// Runs the executable again, as an update does.
    Restart,
}

struct State {
    /// What the stop waits for now, and since when, in seconds.
    waiting_for: Option<&'static str>,
    since: Option<u64>,
    /// The parts that did not stop by the deadline.
    unfinished: Vec<&'static str>,
    /// When the guard acts, and how.
    guard: Option<(Instant, Then)>,
}

static STATE: Mutex<State> = Mutex::new(State {
    waiting_for: None,
    since: None,
    unfinished: Vec::new(),
    guard: None,
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits for each thread until `deadline` at most. Returns the parts whose
/// threads had not ended by then, once each; their threads are left to run.
pub(crate) fn join_by(parts: Vec<Part>, deadline: Instant) -> Vec<&'static str> {
    let mut unfinished = Vec::new();
    for (part, thread) in parts {
        let mut pause = Duration::from_millis(1);
        while !thread.is_finished() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            thread::sleep(pause.min(deadline - now));
            pause = (pause * 2).min(Duration::from_millis(50));
        }
        if thread.is_finished() {
            let _ = thread.join();
        } else if !unfinished.contains(&part) {
            unfinished.push(part);
        }
    }
    unfinished
}

/// Runs `work` on a thread of its own and waits for it until `deadline`, or
/// a moment if that passed: `Err(part)` when it had not ended by then, and
/// it runs on.
pub(crate) fn run_by<T: Send + 'static>(
    part: &'static str,
    deadline: Instant,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, &'static str> {
    let (done, result) = mpsc::channel();
    let spawned = thread::Builder::new().spawn(move || {
        let _ = done.send(work());
    });
    if spawned.is_err() {
        return Err(part);
    }
    let left = deadline.saturating_duration_since(Instant::now());
    result.recv_timeout(left.max(MOMENT)).map_err(|_| part)
}

/// Notes that a stop starts now, for status.
pub(crate) fn begin() {
    let mut state = state();
    state.waiting_for = None;
    state.since = Some(crate::store::now());
}

/// Notes what the stop waits for now, for status.
pub(crate) fn waiting_for(part: &'static str) {
    state().waiting_for = Some(part);
}

/// What status says while Mynou stops.
pub fn report() -> Value {
    let state = state();
    let mut value = Value::object();
    let waiting = state.waiting_for.map_or(Value::Null, Value::from);
    value.insert("waiting_for", waiting);
    let since = state.since.map(|at| Value::Number(at as f64));
    value.insert("since", since.unwrap_or(Value::Null));
    let unfinished = state.unfinished.iter().map(|&part| Value::from(part));
    value.insert("unfinished", Value::Array(unfinished.collect()));
    value
}

/// The warning for a stop whose `unfinished` parts did not stop within
/// `within`: parts and storage roots only, never a path.
pub(crate) fn warning(unfinished: &[&str], within: Duration) -> String {
    let cause = match storage::blocked_after(STUCK_CALL).first() {
        Some(blocked) => blocked.hint(),
        None => "no file system call is known to be waiting".to_owned(),
    };
    format!(
        "Stopping did not finish within {} s: {} did not stop; {cause}. Mynou goes on without them",
        within.as_secs(),
        unfinished.join(", ")
    )
}

/// Logs the parts that did not stop by the deadline, for `unfinished`.
pub(crate) fn note(parts: &[&'static str]) {
    if parts.is_empty() {
        return;
    }
    crate::warn!("{}", warning(parts, STOP_WITHIN));
    let mut state = state();
    for part in parts {
        if !state.unfinished.contains(part) {
            state.unfinished.push(part);
        }
    }
}

/// The parts that did not stop by the deadline: a stop that did not finish
/// installs nothing.
pub fn unfinished() -> Vec<&'static str> {
    state().unfinished.clone()
}

/// Makes sure the process ends: if it still runs `within` from now, and a
/// little more, it logs what the stop waited for and does `then`. A later
/// call moves the deadline.
pub fn guard(within: Duration, then: Then) {
    state().guard = Some((Instant::now() + within + GRACE, then));
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        if let Err(error) = thread::Builder::new().spawn(watch) {
            crate::warn!("Could not guard the stop: {error}");
        }
    });
}

fn watch() {
    loop {
        thread::sleep(Duration::from_millis(250));
        let due = {
            let state = state();
            match state.guard {
                Some((at, then)) if Instant::now() >= at => Some((then, state.waiting_for)),
                _ => None,
            }
        };
        let Some((then, part)) = due else {
            continue;
        };
        let action = match then {
            Then::Exit(_) => "exiting",
            Then::Restart => "restarting",
        };
        let text = format!(
            "Mynou did not end in time while it waited for {}; {action} without it",
            part.unwrap_or("its last steps")
        );
        // Records only when the log answers.
        let deadline = Instant::now() + LOG_WAIT;
        let _ = run_by("the log", deadline, move || crate::error!("{text}"));
        match then {
            Then::Exit(status) => std::process::exit(status),
            Then::Restart => {
                let error = crate::update::restart();
                let deadline = Instant::now() + LOG_WAIT;
                let _ = run_by("the log", deadline, move || crate::error!("{error}"));
                // launchd starts a service that exits with an error again.
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        Root,
        tests::{Directory, release},
    };
    use std::fs;

    #[test]
    fn a_stop_gives_up_on_a_thread_stuck_in_a_call_at_its_deadline() {
        // Opening a FIFO for reading blocks until a writer comes, as a call on
        // a volume that does not answer.
        let directory = Directory::new("stop-deadline");
        let volume = directory.0.join("volume");
        crate::store::open_tests::fifo(&volume);
        let stuck = {
            let volume = volume.clone();
            thread::spawn(move || {
                let _call = storage::enter(Root::Library);
                let _ = fs::File::open(volume);
            })
        };
        let quick = thread::spawn(|| thread::sleep(Duration::from_millis(20)));
        let started = Instant::now();
        let deadline = started + Duration::from_millis(300);
        let parts = vec![("library repair", stuck), ("indexer feeds", quick)];
        assert_eq!(join_by(parts, deadline), ["library repair"]);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
        assert!(waited < Duration::from_secs(3), "{waited:?}");
        // Work on a thread of its own is given up on the same way.
        let deadline = Instant::now() + Duration::from_millis(100);
        let blocked = volume.clone();
        let open = move || fs::File::open(blocked).is_ok();
        let opened = run_by("native transfers", deadline, open);
        assert_eq!(opened, Err("native transfers"));
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(run_by("quick", deadline, || 7), Ok(7));
        // The warning names the part, never a path.
        let text = warning(&["library repair"], STOP_WITHIN);
        assert!(text.starts_with("Stopping did not finish within 60 s"));
        assert!(text.contains("library repair did not stop"), "{text}");
        assert!(!text.contains(&*directory.0.to_string_lossy()), "{text}");
        let writer = release(&volume);
        drop(writer);
    }
}
