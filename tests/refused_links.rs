//! A request whose .torrent link answers other than with success: refused
//! for good, rate limited, or failing for now.
use crate::library_support::*;

use mynou::config;
use mynou::engine::{Engine, lock};
use mynou::json::Value;
use mynou::store::Job;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const HD: &str = r#"{"resolutions":[1080,720],"languages":["en"]}"#;
const BASELINE: &str = "Fixture.Movie.2024.720p.WEB-DL.EN";
const BETTER: &str = "Fixture.Movie.2024.1080p.WEB-DL.EN";

/// .torrent links on a local tracker, each answering with its own status.
struct Links {
    url: String,
    statuses: Arc<Mutex<BTreeMap<String, u16>>>,
    hits: Arc<Mutex<Vec<String>>>,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Links {
    fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let statuses = Arc::new(Mutex::new(BTreeMap::<String, u16>::new()));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (thread_statuses, thread_hits) = (statuses.clone(), hits.clone());
        let thread_stopped = stopped.clone();
        let thread = thread::spawn(move || {
            while !thread_stopped.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("Cannot accept link fixture request: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut header = Vec::new();
                let mut byte = [0];
                while !header.ends_with(b"\r\n\r\n") && header.len() < 16_384 {
                    if stream.read_exact(&mut byte).is_err() {
                        break;
                    }
                    header.push(byte[0]);
                }
                let header = String::from_utf8_lossy(&header);
                let name = header
                    .strip_prefix("GET /")
                    .and_then(|rest| rest.split_once(".torrent?"))
                    .map(|(name, _)| name.to_owned())
                    .unwrap_or_default();
                let status = thread_statuses
                    .lock()
                    .unwrap()
                    .get(&name)
                    .copied()
                    .unwrap_or(404);
                thread_hits.lock().unwrap().push(name);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        Self {
            url,
            statuses,
            hits,
            stopped,
            thread: Some(thread),
        }
    }

    /// The link `name`, with its passkey, answering `status`.
    fn link(&self, name: &str, status: u16) -> String {
        self.statuses.lock().unwrap().insert(name.into(), status);
        format!("{}/{name}.torrent?passkey={DOWNLOAD_SECRET}", self.url)
    }

    fn hits(&self, name: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|hit| *hit == name)
            .count()
    }
}

impl Drop for Links {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn unavailable_magnet(suffix: &str) -> String {
    format!("magnet:?xt=urn:btih:0123456789012345678901234567890123456789&dn={suffix}")
}

/// An engine that downloads, allowing `max_attempts` attempts.
fn engine(directory: &Directory, indexer: &Indexer, max_attempts: u32) -> Arc<Engine> {
    let mut value = configuration(Some(indexer), HD);
    value.insert("max_attempts", max_attempts);
    let Value::Object(downloads) = value.get_mut("downloads").unwrap() else {
        panic!("downloads section")
    };
    downloads.insert("enabled".into(), true.into());
    Engine::open(config::from_json(&value, &directory.0).unwrap()).unwrap()
}

fn job(engine: &Engine, id: &str) -> Job {
    lock(&engine.store).unwrap().get(id).unwrap().unwrap()
}

/// Runs the engine until `id` is as `done` wants it.
fn tick_until(engine: &Arc<Engine>, id: &str, done: impl Fn(&Job) -> bool) -> Job {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let job = job(engine, id);
        if done(&job) {
            return job;
        }
        assert!(
            Instant::now() < deadline,
            "Job {id} stayed {} {:?}",
            job.state,
            job.last_error
        );
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
}

fn error(job: &Job) -> &str {
    let error = job.last_error.as_deref().unwrap_or_default();
    assert!(!error.contains(DOWNLOAD_SECRET) && !error.contains("http"));
    error
}

#[test]
fn a_link_refused_for_good_refuses_its_release_and_a_search_takes_another() {
    let directory = Directory::new();
    let links = Links::open();
    let refused = links.link("better", 403);
    let indexer = Indexer::open(Value::Array(vec![
        release(BETTER, 100, &refused),
        release(BASELINE, 1, &unavailable_magnet("baseline")),
    ]));
    let engine = engine(&directory, &indexer, 5);
    let id = engine.submit(movie("Fixture Movie")).unwrap().remove(0).id;

    let failed = tick_until(&engine, &id, |job| job.attempts > 0);
    assert_eq!(error(&failed), "Metadata download was rejected (HTTP 403)");
    assert_eq!(failed.rejected_releases, [BETTER]);
    // The next attempt searches again, after the usual wait.
    assert_eq!(failed.state, "queued");
    assert_eq!(failed.attempts, 1);
    assert!(failed.next_attempt_at > 0);
    assert!(failed.release.is_none());
    assert!(failed.acquisition_url.is_none());
    assert_eq!(links.hits("better"), 1);

    // It takes the next release, and never asks the refused link again.
    let searches = indexer.calls.load(Ordering::Relaxed);
    let downloading = tick_until(&engine, &id, |job| job.state == "downloading");
    assert!(indexer.calls.load(Ordering::Relaxed) > searches);
    assert_eq!(downloading.release.as_ref().unwrap().title, BASELINE);
    assert_eq!(downloading.rejected_releases, [BETTER]);
    assert_eq!(downloading.attempts, 1);
    assert_eq!(links.hits("better"), 1);
}

#[test]
fn a_link_refused_for_good_on_the_last_attempt_stops_with_its_release_refused() {
    let directory = Directory::new();
    let links = Links::open();
    let refused = links.link("better", 410);
    let indexer = Indexer::open(Value::Array(vec![release(BETTER, 100, &refused)]));
    let engine = engine(&directory, &indexer, 1);
    let id = engine.submit(movie("Fixture Movie")).unwrap().remove(0).id;

    let failed = tick_until(&engine, &id, |job| job.attempts > 0);
    assert_eq!(error(&failed), "Metadata download was rejected (HTTP 410)");
    assert_eq!(failed.state, "failed");
    assert_eq!(failed.next_attempt_at, 0);
    assert_eq!(failed.rejected_releases, [BETTER]);
    assert!(!engine.tick().unwrap());
    assert_eq!(links.hits("better"), 1);

    // A retry searches again and passes over the refused release.
    engine.retry(&id).unwrap();
    let wanted = tick_until(&engine, &id, |job| job.state == "wanted");
    assert_eq!(wanted.rejected_releases, [BETTER]);
    assert_eq!(links.hits("better"), 1);
}

#[test]
fn a_rate_limited_link_spends_no_attempt_and_is_asked_again_later() {
    let directory = Directory::new();
    let links = Links::open();
    let limited = links.link("better", 429);
    let indexer = Indexer::open(Value::Array(vec![release(BETTER, 100, &limited)]));
    let engine = engine(&directory, &indexer, 5);
    let id = engine.submit(movie("Fixture Movie")).unwrap().remove(0).id;

    let waiting = tick_until(&engine, &id, |job| job.last_error.is_some());
    // The indexer runtime asks the link: its 429 rests the source, 60 s
    // without a Retry-After, and the job waits that long.
    assert_eq!(error(&waiting), "Indexer: source rate limit reached");
    assert_eq!(waiting.state, "queued");
    assert_eq!(waiting.attempts, 0);
    assert!(waiting.rejected_releases.is_empty());
    // The same link, a few minutes later.
    assert_eq!(waiting.acquisition_url.as_deref(), Some(limited.as_str()));
    assert_eq!(waiting.release.as_ref().unwrap().title, BETTER);
    let wait = waiting.next_attempt_at.saturating_sub(mynou::store::now());
    assert!((50..=61).contains(&wait), "{wait}");
    assert!(!engine.tick().unwrap());
    assert_eq!(links.hits("better"), 1);
}

#[test]
fn a_failing_link_keeps_the_backoff_and_is_asked_again() {
    let directory = Directory::new();
    let links = Links::open();
    let failing = links.link("better", 500);
    let indexer = Indexer::open(Value::Array(vec![release(BETTER, 100, &failing)]));
    let engine = engine(&directory, &indexer, 5);
    let id = engine.submit(movie("Fixture Movie")).unwrap().remove(0).id;

    let failed = tick_until(&engine, &id, |job| job.attempts > 0);
    assert_eq!(error(&failed), "Metadata download was rejected (HTTP 500)");
    assert_eq!(failed.state, "failed");
    assert_eq!(failed.attempts, 1);
    let wait = failed.next_attempt_at.saturating_sub(mynou::store::now());
    assert!((1..=2).contains(&wait), "{wait}");
    assert!(failed.rejected_releases.is_empty());
    assert_eq!(failed.acquisition_url.as_deref(), Some(failing.as_str()));

    let again = tick_until(&engine, &id, |job| job.attempts > 1);
    assert_eq!(again.state, "failed");
    assert!(again.rejected_releases.is_empty());
    assert_eq!(links.hits("better"), 2);
}

#[test]
fn an_upgrade_refused_by_its_link_refuses_the_release_for_its_parent_too() {
    const OTHER: &str = "Fixture.Movie.2024.1080p.WEB-DL.EN.PROPER";
    let directory = Directory::new();
    let links = Links::open();
    let refused = links.link("better", 403);
    let other = unavailable_magnet("other");
    let indexer = Indexer::open(Value::Array(vec![release(BETTER, 100, &refused)]));
    let engine = engine(&directory, &indexer, 5);
    let original = local_import(&engine, &directory.0, "Fixture Movie");
    engine.set_baseline(&original.id, BASELINE).unwrap();
    let report = engine.check_upgrades(true).unwrap();
    assert_eq!(report.get("queued").and_then(Value::as_u64), Some(1));
    let children = |engine: &Engine| -> Vec<Job> {
        lock(&engine.store)
            .unwrap()
            .list()
            .unwrap()
            .into_iter()
            .filter(|job| job.upgrade_parent.as_deref() == Some(original.id.as_str()))
            .collect()
    };
    let child = children(&engine).remove(0);
    assert_eq!(child.release.as_ref().unwrap().title, BETTER);

    // Its link is its own: no automatic retry would find another.
    let failed = tick_until(&engine, &child.id, |job| job.state == "failed");
    assert_eq!(error(&failed), "Metadata download was rejected (HTTP 403)");
    assert_eq!(failed.next_attempt_at, 0);
    assert_eq!(failed.rejected_releases, [BETTER]);
    assert_eq!(job(&engine, &original.id).rejected_releases, [BETTER]);
    assert_eq!(links.hits("better"), 1);

    // The next upgrade check passes over the refused release for the next one.
    indexer.replace(Value::Array(vec![
        release(BETTER, 100, &refused),
        release(OTHER, 1, &other),
    ]));
    let report = engine.check_upgrades(true).unwrap();
    assert_eq!(report.get("queued").and_then(Value::as_u64), Some(1));
    let next: Vec<Job> = children(&engine)
        .into_iter()
        .filter(|job| job.id != child.id)
        .collect();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].release.as_ref().unwrap().title, OTHER);
    assert_eq!(next[0].request.source_url.as_deref(), Some(other.as_str()));
    assert_eq!(links.hits("better"), 1);
}
