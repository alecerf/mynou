//! Feed watching uses synthetic loopback feeds and local jobs. No real source,
//! tracker or media is contacted.
use crate::api_support;
use crate::irc_routing_support;
use crate::irc_support;
use crate::library_support;
use crate::transfer_support;

use api_support::{Server, TOKEN};
use library_support::Directory;
use mynou::{
    config,
    engine::{Engine, lock},
    indexers::ControlRequest,
    integrations,
    json::{self, Value},
    store::{self, Job, RecordedRelease, Request},
};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: String,
    body: String,
}

struct Feed {
    url: String,
    reply: Arc<Mutex<Reply>>,
    requests: Arc<AtomicUsize>,
    lines: Arc<Mutex<Vec<String>>>,
    hold: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Feed {
    fn open(body: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let reply = Arc::new(Mutex::new(Reply {
            status: 200,
            headers: String::new(),
            body,
        }));
        let requests = Arc::new(AtomicUsize::new(0));
        let lines = Arc::new(Mutex::new(Vec::new()));
        let hold = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (r, q, l, h, s) = (
            reply.clone(),
            requests.clone(),
            lines.clone(),
            hold.clone(),
            stop.clone(),
        );
        let thread = thread::spawn(move || {
            while !s.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("Feed fixture accept failed: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    assert!(head.len() < 16_384);
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap();
                l.lock()
                    .unwrap()
                    .push(head.lines().next().unwrap().to_owned());
                q.fetch_add(1, Ordering::AcqRel);
                let deadline = Instant::now() + Duration::from_secs(5);
                while h.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(2));
                }
                let reply = r.lock().unwrap().clone();
                // The client may stop waiting before a held reply is written.
                let _ = write!(
                    stream,
                    "HTTP/1.1 {} Fixture\r\n{}Content-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reply.headers,
                    reply.body.len(),
                    reply.body
                );
            }
        });
        Self {
            url,
            reply,
            requests,
            lines,
            hold,
            stop,
            thread: Some(thread),
        }
    }
    fn set(&self, body: String) {
        self.respond(200, "", body);
    }
    fn respond(&self, status: u16, headers: &str, body: String) {
        *self.reply.lock().unwrap() = Reply {
            status,
            headers: headers.into(),
            body,
        };
    }
    fn requests(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hash(n: u64) -> String {
    format!("{n:040x}")
}
fn magnet(n: u64) -> String {
    format!("magnet:?xt=urn:btih:{}", hash(n))
}
fn item(title: &str, n: u64, seeders: u32) -> String {
    format!(
        "<item><title>{title}</title><guid>fixture-guid-{n}</guid><enclosure url=\"{}\" length=\"1\" type=\"application/x-bittorrent\"/><seeders>{seeders}</seeders></item>",
        magnet(n)
    )
}
fn rss(items: &[String]) -> String {
    format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>fixture</title>{}</channel></rss>",
        items.concat()
    )
}
fn movie(title: &str, id: u64) -> Request {
    Request {
        kind: "movie".into(),
        title: title.into(),
        year: 2024,
        season: 0,
        episode: 0,
        tmdb_id: Some(id),
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
        source_path: None,
        source_url: None,
    }
}
fn source(id: &str, feed: &Feed, kind: &str) -> Value {
    let mut s = Value::object();
    s.insert("id", id);
    s.insert("name", id);
    s.insert("kind", kind);
    s.insert("url", format!("{}/feed", feed.url));
    s.insert("api_key_env", "MYNOU_ABSENT_FEED_FIXTURE_KEY_110");
    let mut watch = Value::object();
    watch.insert("enabled", true);
    watch.insert("interval_secs", 60_u32);
    s.insert("watch", watch);
    s
}
fn configuration(sources: Vec<Value>) -> Value {
    let mut v = config::default_json();
    v.insert(
        "selection",
        mynou::selection::SelectionConfig::default().to_json(),
    );
    v.insert("listen", "127.0.0.1:0");
    v.insert("indexers", Value::Array(sources));
    v
}
fn open(dir: &Directory, sources: Vec<Value>) -> Arc<Engine> {
    Engine::open_for_management(config::from_json(&configuration(sources), &dir.0).unwrap())
        .unwrap()
}
fn submit(engine: &Engine, request: Request) -> Job {
    // A rejected fixture request is reported without echoing the error.
    engine
        .submit(request)
        .map_err(|_| ())
        .expect("The fixture request was rejected")
        .remove(0)
}
fn state_dir(dir: &Directory) -> PathBuf {
    dir.0.join("state/jobs")
}
fn stored(engine: &Engine, id: &str) -> Job {
    lock(&engine.store).unwrap().get(id).unwrap().unwrap()
}
fn first(report: &Value) -> &Value {
    &report.get("sources").unwrap().as_array().unwrap()[0]
}
fn outcome(row: &Value) -> &str {
    row.get("outcome").unwrap().as_str().unwrap()
}
fn num(row: &Value, key: &str) -> u64 {
    row.get(key).unwrap().as_u64().unwrap()
}
fn text(row: &Value, key: &str) -> String {
    row.get(key).unwrap().as_str().unwrap().to_owned()
}
fn status(engine: &Engine, index: usize) -> Value {
    engine
        .feeds()
        .unwrap()
        .get("sources")
        .unwrap()
        .as_array()
        .unwrap()[index]
        .clone()
}
fn no_private(v: &Value) {
    let s = json::stringify(v);
    let (first, second) = (hash(1), hash(2));
    for private in [
        "127.0.0.1",
        "http://",
        "magnet:",
        "Fixture",
        "fixture-guid",
        "MYNOU_ABSENT",
        first.as_str(),
        second.as_str(),
    ] {
        assert!(!s.contains(private), "Feed report exposed {private}");
    }
}
fn reviewed(engine: &Engine, id: &str, action: &str) -> ControlRequest {
    let mut q = ControlRequest {
        action: action.into(),
        apply: false,
        plan_id: None,
    };
    q.plan_id = Some(
        engine
            .indexer_control(id, &q)
            .unwrap()
            .get("plan_id")
            .unwrap()
            .as_str()
            .unwrap()
            .into(),
    );
    q.apply = true;
    q
}

#[test]
fn first_poll_baselines_and_later_polls_route_only_new_entries_to_existing_demand() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let job = submit(&engine, movie("Fixture Movie", 7));

    let report = engine.feeds_poll(None, true).unwrap();
    let row = first(&report);
    assert_eq!(outcome(row), "ok");
    assert_eq!(row.get("baseline"), Some(&Value::Bool(true)));
    assert_eq!((num(row, "observed"), num(row, "new")), (1, 0));
    assert!(stored(&engine, &job.id).acquisition_url.is_none());
    // The poll asks for the feed itself, never for a title.
    assert!(
        feed.lines
            .lock()
            .unwrap()
            .iter()
            .all(|line| line.starts_with("GET /feed ") && !line.contains("q="))
    );

    feed.set(rss(&[
        item("Other.Movie.2024.1080p.WEB-DL", 3, 9),
        item("Fixture.Movie.2024.1080p.BluRay", 2, 5),
        item("Fixture.Movie.2024.720p.WEB-DL", 4, 0),
        item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5),
    ]));
    let report = engine.feeds_poll(None, true).unwrap();
    let row = first(&report);
    assert_eq!(outcome(row), "ok");
    assert_eq!(row.get("baseline"), Some(&Value::Bool(false)));
    assert_eq!((num(row, "observed"), num(row, "new")), (4, 3));
    assert_eq!(num(row, "routed"), 1);
    let routed = stored(&engine, &job.id);
    assert_eq!(routed.state, "queued");
    assert_eq!(routed.acquisition_url, Some(magnet(2)));
    assert_eq!(
        routed.release,
        Some(RecordedRelease {
            source_id: Some("feed-a".into()),
            // The fixture enclosure advertises one byte.
            size_bytes: Some(1),
            title: "Fixture.Movie.2024.1080p.BluRay".into(),
            profile: "any".into(),
        })
    );
    // Entries without matching demand never create requests.
    assert_eq!(lock(&engine.store).unwrap().list().unwrap().len(), 1);

    let report = engine.feeds_poll(None, true).unwrap();
    let row = first(&report);
    assert_eq!((num(row, "new"), num(row, "routed")), (0, 0));
    assert_eq!(stored(&engine, &job.id), routed);
    no_private(&engine.feeds().unwrap());
    no_private(&report);
}

#[test]
fn title_profiles_select_distinct_feed_releases_after_restart() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let mut value = configuration(vec![source("feed-a", &feed, "rss")]);
    value.insert(
        "selection",
        json::parse(
            r#"{
        "movie_profile":"hd", "episode_profile":"hd",
        "profiles":{"hd":{"resolutions":[1080]},"uhd":{"resolutions":[2160]}}
    }"#,
        )
        .unwrap(),
    );
    let cfg = config::from_json(&value, &dir.0).unwrap();
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    let first_job = submit(&engine, movie("First Movie", 7));
    let second_job = submit(&engine, movie("Second Movie", 8));
    let mut change = mynou::profiles::ControlRequest::from_json(
        &json::parse(r#"{"action":"set","kind":"movie","tmdb_id":8,"profile":"uhd"}"#).unwrap(),
    )
    .unwrap();
    change.plan_id = Some(
        engine
            .title_profile_control(&change)
            .unwrap()
            .get("plan_id")
            .unwrap()
            .as_str()
            .unwrap()
            .into(),
    );
    change.apply = true;
    engine.title_profile_control(&change).unwrap();
    engine.feeds_poll(None, true).unwrap();
    drop(engine);

    let engine = Engine::open_for_management(cfg).unwrap();
    feed.set(rss(&[
        item("First.Movie.2024.1080p.WEB-DL", 1, 5),
        item("First.Movie.2024.2160p.WEB-DL", 2, 5),
        item("Second.Movie.2024.1080p.WEB-DL", 3, 5),
        item("Second.Movie.2024.2160p.WEB-DL", 4, 5),
    ]));
    assert_eq!(
        num(first(&engine.feeds_poll(None, true).unwrap()), "routed"),
        2
    );
    for (id, hash, profile) in [(&first_job.id, 1, "hd"), (&second_job.id, 4, "uhd")] {
        let selected = stored(&engine, id);
        assert_eq!(selected.acquisition_url, Some(magnet(hash)));
        assert_eq!(selected.release.unwrap().profile, profile);
    }
}

#[test]
fn restart_keeps_the_cursor_and_never_replays_history() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let sources = || vec![source("feed-a", &feed, "rss")];
    let engine = open(&dir, sources());
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, true).unwrap())),
        "ok"
    );
    // Published while nobody wanted it: considered, never acquired later.
    feed.set(rss(&[
        item("Fixture.Movie.2024.1080p.BluRay", 2, 5),
        item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5),
    ]));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(
        (num(first(&report), "new"), num(first(&report), "routed")),
        (1, 0)
    );
    let job = submit(&engine, movie("Fixture Movie", 7));
    drop(engine);

    let engine = open(&dir, sources());
    let row = status(&engine, 0);
    assert_eq!(row.get("baselined"), Some(&Value::Bool(true)));
    assert_eq!(text(&row, "successes"), "2");
    assert_eq!(num(&row, "retained_identities"), 2);
    let report = engine.feeds_poll(None, true).unwrap();
    let row = first(&report);
    assert_eq!(row.get("baseline"), Some(&Value::Bool(false)));
    assert_eq!((num(row, "new"), num(row, "routed")), (0, 0));
    assert!(stored(&engine, &job.id).acquisition_url.is_none());
    assert_eq!(text(&status(&engine, 0), "successes"), "3");
}

#[test]
fn a_failed_commit_reports_failure_and_the_entries_are_observed_again() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let job = submit(&engine, movie("Fixture Movie", 7));
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, true).unwrap())),
        "ok"
    );
    feed.set(rss(&[
        item("Fixture.Movie.2024.1080p.BluRay", 2, 5),
        item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5),
    ]));
    let directory = state_dir(&dir);
    let indexed = directory.join("feeds.idx");
    // Commits write to files the index holds open; an inaccessible
    // directory fails the per-commit path checks instead.
    fs::set_permissions(&indexed, fs::Permissions::from_mode(0o000)).unwrap();
    let report = engine.feeds_poll(None, true);
    fs::set_permissions(&indexed, fs::Permissions::from_mode(0o700)).unwrap();
    let report = report.unwrap();
    let row = first(&report);
    assert_eq!(outcome(row), "storage_failed");
    assert_eq!(num(row, "routed"), 0);
    assert!(stored(&engine, &job.id).acquisition_url.is_none());
    // The path checks fail before the redo record is written, so nothing
    // was saved: the cursor did not advance. Reopen to observe again.
    drop(engine);
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    assert_eq!(text(&status(&engine, 0), "successes"), "1");
    let report = engine.feeds_poll(None, true).unwrap();
    let row = first(&report);
    assert_eq!(outcome(row), "ok");
    assert_eq!((num(row, "new"), num(row, "routed")), (1, 1));
    assert_eq!(stored(&engine, &job.id).acquisition_url, Some(magnet(2)));
    assert_eq!(num(&status(&engine, 0), "consecutive_failures"), 0);
}

#[test]
fn partial_source_and_item_failures_are_isolated() {
    let dir = Directory::new();
    let down = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    down.respond(503, "", "unavailable".into());
    let healthy = Feed::open(rss(&[
        item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5),
        "<item><link>magnet:?xt=urn:btih:ffffffffffffffffffffffffffffffffffffffff</link></item>"
            .into(),
    ]));
    let engine = open(
        &dir,
        vec![
            source("feed-a", &down, "rss"),
            source("feed-b", &healthy, "rss"),
        ],
    );
    let job = submit(&engine, movie("Fixture Movie", 7));
    let report = engine.feeds_poll(None, true).unwrap();
    let rows = report.get("sources").unwrap().as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(outcome(&rows[0]), "source_unavailable");
    assert_eq!(outcome(&rows[1]), "ok");
    assert_eq!(num(&rows[1], "skipped"), 1);
    assert_eq!(
        status(&engine, 0).get("baselined"),
        Some(&Value::Bool(false))
    );
    assert_eq!(
        status(&engine, 1).get("baselined"),
        Some(&Value::Bool(true))
    );

    // A source that recovers is baselined first, even with matching demand.
    down.set(rss(&[
        item("Fixture.Movie.2024.1080p.BluRay", 2, 5),
        item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5),
    ]));
    let report = engine.feeds_poll(Some("feed-a"), true).unwrap();
    assert_eq!(report.get("polled").and_then(Value::as_u64), Some(1));
    let row = first(&report);
    assert_eq!(outcome(row), "ok");
    assert_eq!(row.get("baseline"), Some(&Value::Bool(true)));
    assert!(stored(&engine, &job.id).acquisition_url.is_none());

    // A malformed document changes nothing.
    healthy.set("<rss><channel><item><title>truncated".into());
    let before = text(&status(&engine, 1), "successes");
    let report = engine.feeds_poll(Some("feed-b"), true).unwrap();
    assert_eq!(outcome(first(&report)), "parse_rejected");
    assert_eq!(text(&status(&engine, 1), "successes"), before);
    assert!(engine.feeds_poll(Some("missing"), true).is_err());
}

#[test]
fn a_rate_limited_source_rests_even_when_polling_is_forced() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    feed.respond(429, "Retry-After: 120\r\n", String::new());
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(outcome(first(&report)), "rate_limited");
    assert_eq!(feed.requests(), 1);
    let row = status(&engine, 0);
    assert!(num(&row, "cooldown_secs") > 60);
    assert!(num(&row, "next_poll_in_secs") > 100);
    assert_eq!(row.get("baselined"), Some(&Value::Bool(false)));

    feed.set(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(outcome(first(&report)), "rate_limited");
    assert_eq!(feed.requests(), 1);
    // The scheduled pass honors the delay without forcing.
    let report = engine.feeds_poll(None, false).unwrap();
    assert_eq!(report.get("polled").and_then(Value::as_u64), Some(0));
    assert_eq!(feed.requests(), 1);
}

#[test]
fn intervals_pausing_and_configuration_disable_polling_and_rebaseline() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let job = submit(&engine, movie("Fixture Movie", 7));
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, false).unwrap())),
        "ok"
    );
    let report = engine.feeds_poll(None, false).unwrap();
    assert_eq!(report.get("polled").and_then(Value::as_u64), Some(0));
    assert_eq!(report.get("not_due").and_then(Value::as_u64), Some(1));
    assert_eq!(feed.requests(), 1);
    let next = num(&status(&engine, 0), "next_poll_in_secs");
    assert!((50..=60).contains(&next), "next poll in {next}");

    let pause = reviewed(&engine, "feed-a", "pause");
    engine.indexer_control("feed-a", &pause).unwrap();
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(report.get("polled").and_then(Value::as_u64), Some(0));
    assert_eq!(feed.requests(), 1);
    let row = status(&engine, 0);
    assert_eq!(row.get("active"), Some(&Value::Bool(false)));
    assert_eq!(row.get("baselined"), Some(&Value::Bool(false)));
    assert_eq!(text(&row, "last_outcome"), "disabled");

    // What the source published while paused is not new on resumption.
    feed.set(rss(&[
        item("Fixture.Movie.2024.1080p.BluRay", 2, 5),
        item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5),
    ]));
    let enable = reviewed(&engine, "feed-a", "enable");
    engine.indexer_control("feed-a", &enable).unwrap();
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(first(&report).get("baseline"), Some(&Value::Bool(true)));
    assert!(stored(&engine, &job.id).acquisition_url.is_none());
    drop(engine);

    let mut disabled = source("feed-a", &feed, "rss");
    disabled.get_mut("watch").unwrap().insert("enabled", false);
    let engine = open(&dir, vec![disabled]);
    let requests = feed.requests();
    let row = status(&engine, 0);
    assert_eq!(row.get("watch_enabled"), Some(&Value::Bool(false)));
    assert_eq!(row.get("baselined"), Some(&Value::Bool(false)));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(report.get("polled").and_then(Value::as_u64), Some(0));
    assert!(engine.feeds_poll(Some("feed-a"), true).is_err());
    assert_eq!(feed.requests(), requests);
}

#[test]
fn watch_configuration_is_strict_and_routing_needs_downloads() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let build = |edit: &dyn Fn(&mut Value)| {
        let mut s = source("feed-a", &feed, "rss");
        edit(&mut s);
        config::from_json(&configuration(vec![s]), &dir.0)
    };
    assert!(build(&|_| {}).is_ok());
    assert!(build(&|s| s.insert("kind", "json")).is_ok());
    assert!(build(&|s| s.get_mut("watch").unwrap().insert("interval_secs", 59_u32)).is_err());
    assert!(
        build(&|s| s
            .get_mut("watch")
            .unwrap()
            .insert("interval_secs", 86_401_u32))
        .is_err()
    );
    assert!(build(&|s| s.get_mut("watch").unwrap().insert("extra", true)).is_err());
    assert!(build(&|s| s.get_mut("watch").unwrap().insert("enabled", "yes")).is_err());
    let mut v = configuration(vec![source("feed-a", &feed, "rss")]);
    v.get_mut("downloads").unwrap().insert("enabled", false);
    let engine = Engine::open_for_management(config::from_json(&v, &dir.0).unwrap()).unwrap();
    assert!(engine.feeds_poll(None, true).is_err());
    assert_eq!(feed.requests(), 0);
    let config = mynou::config::Config::clone(&engine.config());
    drop(engine);
    let preview = Engine::open_for_preview(config).unwrap();
    assert!(preview.feeds_poll(None, true).is_err());
}

#[test]
fn torznab_polls_the_latest_feed_with_its_seeders() {
    let dir = Directory::new();
    let entry = |title: &str, n: u64| {
        format!(
            "<item><title>{title}</title><link>{}</link><torznab:attr name=\"seeders\" value=\"4\"/></item>",
            magnet(n)
        )
    };
    let document = |items: String| {
        format!(
            "<?xml version=\"1.0\"?><rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\"><channel>{items}</channel></rss>"
        )
    };
    let feed = Feed::open(document(entry("Fixture.Movie.2024.1080p.WEB-DL", 1)));
    let engine = open(&dir, vec![source("feed-a", &feed, "torznab")]);
    let job = submit(&engine, movie("Fixture Movie", 7));
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, true).unwrap())),
        "ok"
    );
    assert!(
        feed.lines.lock().unwrap()[0].starts_with("GET /feed?t=search "),
        "{:?}",
        feed.lines.lock().unwrap()
    );
    feed.set(document(
        entry("Fixture.Movie.2024.2160p.WEB-DL", 2) + &entry("Fixture.Movie.2024.1080p.WEB-DL", 1),
    ));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(num(first(&report), "routed"), 1);
    assert_eq!(stored(&engine, &job.id).acquisition_url, Some(magnet(2)));
}

#[test]
fn json_polls_only_its_fixed_parameters_and_routes_new_mapped_entries() {
    let dir = Directory::new();
    let entry = |title: &str, n: u64| {
        format!(
            r#"{{"attributes":{{"name":"{title}","download_link":"{}","seeders":"6"}}}}"#,
            magnet(n)
        )
    };
    let document = |items: &[String]| format!(r#"{{"data":[{}]}}"#, items.join(","));
    let feed = Feed::open(document(&[entry("Fixture Movie 2024 1080p WEB-DL", 1)]));
    let mut s = source("feed-a", &feed, "json");
    s.insert(
        "mapping",
        json::parse(
            r#"{"results":"data","title":"attributes.name","url":"attributes.download_link","seeders":"attributes.seeders","params":{"query":"name","api_key":""},"fixed_params":{"perPage":"100","sortField":"created_at","sortDirection":"desc"}}"#,
        )
        .unwrap(),
    );
    let engine = open(&dir, vec![s]);
    let job = submit(&engine, movie("Fixture Movie", 7));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(outcome(first(&report)), "ok");
    assert_eq!(
        feed.lines.lock().unwrap()[0],
        "GET /feed?perPage=100&sortDirection=desc&sortField=created_at HTTP/1.1"
    );
    let feeds = engine.feeds().unwrap();
    assert_eq!(text(first(&feeds), "kind"), "json");
    feed.set(document(&[
        entry("Fixture Movie 2024 2160p WEB-DL", 2),
        r#"{"attributes":{"name":"Missing link"}}"#.into(),
        entry("Fixture Movie 2024 1080p WEB-DL", 1),
    ]));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(num(first(&report), "routed"), 1);
    assert_eq!(num(first(&report), "skipped"), 1);
    assert_eq!(stored(&engine, &job.id).acquisition_url, Some(magnet(2)));
    feed.set("{\"data\":".into());
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(outcome(first(&report)), "parse_rejected");
}

#[test]
fn leased_selected_and_unrelated_work_is_never_overridden() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let jobs: Vec<Job> = [
        ("Fixture Movie", 7),
        ("Second Movie", 8),
        ("Third Movie", 9),
    ]
    .into_iter()
    .map(|(title, id)| submit(&engine, movie(title, id)))
    .collect();
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, true).unwrap())),
        "ok"
    );
    // A worker already searches for one job and another path selected a second.
    let (leased, selected) = {
        let mut store = lock(&engine.store).unwrap();
        let leased = store.claim(store::now(), 60).unwrap().unwrap();
        let mut selected = jobs.iter().find(|job| job.id != leased.id).unwrap().clone();
        selected.acquisition_url = Some(magnet(77));
        selected.release = Some(RecordedRelease {
            source_id: None,
            size_bytes: None,
            title: "Selected.Release.2024.1080p.BluRay".into(),
            profile: "any".into(),
        });
        store.update(selected.clone()).unwrap();
        (leased, selected)
    };
    let free = jobs
        .iter()
        .find(|job| job.id != leased.id && job.id != selected.id)
        .unwrap();
    let entries: Vec<String> = jobs
        .iter()
        .enumerate()
        .map(|(n, job)| {
            item(
                &format!("{}.2024.1080p.BluRay", job.request.title.replace(' ', ".")),
                n as u64 + 2,
                5,
            )
        })
        .collect();
    feed.set(rss(&entries));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(num(first(&report), "new"), 3);
    assert_eq!(num(first(&report), "routed"), 1);
    assert!(stored(&engine, &leased.id).acquisition_url.is_none());
    assert_eq!(
        stored(&engine, &selected.id).acquisition_url,
        Some(magnet(77))
    );
    assert!(stored(&engine, &free.id).acquisition_url.is_some());
}

#[test]
fn a_search_never_waits_for_a_polling_source_and_both_finish() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    feed.hold.store(true, Ordering::Release);
    let poller = {
        let engine = engine.clone();
        thread::spawn(move || engine.feeds_poll(None, true).unwrap())
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.requests() == 0 {
        assert!(Instant::now() < deadline, "The poll never reached the feed");
        thread::sleep(Duration::from_millis(2));
    }
    // The source is busy: the search fails at once instead of queueing.
    assert!(integrations::search(&engine.config(), &movie("Fixture Movie", 7)).is_err());
    assert_eq!(feed.requests(), 1);
    feed.hold.store(false, Ordering::Release);
    let report = poller.join().unwrap();
    assert_eq!(outcome(first(&report)), "ok");
    assert_eq!(feed.requests(), 1);
}

#[test]
fn a_poll_that_finds_its_source_busy_skips_the_round_without_failing() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    feed.hold.store(true, Ordering::Release);
    let search = {
        let engine = engine.clone();
        thread::spawn(move || {
            let _ = integrations::search(&engine.config(), &movie("Fixture Movie", 7));
        })
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.requests() == 0 {
        assert!(Instant::now() < deadline, "No search reached the feed");
        thread::sleep(Duration::from_millis(2));
    }
    // The search holds the source: the poll skips this round.
    for _ in 0..3 {
        let report = engine.feeds_poll(None, true).unwrap();
        assert_eq!(outcome(first(&report)), "busy");
    }
    assert_eq!(feed.requests(), 1);
    let row = status(&engine, 0);
    assert_eq!(text(&row, "last_outcome"), "busy");
    assert_eq!(text(&row, "failures"), "0");
    assert_eq!(num(&row, "consecutive_failures"), 0);
    assert!(num(&row, "next_poll_in_secs") <= 10);
    feed.respond(503, "", "unavailable".into());
    feed.hold.store(false, Ordering::Release);
    search.join().unwrap();
    // The busy rounds built no backoff: a real failure next is the first one.
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(outcome(first(&report)), "source_unavailable");
    let row = status(&engine, 0);
    assert_eq!(num(&row, "consecutive_failures"), 1);
    assert!(num(&row, "next_poll_in_secs") <= 30);
    feed.set(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, true).unwrap())),
        "ok"
    );
}

#[test]
fn irc_and_feed_share_one_selection_and_the_later_path_cannot_replace_it() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let mut v = transfer_support::configuration();
    let mut settings = irc_support::settings("irc://127.0.0.1:1");
    let Value::Array(sources) = settings.get_mut("sources").unwrap() else {
        panic!()
    };
    sources[0].insert("magnet_template", "magnet:?xt={xt}&x.pe=127.0.0.1:1");
    let Value::Array(rules) = settings.get_mut("rules").unwrap() else {
        panic!()
    };
    rules[0].insert("action", "grab");
    v.insert("irc", settings);
    v.insert(
        "indexers",
        Value::Array(vec![source("feed-a", &feed, "rss")]),
    );
    let engine = Engine::open(config::from_json(&v, &dir.0).unwrap()).unwrap();
    let admitted = submit(&engine, irc_routing_support::request(7));
    irc_routing_support::receive(&engine, &"1".repeat(40), 7);
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, true).unwrap())),
        "ok"
    );
    feed.set(rss(&[
        item("Fixture.Movie.2024.1080p.BluRay", 2, 5),
        item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5),
    ]));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(num(first(&report), "routed"), 1);
    let routed = stored(&engine, &admitted.id);
    assert_eq!(routed.acquisition_url, Some(magnet(2)));
    assert!(routed.irc_origin.is_none());
    let irc = engine.irc_route_pending().unwrap();
    assert_eq!(irc.get("routed"), Some(&Value::Bool(false)));
    assert_eq!(
        irc.get("outcome").and_then(Value::as_str),
        Some("waiting_for_admitted_job")
    );
    assert_eq!(stored(&engine, &admitted.id), routed);
}

#[test]
fn monitored_owned_media_takes_a_strictly_better_new_entry_once() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let mut v =
        library_support::configuration(None, r#"{"resolutions":[1080,720],"languages":["en"]}"#);
    v.insert(
        "monitoring",
        json::parse(r#"{"enabled":true,"interval_secs":3600,"max_checks":8}"#).unwrap(),
    );
    v.get_mut("downloads").unwrap().insert("enabled", true);
    v.insert(
        "indexers",
        Value::Array(vec![source("feed-a", &feed, "rss")]),
    );
    let engine = Engine::open_for_management(config::from_json(&v, &dir.0).unwrap()).unwrap();
    let original = library_support::local_import(&engine, &dir.0, "Fixture Movie");
    let original = engine
        .set_baseline(&original.id, "Fixture.Movie.2024.720p.WEB-DL.EN")
        .unwrap();
    assert_eq!(
        outcome(first(&engine.feeds_poll(None, true).unwrap())),
        "ok"
    );
    feed.set(rss(&[
        item("Fixture.Movie.2024.1080p.WEB-DL.EN", 2, 5),
        item("Fixture.Movie.2024.720p.WEB-DL.EN", 3, 5),
        item("Fixture.Movie.2024.480p.WEB-DL.EN", 4, 5),
    ]));
    let report = engine.feeds_poll(None, true).unwrap();
    let row = first(&report);
    assert_eq!((num(row, "new"), num(row, "routed")), (3, 0));
    assert_eq!(num(row, "upgrades_queued"), 1);
    let children: Vec<_> = lock(&engine.store)
        .unwrap()
        .list()
        .unwrap()
        .into_iter()
        .filter(|job| job.upgrade_parent.as_deref() == Some(original.id.as_str()))
        .collect();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].request.source_url, Some(magnet(2)));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(num(first(&report), "upgrades_queued"), 0);
}

/// A film another program put in the library, adopted with the release it
/// came from.
fn adopted_film(engine: &Engine, dir: &Directory, release_title: &str) -> Job {
    let folder = dir.0.join("library/movies/Fixture Movie (2024)");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("Fixture Movie (2024).mp4");
    fs::write(&path, include_bytes!("fixtures/demo.mp4")).unwrap();
    let adoption = mynou::library::Adoption {
        request: movie("Fixture Movie", 42),
        path: path.to_str().unwrap().into(),
        release_title: release_title.into(),
        monitored: true,
    };
    let report = engine.adopt(&[adoption], true).unwrap();
    let entry = &report.get("entries").unwrap().as_array().unwrap()[0];
    assert_eq!(text(entry, "action"), "adopted");
    stored(engine, &text(entry, "job_id"))
}

#[test]
fn an_adopted_file_takes_only_a_better_quality_from_a_feed() {
    // The profile no longer accepts 2160p; a 1080p release is still no
    // better than an adopted 2160p file.
    for (adopted, upgrades) in [
        ("Fixture.Movie.2024.720p.WEB-DL.EN", 1),
        ("Fixture.Movie.2024.2160p.WEB-DL.EN", 0),
    ] {
        let dir = Directory::new();
        let feed = Feed::open(rss(&[]));
        let mut v = library_support::configuration(
            None,
            r#"{"resolutions":[1080,720],"languages":["en"]}"#,
        );
        // Only feeds bring better versions: no title is searched for.
        v.insert(
            "monitoring",
            json::parse(r#"{"enabled":true,"search":false}"#).unwrap(),
        );
        v.get_mut("downloads").unwrap().insert("enabled", true);
        v.insert(
            "indexers",
            Value::Array(vec![source("feed-a", &feed, "rss")]),
        );
        let engine = Engine::open_for_management(config::from_json(&v, &dir.0).unwrap()).unwrap();
        let original = adopted_film(&engine, &dir, adopted);
        assert_eq!(
            outcome(first(&engine.feeds_poll(None, true).unwrap())),
            "ok"
        );
        feed.set(rss(&[
            item("Fixture.Movie.2024.1080p.WEB-DL.EN", 2, 5),
            item("Fixture.Movie.2024.480p.WEB-DL.EN", 3, 5),
            item("Another.Movie.2024.1080p.WEB-DL.EN", 4, 5),
        ]));
        let report = engine.feeds_poll(None, true).unwrap();
        assert_eq!(
            num(first(&report), "upgrades_queued"),
            upgrades,
            "{adopted}"
        );
        let children: Vec<_> = lock(&engine.store)
            .unwrap()
            .list()
            .unwrap()
            .into_iter()
            .filter(|job| job.upgrade_parent.as_deref() == Some(original.id.as_str()))
            .collect();
        assert_eq!(children.len() as u64, upgrades);
        if let Some(child) = children.first() {
            assert_eq!(child.request.source_url, Some(magnet(2)));
            assert!(child.request.source_path.is_none());
        }
        // The adopted file stays current until a better one is in place.
        assert_eq!(
            fs::read(&original.imports[0]).unwrap(),
            include_bytes!("fixtures/demo.mp4")
        );
    }
}

#[test]
fn protected_status_exposes_only_redacted_freshness() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[item("Fixture.Movie.2024.1080p.WEB-DL", 1, 5)]));
    let mut v = configuration(vec![source("feed-a", &feed, "rss")]);
    v.get_mut("downloads").unwrap().insert("enabled", false);
    let server = Server::open(config::from_json(&v, &dir.0).unwrap());
    let reply = server.call(
        "GET",
        "/api/feeds",
        &[("Authorization", &format!("Bearer {TOKEN}"))],
        "",
    );
    assert_eq!(reply.status, 200);
    let report = json::parse(&reply.body).unwrap();
    no_private(&report);
    assert_eq!(report.get("routing_enabled"), Some(&Value::Bool(false)));
    let row = &report.get("sources").unwrap().as_array().unwrap()[0];
    assert_eq!(row.get("watch_enabled"), Some(&Value::Bool(true)));
    assert_eq!(text(row, "successes"), "0");
    let retained = server.call(
        "GET",
        "/api/feeds/retained?limit=1",
        &[("Authorization", &format!("Bearer {TOKEN}"))],
        "",
    );
    assert_eq!(retained.status, 200);
    let retained = json::parse(&retained.body).unwrap();
    no_private(&retained);
    assert_eq!(text(&retained, "total"), "1");
    assert_eq!(retained.get("next"), Some(&Value::Null));
    assert_eq!(feed.requests(), 0);
}

#[test]
fn captured_transient_entries_route_past_action_budget_after_restart_without_repolling() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let sources = || vec![source("feed-a", &feed, "rss")];
    let engine = open(&dir, sources());
    let jobs: Vec<_> = (1..=65)
        .map(|n| submit(&engine, movie(&format!("Fixture Movie {n}"), n)))
        .collect();
    engine.feeds_poll(None, true).unwrap();
    feed.set(rss(&(1..=65)
        .map(|n| item(&format!("Fixture.Movie.{n}.2024.1080p.WEB-DL"), 100 + n, 5))
        .collect::<Vec<_>>()));
    let first_pass = engine.feeds_poll(None, true).unwrap();
    assert!(num(first(&first_pass), "routed") <= 32);
    assert!(num(first(&first_pass), "routing_examined") <= 200);
    assert_eq!(feed.requests(), 2);
    assert!(
        jobs.iter()
            .filter(|job| stored(&engine, &job.id).acquisition_url.is_some())
            .count()
            <= 32
    );
    feed.set(rss(&[]));
    drop(engine);
    let engine = open(&dir, sources());
    for _ in 0..8 {
        if jobs
            .iter()
            .all(|job| stored(&engine, &job.id).acquisition_url.is_some())
        {
            break;
        }
        let pass = engine.feeds_poll(None, true).unwrap();
        assert!(num(first(&pass), "routed") <= 32);
        assert!(num(first(&pass), "routing_examined") <= 200);
        assert_eq!(
            feed.requests(),
            2,
            "pending generation must backpressure source polling"
        );
        no_private(&pass);
    }
    for (n, job) in (1..=65).zip(&jobs) {
        assert_eq!(
            stored(&engine, &job.id).acquisition_url,
            Some(magnet(100 + n))
        );
    }
    assert_eq!(lock(&engine.store).unwrap().counts().unwrap().jobs, 65);
    no_private(&engine.feeds().unwrap());
}

fn announce(feed: &Feed, base: u64) {
    feed.set(rss(&(1..=65)
        .map(|n| item(&format!("Fixture.Movie.{n}.2024.1080p.WEB-DL"), base + n, 5))
        .collect::<Vec<_>>()));
}
fn selected(engine: &Engine, jobs: &[Job]) -> usize {
    jobs.iter()
        .filter(|job| stored(engine, &job.id).acquisition_url.is_some())
        .count()
}

#[test]
fn pausing_or_disabling_a_source_cancels_captured_work_without_replay() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let jobs: Vec<_> = (1..=65)
        .map(|n| submit(&engine, movie(&format!("Fixture Movie {n}"), n)))
        .collect();
    engine.feeds_poll(None, true).unwrap();
    announce(&feed, 100);
    engine.feeds_poll(None, true).unwrap();
    let row = status(&engine, 0);
    assert_eq!(row.get("routing_pending"), Some(&Value::Bool(true)));
    assert_eq!(num(&row, "captured_entries"), 65);
    assert_eq!(text(&row, "routing_phase"), "jobs");
    let before = selected(&engine, &jobs);
    assert!((1..=32).contains(&before), "first pass selected {before}");

    let pause = reviewed(&engine, "feed-a", "pause");
    engine.indexer_control("feed-a", &pause).unwrap();
    let row = status(&engine, 0);
    assert_eq!(row.get("routing_pending"), Some(&Value::Bool(false)));
    assert_eq!(num(&row, "captured_entries"), 0);
    assert_eq!(row.get("baselined"), Some(&Value::Bool(false)));
    let report = engine.feeds().unwrap();
    assert_eq!(text(&report, "pending_generations"), "0");
    assert_eq!(text(&report, "captured_entries"), "0");
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(report.get("polled").and_then(Value::as_u64), Some(0));
    assert_eq!(selected(&engine, &jobs), before);

    // Resuming baselines the source again: the cancelled candidates never replay.
    let enable = reviewed(&engine, "feed-a", "enable");
    engine.indexer_control("feed-a", &enable).unwrap();
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(first(&report).get("baseline"), Some(&Value::Bool(true)));
    assert_eq!(selected(&engine, &jobs), before);
    assert_eq!(
        status(&engine, 0).get("routing_pending"),
        Some(&Value::Bool(false))
    );

    // A generation left pending at shutdown is cancelled when watching is disabled.
    announce(&feed, 300);
    engine.feeds_poll(None, true).unwrap();
    assert_eq!(
        status(&engine, 0).get("routing_pending"),
        Some(&Value::Bool(true))
    );
    let before = selected(&engine, &jobs);
    assert!(before < jobs.len());
    drop(engine);
    let mut disabled = source("feed-a", &feed, "rss");
    disabled.get_mut("watch").unwrap().insert("enabled", false);
    let engine = open(&dir, vec![disabled]);
    let row = status(&engine, 0);
    assert_eq!(row.get("routing_pending"), Some(&Value::Bool(false)));
    assert_eq!(row.get("baselined"), Some(&Value::Bool(false)));
    assert_eq!(text(&engine.feeds().unwrap(), "pending_generations"), "0");
    assert_eq!(selected(&engine, &jobs), before);
    no_private(&engine.feeds().unwrap());
}

#[test]
fn replay_never_selects_for_demand_cancelled_after_capture() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let jobs: Vec<_> = (1..=65)
        .map(|n| submit(&engine, movie(&format!("Fixture Movie {n}"), n)))
        .collect();
    engine.feeds_poll(None, true).unwrap();
    announce(&feed, 100);
    engine.feeds_poll(None, true).unwrap();
    assert_eq!(
        status(&engine, 0).get("routing_pending"),
        Some(&Value::Bool(true))
    );
    let cancelled = jobs
        .iter()
        .find(|job| stored(&engine, &job.id).acquisition_url.is_none())
        .unwrap();
    engine.cancel(&cancelled.id).unwrap();
    feed.set(rss(&[]));
    for _ in 0..8 {
        if status(&engine, 0).get("routing_pending") == Some(&Value::Bool(false)) {
            break;
        }
        engine.feeds_poll(None, true).unwrap();
    }
    assert_eq!(
        status(&engine, 0).get("routing_pending"),
        Some(&Value::Bool(false))
    );
    assert_eq!(feed.requests(), 2);
    let current = stored(&engine, &cancelled.id);
    assert_eq!(current.state, "cancelled");
    assert!(current.acquisition_url.is_none() && current.release.is_none());
    assert_eq!(selected(&engine, &jobs), 64);
}

#[test]
fn an_entry_outside_the_capture_bounds_is_skipped_without_blocking_its_window() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let job = submit(&engine, movie("Fixture Movie", 7));
    engine.feeds_poll(None, true).unwrap();
    // A wrapped title keeps an interior line break and tab after trimming.
    feed.set(rss(&[
        item("Fixture.Movie.2024\n\t2160p.WEB-DL", 2, 9),
        item("Fixture.Movie.2024.1080p.WEB-DL", 3, 5),
    ]));
    for _ in 0..2 {
        let report = engine.feeds_poll(None, true).unwrap();
        let row = first(&report);
        assert_eq!(outcome(row), "ok");
        assert_eq!(num(row, "skipped"), 1);
        assert_eq!(row.get("routing_pending"), Some(&Value::Bool(false)));
        no_private(&report);
    }
    assert_eq!(stored(&engine, &job.id).acquisition_url, Some(magnet(3)));
    assert_eq!(text(&engine.feeds().unwrap(), "pending_generations"), "0");
}

#[test]
fn feed_backlog_uses_source_schedule_and_durable_successful_automatic_passes() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    feed.respond(503, "", String::new());
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    engine.feeds_poll(None, false).unwrap();
    assert_eq!(
        engine
            .status()
            .unwrap()
            .get("inventory")
            .unwrap()
            .get("feeds")
            .unwrap()
            .get("last_completed_pass_at"),
        Some(&Value::Null)
    );
    drop(engine);
    feed.set(rss(&[]));
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let backlog = || {
        engine
            .status()
            .unwrap()
            .get("inventory")
            .unwrap()
            .get("feeds")
            .unwrap()
            .clone()
    };
    let initial = backlog();
    assert_eq!(initial.get("due"), Some(&Value::from("1")));
    assert_eq!(initial.get("last_completed_pass_at"), Some(&Value::Null));
    engine.feeds_poll(None, false).unwrap();
    let value = backlog();
    assert_eq!(value.get("due"), Some(&Value::from("0")));
    assert_eq!(value.get("oldest_due_at"), Some(&Value::Null));
    assert!(
        value
            .get("last_completed_pass_at")
            .unwrap()
            .as_str()
            .is_some()
    );
    let last = value.get("last_completed_pass_at").cloned();
    // A manual failure cannot refresh the durable successful-pass checkpoint.
    feed.reply.lock().unwrap().status = 503;
    engine.feeds_poll(None, true).unwrap();
    assert_eq!(backlog().get("last_completed_pass_at").cloned(), last);
    drop(engine);
    let engine = open(&dir, vec![source("feed-a", &feed, "rss")]);
    let value = engine
        .status()
        .unwrap()
        .get("inventory")
        .unwrap()
        .get("feeds")
        .unwrap()
        .clone();
    assert_eq!(
        value.get("due"),
        Some(&Value::from("1")),
        "restart resets the volatile polling schedule"
    );
    assert_eq!(value.get("last_completed_pass_at").cloned(), last);
}

#[test]
fn cutoff_feed_search_keeps_same_group_revisions_ahead_of_excluded_qualities() {
    let dir = Directory::new();
    let feed = Feed::open(rss(&[]));
    let mut v = library_support::configuration(
        None,
        r#"{"resolutions":[2160,1080,720],"cutoff_resolution":1080,"languages":["en"]}"#,
    );
    v.insert(
        "monitoring",
        json::parse(r#"{"enabled":true,"interval_secs":3600,"max_checks":8}"#).unwrap(),
    );
    v.get_mut("downloads").unwrap().insert("enabled", true);
    v.insert(
        "indexers",
        Value::Array(vec![source("feed-a", &feed, "rss")]),
    );
    let engine = Engine::open_for_management(config::from_json(&v, &dir.0).unwrap()).unwrap();
    let original = library_support::local_import(&engine, &dir.0, "Fixture Movie");
    let original = engine
        .set_baseline(&original.id, "Fixture.Movie.2024.1080p.WEB-DL.EN-GROUP")
        .unwrap();
    engine.feeds_poll(None, true).unwrap();
    feed.set(rss(&[
        item("Fixture.Movie.2024.2160p.WEB-DL.EN-OTHER", 2, 100),
        item("Fixture.Movie.2024.1080p.WEB-DL.EN.REPACK-GROUP", 3, 1),
    ]));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(num(first(&report), "upgrades_queued"), 1);
    let children: Vec<_> = lock(&engine.store)
        .unwrap()
        .list()
        .unwrap()
        .into_iter()
        .filter(|job| job.upgrade_parent.as_deref() == Some(original.id.as_str()))
        .collect();
    assert_eq!(children.len(), 1);
    assert!(
        children[0]
            .release
            .as_ref()
            .unwrap()
            .title
            .contains("REPACK-GROUP")
    );
}
