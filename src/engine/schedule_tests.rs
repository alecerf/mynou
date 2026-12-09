//! When the background work runs next: the computation of each task's next
//! time and state, the record the worker loops keep, and what the engine
//! says of each task without workers or with them.
use super::{
    Engine, lock,
    schedule::{PAUSE, Pass, Passes, State, Task, combine, item_next, unix},
};
use crate::{config, crypto::random_bytes, json::Value, store};
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let suffix: String = random_bytes::<8>()
            .unwrap()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(std::env::temp_dir().join(format!("mynou-engine-schedule-{suffix}")))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source(id: &str, state: State, every: u64, next: Option<u64>, last: Option<u64>) -> Task {
    let mut task = Task::new(id, id)
        .every(every)
        .last(last.unwrap_or(0), Some("ok"));
    task.state = state;
    task.next_run_at = next;
    task
}

#[test]
fn instants_become_unix_seconds_rounded_away_from_now() {
    let clock = Instant::now();
    let now = 1_800_000_000;
    assert_eq!(unix(clock, clock, now), now);
    assert_eq!(unix(clock + Duration::from_secs(90), clock, now), now + 90);
    // A part of a second ahead is a whole second: never earlier than due.
    assert_eq!(
        unix(clock + Duration::from_millis(1_500), clock, now),
        now + 2
    );
    if let Some(past) = clock.checked_sub(Duration::from_secs(30)) {
        assert_eq!(unix(past, clock, now), now - 30);
    }
    assert_eq!(
        unix(clock + Duration::from_secs(5), clock, u64::MAX),
        u64::MAX
    );
}

#[test]
fn work_due_waits_for_the_next_turn_and_coming_work_for_its_time() {
    let now = 10_000;
    // Due work is taken at the loop's next turn, or now without a record.
    assert_eq!(
        item_next(true, Some(20_000), Some(10_060), now),
        Some(10_060)
    );
    assert_eq!(item_next(true, None, None, now), Some(now));
    // A turn that is late says so: its time stays in the past.
    assert_eq!(item_next(true, None, Some(9_000), now), Some(9_000));
    // Nothing due: the first item, but not before the loop wakes.
    assert_eq!(
        item_next(false, Some(20_000), Some(10_060), now),
        Some(20_000)
    );
    assert_eq!(
        item_next(false, Some(10_030), Some(10_060), now),
        Some(10_060)
    );
    assert_eq!(item_next(false, Some(20_000), None, now), Some(20_000));
    // Nothing due and nothing to come: no next time.
    assert_eq!(item_next(false, None, Some(10_060), now), None);
}

#[test]
fn a_task_of_several_sources_runs_when_its_first_source_does() {
    let sources = vec![
        source("a", State::Scheduled, 900, Some(5_000), Some(4_100)),
        source("b", State::Backoff, 1_800, Some(4_200), Some(4_150)),
        source("c", State::Off, 60, Some(4_000), Some(4_190)),
    ];
    let task = combine(Task::new("feeds", "Indexer feeds"), sources, "all off");
    assert_eq!(task.state, State::Scheduled);
    // The soonest and the most frequent of the sources that are on.
    assert_eq!(task.next_run_at, Some(4_200));
    assert_eq!(task.interval_secs, Some(900));
    // The last run of any source, even one turned off since.
    assert_eq!(task.last_run_at, Some(4_190));
    assert_eq!(task.last_outcome.as_deref(), Some("ok"));
    assert_eq!(task.reason, None);
    assert_eq!(task.sources.as_ref().map(Vec::len), Some(3));
}

#[test]
fn a_task_of_several_sources_takes_the_state_that_tells_most() {
    let combined = |states: &[State]| {
        let sources = states
            .iter()
            .enumerate()
            .map(|(n, state)| source(&n.to_string(), *state, 60, Some(100 + n as u64), None))
            .collect();
        combine(Task::new("t", "T"), sources, "Every source is off")
    };
    let running = combined(&[State::Scheduled, State::Running, State::Backoff]);
    assert_eq!(running.state, State::Running);
    let backoff = combined(&[State::Backoff, State::Backoff, State::Off]);
    assert_eq!(backoff.state, State::Backoff);
    assert!(backoff.reason.is_some());
    assert_eq!(backoff.next_run_at, Some(100));
    // A connection that is up keeps the task on; the other one's retry is
    // still its next time.
    let mixed = combined(&[State::Continuous, State::Backoff]);
    assert_eq!(mixed.state, State::Continuous);
    assert_eq!(mixed.next_run_at, Some(100));
    let mut waiting = combined(&[State::Waiting, State::Waiting]);
    assert_eq!(waiting.state, State::Waiting);
    waiting = combined(&[State::Idle, State::Waiting]);
    assert_eq!(waiting.state, State::Idle);
    let off = combined(&[State::Off, State::Off]);
    assert_eq!(off.state, State::Off);
    assert_eq!(off.reason.as_deref(), Some("Every source is off"));
    assert_eq!(off.next_run_at, None);
    assert_eq!(off.interval_secs, None);
    let none = combine(Task::new("t", "T"), Vec::new(), "Nothing is set up");
    assert_eq!(none.state, State::Off);
    assert_eq!(none.sources, Some(Vec::new()));
}

#[test]
fn the_loops_record_their_passes_and_their_next_turn() {
    let passes = Passes::default();
    assert_eq!(passes.get("series"), None);
    let before = store::now();
    passes.begin("series");
    let pass = passes.get("series").unwrap();
    assert!(pass.running_since >= before);
    assert_eq!(pass.finished_at, 0);
    passes.end("series", false, PAUSE);
    let pass = passes.get("series").unwrap();
    assert_eq!(pass.running_since, 0);
    assert!(pass.failed);
    assert_eq!(pass.next_at, pass.finished_at + 60);
    // A pass with no length worth telling keeps the next turn of the loop.
    passes.wake("wanted", Duration::from_secs(1_800));
    let next = passes.get("wanted").unwrap().next_at;
    passes.ran("wanted", true);
    let pass = passes.get("wanted").unwrap();
    assert_eq!((pass.next_at, pass.failed), (next, false));
    assert!(pass.finished_at >= before);
    assert_eq!(passes.get("series").map(|pass| pass.failed), Some(true));
}

#[test]
fn a_task_reads_as_json_with_unix_seconds_and_named_sources() {
    let mut task = Task::new("feeds", "Indexer feeds")
        .every(900)
        .last(1_000, Some("ok"));
    task.next_run_at = Some(1_900);
    let mut off = Task::new("source-01", "First indexer").hold(State::Off, "Paused");
    off.interval_secs = Some(900);
    task.sources = Some(vec![off]);
    let value = task.to_json(false);
    assert_eq!(value.get("id"), Some(&Value::from("feeds")));
    assert_eq!(value.get("label"), Some(&Value::from("Indexer feeds")));
    assert_eq!(value.get("interval_secs"), Some(&Value::Number(900.0)));
    assert_eq!(value.get("last_run_at"), Some(&Value::Number(1_000.0)));
    assert_eq!(value.get("last_outcome"), Some(&Value::from("ok")));
    assert_eq!(value.get("next_run_at"), Some(&Value::Number(1_900.0)));
    assert_eq!(value.get("state"), Some(&Value::from("scheduled")));
    assert_eq!(value.get("reason"), Some(&Value::Null));
    let sources = value.get("sources").and_then(Value::as_array).unwrap();
    assert_eq!(sources[0].get("name"), Some(&Value::from("First indexer")));
    assert_eq!(sources[0].get("label"), None);
    assert_eq!(sources[0].get("state"), Some(&Value::from("off")));
    assert_eq!(sources[0].get("reason"), Some(&Value::from("Paused")));
    assert_eq!(sources[0].get("next_run_at"), Some(&Value::Null));
    assert_eq!(sources[0].get("last_outcome"), Some(&Value::Null));
    assert!(sources[0].get("sources").is_none());
    // A task without sources has no list of them.
    assert!(
        Task::new("update", "Update check")
            .to_json(false)
            .get("sources")
            .is_none()
    );
    // No run yet: no outcome either.
    let never = Task::new("t", "T").last(0, Some("ok"));
    assert_eq!((never.last_run_at, never.last_outcome), (None, None));
    let _ = Pass::default();
}

/// Settings with native transfers on a peerless client, then `change`.
fn settings(directory: &Directory, change: impl FnOnce(&mut Value)) -> config::Config {
    let mut value = config::default_json();
    value.insert("listen", "127.0.0.1:0");
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("listen_port", 0_u32);
    downloads.insert("seed", false);
    downloads.insert("dht", false);
    downloads.insert("pex", false);
    change(&mut value);
    config::from_json(&value, &directory.0).unwrap()
}

fn tasks(engine: &Engine) -> Vec<Value> {
    let schedule = engine.schedule().unwrap();
    let now = schedule.get("now").and_then(Value::as_u64).unwrap();
    assert!(now.abs_diff(store::now()) <= 2);
    schedule
        .get("tasks")
        .and_then(Value::as_array)
        .unwrap()
        .to_vec()
}

fn task<'a>(tasks: &'a [Value], id: &str) -> &'a Value {
    tasks
        .iter()
        .find(|task| task.get("id") == Some(&Value::from(id)))
        .unwrap_or_else(|| panic!("no task {id}"))
}

fn text<'a>(task: &'a Value, field: &str) -> Option<&'a str> {
    task.get(field).and_then(Value::as_str)
}

#[test]
fn without_workers_every_task_says_why_it_does_not_run() {
    let directory = Directory::new();
    let engine = Engine::open_for_management(settings(&directory, |_| {})).unwrap();
    let all = tasks(&engine);
    let ids: Vec<_> = all.iter().filter_map(|task| text(task, "id")).collect();
    assert_eq!(
        ids,
        [
            "requests",
            "feeds",
            "cross_seed",
            "wanted",
            "series",
            "library",
            "watchlists",
            "transfers",
            "irc",
            "cross_seed_scan",
            "season_folders",
            "update",
        ]
    );
    for task in &all {
        assert_eq!(text(task, "state"), Some("off"), "{task:?}");
        assert!(text(task, "reason").is_some(), "{task:?}");
        assert_eq!(task.get("next_run_at"), Some(&Value::Null));
    }
    // A task off by its settings keeps the setting's reason.
    let reason = text(task(&all, "library"), "reason").unwrap();
    assert!(reason.contains("monitoring"), "{reason}");
    assert_eq!(
        text(task(&all, "series"), "reason"),
        Some("Episode lists come from TMDB, which is off")
    );
    let reason = text(task(&all, "requests"), "reason").unwrap();
    assert_eq!(reason, "The background workers are not running");
}

#[test]
fn with_workers_each_task_runs_next_from_what_its_loop_recorded() {
    let directory = Directory::new();
    let engine = Engine::open_for_management(settings(&directory, |value| {
        let monitoring = value.get_mut("monitoring").unwrap();
        monitoring.insert("enabled", true);
        monitoring.insert("search", true);
        monitoring.insert("interval_secs", 3_600_u32);
        value.get_mut("catalog").unwrap().insert("enabled", true);
    }))
    .unwrap();
    engine.passes.workers_started();
    let now = store::now();
    // Nothing in the library or followed: nothing to do yet.
    let all = tasks(&engine);
    assert_eq!(text(task(&all, "requests"), "state"), Some("continuous"));
    assert_eq!(text(task(&all, "library"), "state"), Some("idle"));
    assert_eq!(text(task(&all, "series"), "state"), Some("idle"));
    assert_eq!(text(task(&all, "wanted"), "state"), Some("idle"));
    assert_eq!(
        text(task(&all, "wanted"), "reason"),
        Some("No title is wanted")
    );
    let library = task(&all, "library");
    assert_eq!(library.get("interval_secs"), Some(&Value::Number(3_600.0)));
    // The series loop ran a pass that failed, and looks again in a minute.
    engine.passes.begin("series");
    let running = tasks(&engine);
    assert_eq!(text(task(&running, "series"), "state"), Some("running"));
    *lock(&engine.last_series_error).unwrap() = Some("Series refresh: synthetic".into());
    engine.passes.end("series", false, PAUSE);
    let all = tasks(&engine);
    let series = task(&all, "series");
    assert_eq!(text(series, "last_outcome"), Some("failed"));
    assert!(
        series
            .get("last_run_at")
            .and_then(Value::as_u64)
            .is_some_and(|at| at >= now)
    );
    assert_eq!(series.get("interval_secs"), Some(&Value::Number(3_600.0)));
    // A watchlist pass: none is set up, so the task is off whatever ran.
    assert_eq!(text(task(&all, "watchlists"), "state"), Some("off"));
    // Season folders: the first pass a few minutes after the start.
    engine
        .passes
        .wake("season_folders", Duration::from_secs(300));
    let all = tasks(&engine);
    let folders = task(&all, "season_folders");
    let next = folders.get("next_run_at").and_then(Value::as_u64).unwrap();
    assert!((now + 299..=store::now() + 300).contains(&next), "{next}");
    assert_eq!(folders.get("interval_secs"), Some(&Value::Number(21_600.0)));
    assert_eq!(text(folders, "state"), Some("scheduled"));
    // No update loop runs in a test build: it says why.
    let update = task(&all, "update");
    assert_eq!(text(update, "state"), Some("off"));
    assert!(text(update, "reason").is_some_and(|reason| reason.contains("release")));
    // While Mynou stops, nothing runs any more.
    engine
        .stopped
        .store(true, std::sync::atomic::Ordering::Release);
    let all = tasks(&engine);
    for task in &all {
        assert_eq!(text(task, "state"), Some("off"), "{task:?}");
    }
    assert_eq!(
        text(task(&all, "season_folders"), "reason"),
        Some("Mynou is stopping")
    );
}
