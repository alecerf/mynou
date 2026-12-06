//! IRC announcements that name a release and link to it join the feed watch of
//! an indexer. A loopback feed and synthetic lines only: no tracker is contacted.
use crate::irc_support::SENDER;
use crate::library_support::Directory;

use mynou::{
    config,
    engine::{Engine, lock, public_job},
    irc::protocol::{Event, Message, Protocol},
    json::{self, Value},
    store::{Job, Request},
};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// A made-up announcement format: no tracker writes exactly this.
const PATTERN: &str = concat!(
    "New in {category}: {title} ({size}, {freeleech}% off){*}",
    " https://tracker.example/details/{id}"
);
const DOWNLOAD: &str = "http://127.0.0.1:9/download/{id}?key={key}";
/// What `.cargo/config.toml` sets `MYNOU_TEST_SECRET_A` to for tests.
const KEY: &str = "mynou-test-secret-a";

/// Serves one RSS channel with one unrelated item to every request.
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
        let done = stop.clone();
        let thread = thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let timeout = Some(Duration::from_secs(3));
                stream.set_read_timeout(timeout).unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let body = format!(
                    "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>fixture</title><item><title>Other.Movie.2020.1080p.WEB-DL</title><guid>fixture-guid-1</guid><enclosure url=\"magnet:?xt=urn:btih:{}\" length=\"1\" type=\"application/x-bittorrent\"/><seeders>5</seeders></item></channel></rss>",
                    "1".repeat(40)
                );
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

fn release(categories: &[&str]) -> Value {
    let mut f = Value::object();
    f.insert("type", "release");
    f.insert("indexer", "tracker");
    f.insert("pattern", PATTERN);
    f.insert("download_url", DOWNLOAD);
    let mut secrets = Value::object();
    secrets.insert("key_env", "MYNOU_TEST_SECRET_A");
    f.insert("secrets", secrets);
    if !categories.is_empty() {
        let list = categories.iter().map(|c| Value::from(*c)).collect();
        f.insert("categories", Value::Array(list));
    }
    f
}
fn irc_source(format: Value) -> Value {
    let mut source = Value::object();
    source.insert("id", "local");
    source.insert("url", "irc://127.0.0.1:1");
    source.insert("enabled", true);
    source.insert("channel", "#announces");
    source.insert("sender", SENDER);
    source.insert("announcement_format", format);
    source
}
fn configuration(feed: &Feed, format: Value) -> Value {
    let mut v = config::default_json();
    v.insert(
        "selection",
        mynou::selection::SelectionConfig::default().to_json(),
    );
    v.insert("listen", "127.0.0.1:0");
    let mut indexer = Value::object();
    indexer.insert("id", "tracker");
    indexer.insert("name", "tracker");
    indexer.insert("kind", "rss");
    indexer.insert("url", feed.url.clone());
    indexer.insert("api_key_env", "MYNOU_ABSENT_FEED_FIXTURE_KEY_438");
    let mut watch = Value::object();
    watch.insert("enabled", true);
    watch.insert("interval_secs", 3_600_u32);
    indexer.insert("watch", watch);
    v.insert("indexers", Value::Array(vec![indexer]));
    let mut irc = Value::object();
    irc.insert("sources", Value::Array(vec![irc_source(format)]));
    v.insert("irc", irc);
    v
}
fn open(dir: &Directory, value: &Value) -> Arc<Engine> {
    Engine::open_for_management(config::from_json(value, &dir.0).unwrap()).unwrap()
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
fn submit(engine: &Engine, request: Request) -> Job {
    engine
        .submit(request)
        .map_err(|_| ())
        .expect("The fixture request was rejected")
        .remove(0)
}
fn stored(engine: &Engine, id: &str) -> Job {
    lock(&engine.store).unwrap().get(id).unwrap().unwrap()
}
fn line(category: &str, title: &str, id: u64) -> String {
    format!(
        "New in {category}: {title} (4.36 GiB, 0% off) shared by someone https://tracker.example/details/{id}"
    )
}
fn announce(engine: &Engine, text: &str) -> String {
    let report = engine
        .irc_receive_text("local", SENDER, "#announces", text)
        .unwrap()
        .unwrap();
    let outcome = report.get("outcome").and_then(Value::as_str);
    outcome.unwrap().to_owned()
}
fn first(report: &Value) -> &Value {
    &report.get("sources").unwrap().as_array().unwrap()[0]
}
fn num(row: &Value, key: &str) -> u64 {
    row.get(key).unwrap().as_u64().unwrap()
}
fn flag(v: &Value, key: &str) -> bool {
    v.get(key).unwrap().as_bool().unwrap()
}
fn private(v: &Value) {
    let text = json::stringify(v);
    assert!(!text.contains(KEY), "A report exposed the download secret");
    for part in ["127.0.0.1:9", "/download/"] {
        assert!(!text.contains(part), "A report exposed {part}");
    }
}

#[test]
fn an_announced_release_routes_like_an_entry_of_the_indexer_feed() {
    let dir = Directory::new();
    let feed = Feed::open();
    let value = configuration(&feed, release(&["Films", "Series"]));
    let engine = open(&dir, &value);
    let job = submit(&engine, movie("Fixture Movie", 7));
    let report = engine.feeds_poll(None, true).unwrap();
    assert_eq!(first(&report).get("baseline"), Some(&Value::Bool(true)));

    let title = "Fixture.Movie.2024.1080p.WEB-DL";
    assert_eq!(announce(&engine, &line("Games", title, 40)), "ignored");
    assert_eq!(announce(&engine, "Welcome to the channel"), "unmatched");
    assert_eq!(announce(&engine, &line("films", title, 41)), "queued");
    assert_eq!(announce(&engine, &line("Films", title, 41)), "duplicate");
    let waiting = engine.feeds().unwrap();
    assert_eq!(num(first(&waiting), "announced_waiting"), 1);

    // The feed itself is not due: only the announcement routes.
    let report = engine.feeds_poll(None, false).unwrap();
    let row = first(&report);
    assert_eq!(row.get("announced"), Some(&Value::Bool(true)));
    assert_eq!((num(row, "new"), num(row, "routed")), (1, 1));
    let routed = stored(&engine, &job.id);
    let url = format!("http://127.0.0.1:9/download/41?key={KEY}");
    assert_eq!(routed.acquisition_url.as_deref(), Some(url.as_str()));
    let recorded = routed.release.clone().unwrap();
    assert_eq!(recorded.source_id.as_deref(), Some("tracker"));
    assert_eq!(recorded.title, title);
    assert_eq!(recorded.size_bytes, Some(4_681_514_353));

    // Heard again, the release is already in the indexer's window.
    assert_eq!(announce(&engine, &line("Films", title, 41)), "queued");
    let report = engine.feeds_poll(None, false).unwrap();
    let row = first(&report);
    assert_eq!((num(row, "new"), num(row, "duplicates")), (0, 1));
    assert_eq!(stored(&engine, &job.id), routed);
    let feeds = engine.feeds().unwrap();
    assert_eq!(first(&feeds).get("announced"), Some(&Value::from("2")));
    assert_eq!(num(first(&feeds), "announced_waiting"), 0);
    private(&feeds);
    private(&report);
    private(&public_job(&routed));
    let sources = engine.irc_sources().unwrap();
    private(&sources);
    let listed = &sources.get("sources").unwrap().as_array().unwrap()[0];
    let format = listed.get("announcement_format").and_then(Value::as_str);
    assert_eq!(format, Some("release"));
    assert_eq!(listed.get("indexer"), Some(&Value::from("tracker")));
}

#[test]
fn nothing_is_queued_while_downloads_are_off_and_previews_hide_the_link() {
    let dir = Directory::new();
    let feed = Feed::open();
    let mut value = configuration(&feed, release(&["Films"]));
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("enabled", false);
    let engine = open(&dir, &value);
    let text = line("Films", "Fixture.Movie.2024.1080p.WEB-DL", 41);
    assert_eq!(announce(&engine, &text), "ignored");
    let feeds = engine.feeds().unwrap();
    assert_eq!(first(&feeds).get("announced"), Some(&Value::from("0")));
    assert!(engine.feeds_poll(None, true).is_err());

    let bold = format!("\u{2}{text}");
    let preview = engine.irc_preview_text("local", &bold).unwrap();
    private(&preview);
    let found = preview.get("release").unwrap();
    assert_eq!(
        found.get("title"),
        Some(&Value::from("Fixture.Movie.2024.1080p.WEB-DL"))
    );
    assert_eq!(found.get("size_bytes"), Some(&Value::from("4681514353")));
    assert_eq!(found.get("freeleech"), Some(&Value::Bool(false)));
    assert!(flag(&preview, "category_followed"));
    assert!(flag(&preview, "download_link_ready"));
    assert!(engine.irc_preview_text("local", "Welcome").is_err());
}

#[test]
fn a_release_format_needs_a_watched_indexer_and_takes_no_rules() {
    let dir = Directory::new();
    let feed = Feed::open();
    let valid = configuration(&feed, release(&[]));
    assert!(config::from_json(&valid, &dir.0).is_ok());

    let mut unwatched = valid.clone();
    let Some(Value::Array(indexers)) = unwatched.get_mut("indexers") else {
        panic!("indexers")
    };
    let watch = indexers[0].get_mut("watch").unwrap();
    watch.insert("enabled", false);
    assert!(config::from_json(&unwatched, &dir.0).is_err());

    let mut other = release(&[]);
    other.insert("indexer", "elsewhere");
    let elsewhere = configuration(&feed, other);
    assert!(config::from_json(&elsewhere, &dir.0).is_err());

    let mut ruled = valid.clone();
    let mut rule = Value::object();
    rule.insert("id", "movies");
    rule.insert("source", "local");
    rule.insert("enabled", true);
    rule.insert("kind", "movie");
    rule.insert("profile", "any");
    rule.insert("action", "review");
    let irc = ruled.get_mut("irc").unwrap();
    irc.insert("rules", Value::Array(vec![rule]));
    assert!(config::from_json(&ruled, &dir.0).is_err());

    for host in [
        "https://{id}.example/{key}",
        "http://tracker.example/{id}?key={key}",
        "https://tracker.example/{id}",
    ] {
        let mut format = release(&[]);
        format.insert("download_url", host);
        let built = configuration(&feed, format);
        assert!(config::from_json(&built, &dir.0).is_err());
    }
}

/// The routing scan's own report, for status.
fn routing_scan(engine: &Engine) -> Value {
    let status = engine.status().unwrap();
    let inventory = status.get("inventory").unwrap();
    inventory.get("irc").unwrap().clone()
}

#[test]
fn reports_say_that_a_release_source_acquires_through_the_feed_watch() {
    let dir = Directory::new();
    let feed = Feed::open();
    let mut value = configuration(&feed, release(&["Films"]));
    let engine = open(&dir, &value);
    let sources = engine.irc_sources().unwrap();
    assert!(flag(&sources, "automatic_acquisition"));
    assert!(flag(&sources, "release_acquisition"));
    assert!(!flag(&sources, "rule_routing"));
    let acquisition = first(&sources).get("acquisition");
    assert_eq!(acquisition, Some(&Value::from("feed_watch")));
    // No rule routes announcements, so the routing scan itself stays off.
    let scan = routing_scan(&engine);
    assert_eq!(scan.get("unit"), Some(&Value::from("irc_routing_scan")));
    assert_eq!(scan.get("state"), Some(&Value::from("disabled")));
    assert_eq!(scan.get("feed_watch_sources"), Some(&Value::from("1")));
    let reason = scan.get("reason").and_then(Value::as_str).unwrap();
    assert!(reason.contains("feed watch"), "{reason}");
    drop(engine);

    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("enabled", false);
    let engine = open(&dir, &value);
    let sources = engine.irc_sources().unwrap();
    assert!(!flag(&sources, "automatic_acquisition"));
    assert!(!flag(&sources, "release_acquisition"));
    let acquisition = first(&sources).get("acquisition");
    assert_eq!(acquisition, Some(&Value::from("none")));
    let scan = routing_scan(&engine);
    assert_eq!(scan.get("feed_watch_sources"), Some(&Value::from("0")));
    let reason = scan.get("reason").and_then(Value::as_str);
    assert_eq!(reason, Some("Downloads are off"));
}

fn set_sender(value: &mut Value, sender: Value) {
    let irc = value.get_mut("irc").unwrap();
    let Some(Value::Array(sources)) = irc.get_mut("sources") else {
        panic!("sources")
    };
    sources[0].insert("sender", sender);
}
fn joined(dir: &Directory, feed: &Feed, sender: Value) -> Protocol {
    let mut value = configuration(feed, release(&[]));
    set_sender(&mut value, sender);
    let cfg = config::from_json(&value, &dir.0).unwrap();
    let mut p = Protocol::new(cfg.irc.sources[0].clone());
    for wire in [
        ":server 001 mynou :Hello",
        ":mynou!user@host JOIN :#announces",
    ] {
        p.receive(&Message::parse(wire).unwrap()).unwrap();
    }
    p
}
fn heard(p: &mut Protocol, prefix: &str) -> Event {
    let text = line("Films", "Fixture.Movie.2024.1080p.WEB-DL", 41);
    let wire = format!(":{prefix} PRIVMSG #announces :{text}");
    p.receive(&Message::parse(&wire).unwrap()).unwrap()
}

#[test]
fn only_configured_announcers_are_read_and_a_namesake_is_reported() {
    let dir = Directory::new();
    let feed = Feed::open();
    let text = line("Films", "Fixture.Movie.2024.1080p.WEB-DL", 41);
    let announced = Event::Announcement(text);
    // RFC 2812 lets a nickname start with an underscore.
    let mut exact = joined(&dir, &feed, Value::from("_announce_!bot@fixture"));
    assert_eq!(heard(&mut exact, "_announce_!bot@fixture"), announced);
    let moved = "_ANNOUNCE_!bot@elsewhere";
    assert_eq!(heard(&mut exact, moved), Event::Stranger(moved.into()));
    assert_eq!(heard(&mut exact, "other!bot@fixture"), Event::Ignore);

    // A bare nickname accepts any user and host, and a list names several.
    let mut any = joined(&dir, &feed, Value::from("_announce_"));
    assert_eq!(heard(&mut any, moved), announced);
    assert_eq!(heard(&mut any, "other!bot@fixture"), Event::Ignore);
    let list = json::parse(r#"["first", "second!bot@fixture"]"#).unwrap();
    let mut several = joined(&dir, &feed, list);
    assert_eq!(heard(&mut several, "First!x@y"), announced);
    assert_eq!(heard(&mut several, "second!bot@fixture"), announced);
    let other = "second!bot@other";
    assert_eq!(heard(&mut several, other), Event::Stranger(other.into()));

    for bad in [
        "[]",
        r#"["a", "b", "c", "d", "e"]"#,
        r#"["a", "A"]"#,
        r#""1bad""#,
        r#""a!b""#,
    ] {
        let mut value = configuration(&feed, release(&[]));
        set_sender(&mut value, json::parse(bad).unwrap());
        assert!(config::from_json(&value, &dir.0).is_err(), "{bad}");
    }
}
