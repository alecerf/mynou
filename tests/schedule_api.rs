//! What `GET /api/schedule` says of the background work: each task in a
//! fixed order, with its interval, last and next run in Unix seconds, and the
//! indexers of the feed watch one by one. A loopback API, a loopback feed
//! and a closed loopback port only.
use crate::api_support::Server;
use crate::library_support::Directory;

use mynou::{
    config,
    json::{self, Value},
};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const IDS: [&str; 12] = [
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
];
const STATES: [&str; 7] = [
    "scheduled",
    "running",
    "continuous",
    "idle",
    "off",
    "waiting",
    "backoff",
];

/// A feed that answers every request with the same empty channel.
struct Feed {
    url: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Feed {
    fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/feed", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            let body = "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>schedule</title></channel></rss>";
            while !stopped.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            url,
            stop,
            thread: Some(thread),
        }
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

/// An RSS indexer whose feed is watched every `every` seconds.
fn indexer(id: &str, url: &str, every: u32) -> Value {
    let mut source = Value::object();
    source.insert("id", id);
    source.insert("name", format!("Schedule {id}"));
    source.insert("kind", "rss");
    source.insert("url", url);
    source.insert("api_key_env", "MYNOU_ABSENT_SCHEDULE_FIXTURE_KEY");
    let mut watch = Value::object();
    watch.insert("enabled", true);
    watch.insert("interval_secs", every);
    source.insert("watch", watch);
    source
}

fn settings(directory: &Directory, indexers: Vec<Value>) -> config::Config {
    let mut value = config::default_json();
    value.insert("listen", "127.0.0.1:0");
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("listen_port", 0_u32);
    downloads.insert("seed", false);
    downloads.insert("dht", false);
    downloads.insert("pex", false);
    value.insert("indexers", Value::Array(indexers));
    config::from_json(&value, &directory.0).unwrap()
}

fn schedule(server: &Server) -> Value {
    let reply = server.call("GET", "/api/schedule", &[], "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.no_secrets();
    for private in ["127.0.0.1", "http://", "MYNOU_ABSENT"] {
        assert!(
            !reply.body.contains(private),
            "The schedule exposed {private}"
        );
    }
    json::parse(&reply.body).unwrap()
}

fn tasks(schedule: &Value) -> &[Value] {
    schedule.get("tasks").and_then(Value::as_array).unwrap()
}

fn task<'a>(schedule: &'a Value, id: &str) -> &'a Value {
    tasks(schedule)
        .iter()
        .find(|task| task.get("id") == Some(&Value::from(id)))
        .unwrap_or_else(|| panic!("no task {id}"))
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

fn seconds(value: &Value, field: &str) -> Option<u64> {
    value.get(field).and_then(Value::as_u64)
}

/// Each field is there, a time or null, a text or null.
fn well_formed(task: &Value, name: &str) {
    let object = task.as_object().unwrap();
    assert!(text(task, "id").is_some(), "{task:?}");
    assert!(text(task, name).is_some(), "{task:?}");
    for field in ["interval_secs", "last_run_at", "next_run_at"] {
        let value = object
            .get(field)
            .unwrap_or_else(|| panic!("{field} in {task:?}"));
        assert!(
            *value == Value::Null || value.as_u64().is_some(),
            "{field} in {task:?}"
        );
    }
    for field in ["last_outcome", "reason"] {
        let value = object
            .get(field)
            .unwrap_or_else(|| panic!("{field} in {task:?}"));
        assert!(
            *value == Value::Null || value.as_str().is_some(),
            "{field} in {task:?}"
        );
    }
    let state = text(task, "state").unwrap();
    assert!(STATES.contains(&state), "{state}");
    if matches!(state, "off" | "waiting") {
        assert!(text(task, "reason").is_some(), "{task:?}");
    }
}

#[test]
fn the_schedule_lists_every_task_and_each_watched_feed() {
    let directory = Directory::new();
    let feed = Feed::open();
    // A port nothing listens on: its polls fail and back off.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let refused = format!("http://{}/feed", closed.local_addr().unwrap());
    drop(closed);
    let server = Server::open(settings(
        &directory,
        vec![
            indexer("feed-ok", &feed.url, 600),
            indexer("feed-down", &refused, 900),
        ],
    ));

    // Without workers, every task says that they do not run.
    let idle = schedule(&server);
    let ids: Vec<_> = tasks(&idle)
        .iter()
        .filter_map(|task| text(task, "id"))
        .collect();
    assert_eq!(ids, IDS);
    for task in tasks(&idle) {
        well_formed(task, "label");
        assert_eq!(text(task, "state"), Some("off"), "{task:?}");
    }

    let workers = server.engine.start();
    let deadline = Instant::now() + Duration::from_secs(20);
    let current = loop {
        let current = schedule(&server);
        let feeds = task(&current, "feeds");
        let sources = feeds.get("sources").and_then(Value::as_array);
        let polled = sources.is_some_and(|sources| {
            sources.len() == 2 && sources.iter().all(|s| seconds(s, "last_run_at").is_some())
        });
        if polled && text(feeds, "state") != Some("running") {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "the feeds were not polled: {feeds:?}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let now = seconds(&current, "now").unwrap();
    let ids: Vec<_> = tasks(&current)
        .iter()
        .filter_map(|task| text(task, "id"))
        .collect();
    assert_eq!(ids, IDS);
    for task in tasks(&current) {
        well_formed(task, "label");
    }

    // The feed watch runs when its first indexer does, as often as the most
    // frequent one, and lists each with its own times.
    let feeds = task(&current, "feeds");
    assert_eq!(text(feeds, "label"), Some("Indexer feeds"));
    assert_eq!(text(feeds, "state"), Some("scheduled"));
    assert_eq!(seconds(feeds, "interval_secs"), Some(600));
    let sources = feeds.get("sources").and_then(Value::as_array).unwrap();
    for source in sources {
        well_formed(source, "name");
    }
    let by_id = |id: &str| {
        sources
            .iter()
            .find(|source| text(source, "id") == Some(id))
            .unwrap()
    };
    let ok = by_id("feed-ok");
    assert_eq!(text(ok, "name"), Some("Schedule feed-ok"));
    assert_eq!(text(ok, "state"), Some("scheduled"));
    assert_eq!(text(ok, "last_outcome"), Some("ok"));
    assert_eq!(seconds(ok, "interval_secs"), Some(600));
    // The next poll counts from the end of the last one, which a loaded
    // machine may finish a second or more after it started.
    let last = seconds(ok, "last_run_at").unwrap();
    let next = seconds(ok, "next_run_at").unwrap();
    assert!((last + 600..=last + 605).contains(&next), "{last} {next}");
    // The other one failed: it tries again within its first backoff.
    let down = by_id("feed-down");
    assert_eq!(text(down, "state"), Some("backoff"));
    assert_ne!(text(down, "last_outcome"), Some("ok"));
    assert!(text(down, "reason").is_some_and(|reason| reason.contains("in a row")));
    let retry = seconds(down, "next_run_at").unwrap();
    let failed = seconds(down, "last_run_at").unwrap();
    assert!(
        (failed + 1..=failed + 31).contains(&retry),
        "{failed} {retry}"
    );
    assert_eq!(seconds(feeds, "next_run_at"), Some(retry.min(next)));

    // Always-on work has no next time; work that is off says why.
    let requests = task(&current, "requests");
    assert!(matches!(
        text(requests, "state"),
        Some("continuous" | "waiting")
    ));
    assert_eq!(requests.get("next_run_at"), Some(&Value::Null));
    for id in [
        "cross_seed",
        "cross_seed_scan",
        "library",
        "series",
        "watchlists",
    ] {
        let task = task(&current, id);
        assert_eq!(text(task, "state"), Some("off"), "{task:?}");
    }
    let wanted = task(&current, "wanted");
    assert_eq!(seconds(wanted, "interval_secs"), Some(21_600));
    assert!(now.abs_diff(mynou::store::now()) <= 30);

    // Only reading is allowed.
    let refused = server.call("POST", "/api/schedule", &[], "{}");
    assert_ne!(refused.status, 200);
    drop(workers);
    drop(feed);
}
