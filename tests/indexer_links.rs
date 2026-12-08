//! A job downloads its release's `.torrent` link through the indexer that
//! published it, so that indexer's health, cooldown and pacing count it.
//! Loopback indexer only; nothing real is contacted.
use crate::library_support::{self, Directory, release};
use crate::transfer_support::{Torrent, payload};
use mynou::{
    config::{self, Config},
    engine::{Engine, lock},
    json::{self, Value},
    store::Job,
};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const HD: &str = r#"{"resolutions":[1080,720],"languages":["en"]}"#;
const RELEASE: &str = "Fixture.Movie.2024.1080p.WEB-DL.EN";
const PASSKEY: &str = "fixture-passkey-5f1c";

/// A JSON indexer whose search lists one release, and whose link to that
/// release's `.torrent` gives `link`. Keeps the path of each request.
struct Site {
    url: String,
    paths: Arc<Mutex<Vec<String>>>,
}

impl Site {
    fn open(link: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let releases = json::stringify(&Value::Array(vec![release(
            RELEASE,
            5,
            &format!("{url}/download/7.torrent?passkey={PASSKEY}"),
        )]));
        let search = response(
            200,
            "Content-Type: application/json\r\n",
            releases.as_bytes(),
        );
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                let reply = if path.starts_with("/download/") {
                    &link
                } else {
                    &search
                };
                seen.lock().unwrap().push(path);
                let _ = stream.write_all(reply);
            }
        });
        Self { url, paths }
    }

    fn paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}

fn response(status: u16, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 {status} Fixture\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    reply
}

/// Downloads on, with `site` as the only indexer.
fn configuration(directory: &Directory, site: &Site, min_interval_ms: u32) -> Config {
    let mut value = library_support::configuration(None, HD);
    let Value::Object(downloads) = value.get_mut("downloads").unwrap() else {
        panic!("downloads section")
    };
    downloads.insert("enabled".into(), true.into());
    let mut source = Value::object();
    source.insert("name", "local fixture");
    source.insert("kind", "json");
    source.insert("url", format!("{}/indexer", site.url));
    source.insert("api_key_env", "MYNOU_INDEXER_LINKS_ABSENT_KEY_41");
    source.insert("min_interval_ms", min_interval_ms);
    value.insert("indexers", Value::Array(vec![source]));
    config::from_json(&value, &directory.0).unwrap()
}

fn submit(engine: &Engine) -> String {
    let request = library_support::movie("Fixture Movie");
    engine.submit(request).unwrap().remove(0).id
}

fn job(engine: &Engine, id: &str) -> Job {
    lock(&engine.store).unwrap().get(id).unwrap().unwrap()
}

/// The indexer's row of `/api/indexers`.
fn health(engine: &Engine) -> Value {
    let report = engine.indexers().unwrap();
    report.get("sources").and_then(Value::as_array).unwrap()[0].clone()
}

fn counted(row: &Value, field: &str) -> String {
    row.get(field).and_then(Value::as_str).unwrap().to_owned()
}

#[test]
fn a_jobs_refused_link_fails_in_its_indexers_health_and_its_error_says_the_status() {
    let directory = Directory::new();
    let site = Site::open(response(403, "", b"<html>Unknown passkey</html>"));
    let engine = Engine::open(configuration(&directory, &site, 0)).unwrap();
    let id = submit(&engine);
    assert!(engine.tick().unwrap());
    let refused = job(&engine, &id);
    assert_eq!(
        refused.last_error.as_deref(),
        Some("Metadata download was rejected (HTTP 403)"),
        "{refused:?}"
    );
    assert!(refused.download_id.is_none());
    // The search, then the link: the indexer counted both.
    let paths = site.paths();
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths[0].starts_with("/indexer"));
    assert_eq!(paths[1], format!("/download/7.torrent?passkey={PASSKEY}"));
    let row = health(&engine);
    assert_eq!(counted(&row, "requests"), "2");
    assert_eq!(counted(&row, "successes"), "1");
    assert_eq!(counted(&row, "failures"), "1");
    assert_eq!(row.get("last_status").and_then(Value::as_u64), Some(403));
    assert_eq!(
        row.get("last_error").and_then(Value::as_str),
        Some("response_rejected")
    );
}

#[test]
fn a_jobs_link_answered_with_429_sets_its_indexers_cooldown() {
    let directory = Directory::new();
    let site = Site::open(response(429, "Retry-After: 600\r\n", b""));
    let engine = Engine::open(configuration(&directory, &site, 0)).unwrap();
    let id = submit(&engine);
    assert!(engine.tick().unwrap());
    let limited = job(&engine, &id);
    assert_eq!(
        limited.last_error.as_deref(),
        Some("Indexer: source rate limit reached"),
        "{limited:?}"
    );
    let row = health(&engine);
    assert_eq!(counted(&row, "failures"), "1");
    assert_eq!(row.get("last_status").and_then(Value::as_u64), Some(429));
    let cooldown = row.get("cooldown_secs").and_then(Value::as_u64).unwrap();
    assert!((590..=600).contains(&cooldown), "{cooldown}");
}

#[test]
fn a_jobs_link_waits_for_its_paced_indexer_and_its_transfer_keeps_no_link() {
    let directory = Directory::new();
    let torrent = Torrent::single(
        &directory.0.join("seed"),
        &format!("{RELEASE}.mkv"),
        payload(40_000, 3),
    );
    let metainfo = fs::read(&torrent.path).unwrap();
    let kind = "Content-Type: application/x-bittorrent\r\n";
    let site = Site::open(response(200, kind, &metainfo));
    // At most one request each half second, the search's included.
    let config = configuration(&directory, &site, 500);
    let engine = Engine::open(config.clone()).unwrap();
    let id = submit(&engine);
    let started = Instant::now();
    assert!(engine.tick().unwrap());
    let added = job(&engine, &id);
    assert_eq!(
        (added.state.as_str(), added.download_id.as_deref()),
        ("downloading", Some(torrent.id.as_str())),
        "{added:?}"
    );
    // The link waited for the interval instead of failing within it.
    assert!(started.elapsed() >= Duration::from_millis(500));
    let row = health(&engine);
    assert_eq!(counted(&row, "requests"), "2");
    assert_eq!(counted(&row, "successes"), "2");
    assert_eq!(counted(&row, "failures"), "0");
    // The client keeps the metainfo, not the link with its key.
    let state = |suffix: &str| {
        config
            .downloads
            .state_dir
            .join(format!("{}.{suffix}", torrent.id))
    };
    assert_eq!(fs::read(state("torrent")).unwrap(), metainfo);
    assert!(!state("source").exists());
    drop(engine);

    // Restored from its metainfo, without asking the indexer.
    let engine = Engine::open(config.clone()).unwrap();
    assert!(engine.transfer(&torrent.id).is_ok());
    assert_eq!(site.paths().len(), 2);
    // A job that lost its transfer, as when Mynou stops before it records
    // one, gets the same transfer from its link again.
    let mut lost = job(&engine, &id);
    lost.download_id = None;
    lost.state = "queued".into();
    lost.next_attempt_at = 0;
    lock(&engine.store).unwrap().update(lost).unwrap();
    assert!(engine.tick().unwrap());
    let again = job(&engine, &id);
    assert_eq!(
        again.download_id.as_deref(),
        Some(torrent.id.as_str()),
        "{again:?}"
    );
    assert_eq!(site.paths().len(), 3);
    assert!(!state("source").exists());
}
