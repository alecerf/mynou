//! Automatic cross-seed discovery against a synthetic loopback Torznab source.
//! No real indexer, tracker or media is contacted.
use crate::transfer_support;
use mynou::{
    bencode::{self, Value as Bencode},
    config,
    crypto::sha1,
    engine::Engine,
    indexers::cross_seed::Run,
    json::{self, Value},
    net::HttpClient,
    server::Api,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use transfer_support::*;

const NAME: &str = "Show.S01E01.1080p.WEB-GRP";
const TITLE: &str = "Show S01E01 1080p WEB-GRP";

/// Serves `/api` (feed or search, chosen by `q`) and `/dl/NAME` metainfo.
struct Indexer {
    url: String,
    feed: Arc<Mutex<String>>,
    search: Arc<Mutex<String>>,
    /// Search answers for one exact (encoded) query, before `search`.
    queries: Arc<Mutex<BTreeMap<String, String>>>,
    /// Exact (encoded) queries answered with 400 Bad Request.
    rejected: Arc<Mutex<BTreeSet<String>>>,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    /// Download keys answered with this status instead.
    statuses: Arc<Mutex<BTreeMap<String, u16>>>,
    lines: Arc<Mutex<Vec<String>>>,
    failing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Indexer {
    fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let feed = Arc::new(Mutex::new(rss(&[])));
        let search = Arc::new(Mutex::new(rss(&[])));
        let queries = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
        let rejected = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let files = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
        let statuses = Arc::new(Mutex::new(BTreeMap::<String, u16>::new()));
        let lines = Arc::new(Mutex::new(Vec::new()));
        let failing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (f, s, q, r, d, l, e, x) = (
            feed.clone(),
            search.clone(),
            queries.clone(),
            rejected.clone(),
            files.clone(),
            lines.clone(),
            failing.clone(),
            stop.clone(),
        );
        let t = statuses.clone();
        let thread = thread::spawn(move || {
            while !x.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("Indexer fixture accept failed: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    if stream.read_exact(&mut byte).is_err() {
                        break;
                    }
                    head.push(byte[0]);
                }
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                l.lock().unwrap().push(line.clone());
                let target = line.split(' ').nth(1).unwrap_or_default();
                let mut refused = false;
                let mut status = None;
                let (kind, body) = if let Some(name) = target.strip_prefix("/dl/") {
                    status = t.lock().unwrap().get(name).copied();
                    match d.lock().unwrap().get(name) {
                        Some(bytes) => ("application/x-bittorrent", Some(bytes.clone())),
                        None => ("text/plain", None),
                    }
                } else if target.contains("&q=") || target.contains("?q=") {
                    let text = target
                        .split(['?', '&'])
                        .find_map(|pair| pair.strip_prefix("q="))
                        .unwrap_or_default();
                    refused = r.lock().unwrap().contains(text);
                    let body = q.lock().unwrap().get(text).cloned();
                    (
                        "application/rss+xml",
                        Some(
                            body.unwrap_or_else(|| s.lock().unwrap().clone())
                                .into_bytes(),
                        ),
                    )
                } else {
                    (
                        "application/rss+xml",
                        Some(f.lock().unwrap().clone().into_bytes()),
                    )
                };
                let (status, body) = match (status, body) {
                    _ if e.load(Ordering::Acquire) => (503, Vec::new()),
                    _ if refused => (400, Vec::new()),
                    (Some(status), _) => (status, Vec::new()),
                    (None, Some(body)) => (200, body),
                    (None, None) => (404, Vec::new()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .and_then(|()| stream.write_all(&body));
            }
        });
        Self {
            url,
            feed,
            search,
            queries,
            rejected,
            files,
            statuses,
            lines,
            failing,
            stop,
            thread: Some(thread),
        }
    }
    fn downloads(&self) -> usize {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains("/dl/"))
            .count()
    }
    fn requests(&self) -> usize {
        self.lines.lock().unwrap().len()
    }
    /// Searches sent for this exact (encoded) query.
    fn searched(&self, query: &str) -> usize {
        let wanted = format!("q={query}");
        self.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.split(['?', '&', ' ']).any(|part| part == wanted))
            .count()
    }
    /// Downloads of this key's link.
    fn fetched(&self, key: &str) -> usize {
        let wanted = format!("GET /dl/{key} ");
        self.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with(&wanted))
            .count()
    }
    /// Answers this key's link with `status`, or as published with `None`.
    fn answer(&self, key: &str, status: Option<u16>) {
        let mut statuses = self.statuses.lock().unwrap();
        match status {
            Some(status) => statuses.insert(key.into(), status),
            None => statuses.remove(key),
        };
    }
    fn publish(&self, key: &str, metadata: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(key.into(), metadata.to_vec());
    }
}
impl Drop for Indexer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `(guid, title, download key, size, infohash)`.
type Item<'a> = (&'a str, &'a str, &'a str, Option<u64>, Option<&'a str>);
fn rss(items: &[Item]) -> String {
    let mut body = String::from(
        r#"<?xml version="1.0"?><rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>"#,
    );
    for (guid, title, key, size, hash) in items {
        body.push_str(&format!(
            "<item><title>{title}</title><guid>{guid}</guid><enclosure url=\"/dl/{key}\" type=\"application/x-bittorrent\"/>"
        ));
        if let Some(size) = size {
            body.push_str(&format!("<size>{size}</size>"));
        }
        if let Some(hash) = hash {
            body.push_str(&format!(
                "<torznab:attr name=\"infohash\" value=\"{hash}\"/>"
            ));
        }
        body.push_str("</item>");
    }
    body.push_str("</channel></rss>");
    body
}

/// A private v1 multi-file torrent; `tag` changes only the identity.
fn metainfo(name: &str, files: &[(&str, &[u8])], tag: &str) -> (Vec<u8>, String) {
    let all: Vec<u8> = files.iter().flat_map(|(_, b)| b.iter().copied()).collect();
    let info = Bencode::Dict(BTreeMap::from([
        (b"name".to_vec(), Bencode::Bytes(name.as_bytes().to_vec())),
        (b"piece length".to_vec(), Bencode::Int(BLOCK as i64)),
        (
            b"pieces".to_vec(),
            Bencode::Bytes(all.chunks(BLOCK).flat_map(sha1).collect()),
        ),
        (b"private".to_vec(), Bencode::Int(1)),
        (b"source".to_vec(), Bencode::Bytes(tag.as_bytes().to_vec())),
        (
            b"files".to_vec(),
            Bencode::List(
                files
                    .iter()
                    .map(|(path, bytes)| {
                        Bencode::Dict(BTreeMap::from([
                            (b"length".to_vec(), Bencode::Int(bytes.len() as i64)),
                            (
                                b"path".to_vec(),
                                Bencode::List(vec![Bencode::Bytes(path.as_bytes().to_vec())]),
                            ),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]));
    let id = sha1(&bencode::encode(&info))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (
        bencode::encode(&Bencode::Dict(BTreeMap::from([(b"info".to_vec(), info)]))),
        id,
    )
}

/// Deterministic synthetic bytes; each variant differs everywhere.
fn content(length: usize, variant: usize) -> Vec<u8> {
    (0..length)
        .map(|index| ((index * 131 + variant * 17) % 251) as u8)
        .collect()
}

fn transfer(engine: &Engine, id: &str) -> Option<Value> {
    engine.transfer(id).ok()
}
fn flag(value: &Value, key: &str) -> bool {
    value.get(key) == Some(&Value::Bool(true))
}
fn status<'a>(report: &'a Value, key: &str) -> &'a str {
    report.get("indexers").and_then(Value::as_array).unwrap()[0]
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing {key} in {}", json::stringify(report)))
}
fn number(report: &Value, key: &str) -> u64 {
    report.get("indexers").and_then(Value::as_array).unwrap()[0]
        .get(key)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("missing {key} in {}", json::stringify(report)))
}

struct Fixture {
    scratch: Scratch,
    cfg: config::Config,
    source: String,
    video: Vec<u8>,
    nfo: Vec<u8>,
}

/// The same items as a JSON response read through a mapping.
fn json_items(items: &[Item]) -> String {
    let rows: Vec<Value> = items
        .iter()
        .map(|(_, title, key, size, hash)| {
            let mut row = Value::object();
            row.insert("name", *title);
            row.insert("download", format!("/dl/{key}"));
            if let Some(size) = size {
                row.insert("bytes", size.to_string());
            }
            if let Some(hash) = hash {
                row.insert("hash", hash.to_ascii_uppercase());
            }
            row
        })
        .collect();
    let mut v = Value::object();
    v.insert("results", Value::Array(rows));
    json::stringify(&v)
}

fn fixture(indexer: &Indexer) -> Fixture {
    fixture_with(indexer, false)
}

fn fixture_with(indexer: &Indexer, json_source: bool) -> Fixture {
    let video = content(3 * BLOCK + 77, 1);
    let nfo = content(40, 2);
    let (scratch, cfg, source) = completed(
        indexer,
        json_source,
        NAME,
        vec![
            (PathBuf::from("ep.mkv"), video.clone()),
            (PathBuf::from("info.nfo"), nfo.clone()),
        ],
    );
    Fixture {
        scratch,
        cfg,
        source,
        video,
        nfo,
    }
}

/// Settings with one cross-seeding indexer, and a completed transfer of
/// these files already on disk.
fn completed(
    indexer: &Indexer,
    json_source: bool,
    name: &str,
    files: Vec<(PathBuf, Vec<u8>)>,
) -> (Scratch, config::Config, String) {
    let mut scratch = Scratch::new();
    scratch.0 = scratch.0.canonicalize().unwrap();
    let mut settings = configuration();
    let Value::Object(downloads) = settings.get_mut("downloads").unwrap() else {
        panic!("downloads must be an object");
    };
    downloads.insert("seed".into(), true.into());
    let format = if json_source {
        r#""kind":"json","mapping":{"title":"name","url":"download","size":"bytes","info_hash":"hash","params":{"kind":"","year":""},"fixed_params":{"limit":"100"}}"#
    } else {
        r#""kind":"torznab""#
    };
    settings.insert(
        "indexers",
        json::parse(&format!(
            r#"[{{"name":"fixture",{format},"url":"{}/api","id":"tracker-b","api_key_env":"MYNOU_DISCOVERY_FIXTURE_KEY","cross_seed":{{"enabled":true}}}}]"#,
            indexer.url
        ))
        .unwrap(),
    );
    let cfg = config::from_json(&settings, &scratch.0).unwrap();
    fs::create_dir_all(&cfg.downloads.state_dir).unwrap();
    let id = add_completed(&scratch, &cfg, name, files);
    (scratch, cfg, id)
}

/// A completed transfer of these files, on disk where the engine finds it
/// when it opens.
fn add_completed(
    scratch: &Scratch,
    cfg: &config::Config,
    name: &str,
    files: Vec<(PathBuf, Vec<u8>)>,
) -> String {
    let source = Torrent::multiple(&scratch.0, name, files);
    for (path, bytes) in &source.files {
        let destination = cfg.downloads.data_dir.join(&source.id).join(path);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(destination, bytes).unwrap();
    }
    fs::write(
        cfg.downloads
            .state_dir
            .join(format!("{}.torrent", source.id)),
        fs::read(&source.path).unwrap(),
    )
    .unwrap();
    mynou::torrent::index_handmade_transfer(&cfg.downloads, &source.id).unwrap();
    source.id
}

fn open(f: &Fixture) -> Arc<Engine> {
    let engine = Engine::open(f.cfg.clone()).unwrap();
    wait(|| transfer(&engine, &f.source).is_some_and(|t| flag(&t, "ready")));
    engine
}

fn data_dirs(root: &Path) -> usize {
    fs::read_dir(root).map_or(0, |entries| entries.count())
}

#[test]
fn feeds_and_completion_searches_register_only_verified_layouts_once() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    // Reordered files under another source tag: a genuine cross-seed.
    let (good, good_id) = metainfo(NAME, &[("info.nfo", &f.nfo), ("ep.mkv", &f.video)], "B");
    // Same name and sizes, different bytes: only verification can tell.
    let forged = content(f.video.len(), 9);
    let (bad, bad_id) = metainfo(NAME, &[("ep.mkv", &forged), ("info.nfo", &f.nfo)], "C");
    // Same name, different layout: refused before registration.
    let (other, other_id) = metainfo(NAME, &[("ep.mkv", &f.video[..BLOCK])], "D");
    // Found by the completion search: a subset with only the video.
    let (subset, subset_id) = metainfo(NAME, &[("ep.mkv", &f.video)], "E");
    for (key, bytes) in [
        ("good", &good),
        ("bad", &bad),
        ("other", &other),
        ("subset", &subset),
    ] {
        indexer.publish(key, bytes);
    }
    *indexer.feed.lock().unwrap() = rss(&[
        ("g1", TITLE, "good", None, None),
        ("g2", &format!("{NAME}.mkv"), "bad", None, None),
        ("g3", TITLE, "other", None, None),
        ("g4", "Unrelated Movie 2020 1080p", "missing", None, None),
        ("g5", TITLE, "missing", Some(1 << 40), None),
    ]);
    *indexer.search.lock().unwrap() = rss(&[
        ("s1", TITLE, "subset", None, None),
        ("s2", TITLE, "good", None, Some(&good_id)),
    ]);
    let engine = open(&f);

    // A dry run fetches and maps but registers and remembers nothing.
    let dry = engine
        .cross_seed_discover(&Run {
            dry_run: true,
            ..Run::default()
        })
        .unwrap();
    assert_eq!(number(&dry, "would_add"), 3, "{}", json::stringify(&dry));
    assert_eq!(number(&dry, "unmatched"), 1);
    assert_eq!(number(&dry, "metainfo_fetched"), 4);
    assert_eq!(indexer.downloads(), 4);
    for id in [&good_id, &bad_id, &subset_id] {
        assert!(transfer(&engine, id).is_none());
    }

    let report = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&report);
    assert_eq!(number(&report, "added"), 3, "{text}");
    assert_eq!(number(&report, "rejected"), 1, "{text}");
    assert_eq!(number(&report, "skipped"), 2, "{text}");
    assert_eq!(number(&report, "searches"), 1, "{text}");
    // The second search result was known by its infohash: never downloaded.
    assert_eq!(indexer.downloads(), 8);
    assert!(!text.contains("/dl/") && !text.contains(TITLE));
    assert!(transfer(&engine, &other_id).is_none());
    for id in [&good_id, &subset_id] {
        wait(|| transfer(&engine, id).is_some_and(|t| flag(&t, "ready")));
        let t = transfer(&engine, id).unwrap();
        assert!(flag(&t, "seed_only"));
        assert_eq!(
            t.get("cross_seed_source_id").and_then(Value::as_str),
            Some(f.source.as_str())
        );
    }
    wait(|| transfer(&engine, &bad_id).is_some_and(|t| flag(&t, "failed")));
    assert!(!flag(&transfer(&engine, &bad_id).unwrap(), "ready"));
    // No payload, copy or link was created for any candidate.
    assert_eq!(data_dirs(&f.cfg.downloads.data_dir), 1);

    // The next pass searches the episode's title, whose results are already
    // here; then remembered entries and searches need no further request.
    let titled = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(number(&titled, "searches"), 1);
    assert_eq!(number(&titled, "added"), 0);
    assert_eq!(indexer.downloads(), 9);
    let before = indexer.requests();
    engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(indexer.requests(), before);
    drop(engine);

    let engine = open(&f);
    let repeat = engine
        .cross_seed_discover(&Run {
            force: true,
            ..Run::default()
        })
        .unwrap();
    assert_eq!(number(&repeat, "added"), 0, "{}", json::stringify(&repeat));
    // Forced: the feed and the search are read again, the search's own
    // candidates already exist, and nothing is downloaded again except the
    // subset result without an advertised hash.
    assert_eq!(indexer.downloads(), 10);
    let status = engine.cross_seed_status().unwrap();
    assert_eq!(status.get("added_total").and_then(Value::as_str), Some("3"));
    let counts = status.get("counts").unwrap();
    assert_eq!(
        counts
            .get("rejected")
            .and_then(|r| r.get("layout_mismatch"))
            .and_then(Value::as_str),
        Some("1")
    );
    let triggers: Vec<_> = status
        .get("added")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|p| p.get("trigger").and_then(Value::as_str))
        .collect();
    assert_eq!(
        triggers.iter().filter(|t| **t == "completion").count(),
        1,
        "{triggers:?}"
    );

    // A paused source nominates nothing new.
    let (late, late_id) = metainfo(NAME, &[("ep.mkv", &f.video), ("info.nfo", &f.nfo)], "F");
    indexer.publish("late", &late);
    *indexer.feed.lock().unwrap() = rss(&[("g6", TITLE, "late", None, None)]);
    engine.pause_transfer(&f.source).unwrap();
    let paused = engine
        .cross_seed_discover(&Run {
            force: true,
            ..Run::default()
        })
        .unwrap();
    assert_eq!(
        number(&paused, "skipped"),
        1,
        "{}",
        json::stringify(&paused)
    );
    assert!(transfer(&engine, &late_id).is_none());
    drop(f.scratch);
}

#[test]
fn a_json_source_feeds_and_searches_with_its_mapped_size_and_hash() {
    let indexer = Indexer::open();
    let f = fixture_with(&indexer, true);
    let (good, good_id) = metainfo(NAME, &[("info.nfo", &f.nfo), ("ep.mkv", &f.video)], "B");
    let (subset, subset_id) = metainfo(NAME, &[("ep.mkv", &f.video)], "E");
    indexer.publish("good", &good);
    indexer.publish("subset", &subset);
    *indexer.feed.lock().unwrap() = json_items(&[
        ("", TITLE, "good", None, None),
        ("", TITLE, "missing", Some(1 << 40), None),
    ]);
    *indexer.search.lock().unwrap() = json_items(&[
        ("", TITLE, "subset", None, None),
        ("", TITLE, "good", None, Some(&good_id)),
    ]);
    let engine = open(&f);
    let report = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&report);
    assert_eq!(number(&report, "added"), 2, "{text}");
    assert_eq!(number(&report, "searches"), 1, "{text}");
    // The oversized entry and the search result known by its hash were never
    // downloaded.
    assert_eq!(indexer.downloads(), 2);
    let lines = indexer.lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.starts_with("GET /api?limit=100 ")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("GET /api?q=Show%20S01E01%201080p%20WEB-GRP&limit=100 ")),
        "{lines:?}"
    );
    for id in [&good_id, &subset_id] {
        wait(|| transfer(&engine, id).is_some_and(|t| flag(&t, "ready")));
    }
    assert_eq!(data_dirs(&f.cfg.downloads.data_dir), 1);
    drop(engine);
    drop(f.scratch);
}

#[test]
fn status_and_run_are_served_to_the_operator_cli() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    let (good, good_id) = metainfo(NAME, &[("ep.mkv", &f.video), ("info.nfo", &f.nfo)], "B");
    indexer.publish("good", &good);
    *indexer.feed.lock().unwrap() = rss(&[("g1", TITLE, "good", None, None)]);
    let engine = open(&f);
    let api = Api::bind(engine.clone()).unwrap();
    let origin = format!("http://{}", api.address().unwrap());
    let worker = {
        let api = api;
        thread::spawn(move || api.run())
    };
    let http = HttpClient::new()
        .without_proxy()
        .with_timeout(Duration::from_secs(5));
    let route = format!("{origin}/api/cross-seed/discovery");
    let auth = vec![
        ("Authorization".into(), format!("Bearer {TOKEN}")),
        ("Content-Type".into(), "application/json".into()),
    ];
    assert_eq!(
        http.request(
            "POST",
            &format!("{route}/run"),
            &auth,
            br#"{"unknown":true}"#
        )
        .unwrap()
        .status,
        400
    );
    let call = |method: &str, path: &str, body: &str| {
        let response = http
            .request(method, &format!("{route}{path}"), &auth, body.as_bytes())
            .unwrap();
        assert!(
            (200..300).contains(&response.status),
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        json::parse(std::str::from_utf8(&response.body).unwrap()).unwrap()
    };
    let preview = call("POST", "/run", r#"{"dry_run":true}"#);
    assert_eq!(number(&preview, "would_add"), 1);
    assert!(transfer(&engine, &good_id).is_none());
    let run = call("POST", "/run", r#"{"indexer":"tracker-b"}"#);
    assert_eq!(number(&run, "added"), 1);
    let status = call("GET", "", "");
    assert_eq!(status.get("enabled"), Some(&Value::Bool(true)));
    let recent = status.get("recent").and_then(Value::as_array).unwrap();
    assert_eq!(
        recent[0].get("result").and_then(Value::as_str),
        Some("added")
    );
    assert_eq!(
        recent[0].get("candidate_id").and_then(Value::as_str),
        Some(good_id.as_str())
    );
    engine.stopped.store(true, Ordering::Release);
    worker.join().unwrap().unwrap();
}

#[test]
fn an_unavailable_indexer_leaves_entries_pending_until_it_recovers() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    let (good, good_id) = metainfo(NAME, &[("ep.mkv", &f.video), ("info.nfo", &f.nfo)], "B");
    indexer.publish("good", &good);
    *indexer.feed.lock().unwrap() = rss(&[("g1", TITLE, "good", None, None)]);
    let engine = open(&f);
    indexer.failing.store(true, Ordering::Release);
    let failed = engine.cross_seed_discover(&Run::default()).unwrap();
    let source = &failed.get("indexers").and_then(Value::as_array).unwrap()[0];
    assert_ne!(
        source.get("feed").and_then(Value::as_str),
        Some("ok"),
        "{}",
        json::stringify(&failed)
    );
    assert_eq!(number(&failed, "added"), 0);
    let status = engine.cross_seed_status().unwrap();
    let indexers = status.get("indexers").and_then(Value::as_array).unwrap();
    assert_eq!(
        indexers[0]
            .get("remembered_entries")
            .and_then(Value::as_u64),
        Some(0)
    );
    assert!(transfer(&engine, &good_id).is_none());

    indexer.failing.store(false, Ordering::Release);
    let recovered = engine
        .cross_seed_discover(&Run {
            force: true,
            ..Run::default()
        })
        .unwrap();
    assert_eq!(
        number(&recovered, "added"),
        1,
        "{}",
        json::stringify(&recovered)
    );
    wait(|| transfer(&engine, &good_id).is_some_and(|t| flag(&t, "ready")));
}

#[test]
fn a_refused_search_rests_the_indexer_and_is_not_sent_again() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    // The source refuses the query of the release's name, not its title's.
    let (name, title) = ("Show%20S01E01%201080p%20WEB-GRP", "Show%20S01E01");
    indexer.rejected.lock().unwrap().insert(name.into());
    let engine = open(&f);
    let first = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(status(&first, "search"), "response_rejected");
    assert_eq!(indexer.searched(name), 1);
    // The next pass leaves the source alone rather than asking again.
    let before = indexer.requests();
    let second = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(status(&second, "search"), "not_due");
    assert_eq!(indexer.requests(), before);
    // Even a forced pass does not send the refused query again: the one
    // after it, the title's, goes ahead.
    let forced = engine
        .cross_seed_discover(&Run {
            force: true,
            ..Run::default()
        })
        .unwrap();
    assert_eq!(
        status(&forced, "search"),
        "ok",
        "{}",
        json::stringify(&forced)
    );
    assert_eq!(indexer.searched(name), 1);
    assert_eq!(indexer.searched(title), 1);
}

#[test]
fn a_name_is_searched_by_its_words_without_search_syntax() {
    let indexer = Indexer::open();
    // Brackets, a lone hyphen and braces are query syntax to some sites.
    let (_scratch, cfg, id) = completed(
        &indexer,
        false,
        "[GRP] Show - S01E01 (1080p) {WEB-DL}",
        vec![(PathBuf::from("ep.mkv"), content(BLOCK + 7, 1))],
    );
    let engine = Engine::open(cfg).unwrap();
    wait(|| transfer(&engine, &id).is_some_and(|t| flag(&t, "ready")));
    let report = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(number(&report, "searches"), 1);
    let lines = indexer.lines.lock().unwrap().clone();
    let sent = "GRP%20Show%20S01E01%201080p%20WEB-DL";
    assert_eq!(indexer.searched(sent), 1, "{lines:?}");
}

#[test]
fn a_query_refused_for_one_transfer_is_not_sent_for_another_of_the_same_name() {
    let indexer = Indexer::open();
    let files = |variant| vec![(PathBuf::from("ep.mkv"), content(BLOCK + 7, variant))];
    let (scratch, cfg, first) = completed(&indexer, false, NAME, files(1));
    // Another transfer of the same name, as a cross-seeded copy has.
    let second = add_completed(&scratch, &cfg, NAME, files(5));
    let (name, title) = ("Show%20S01E01%201080p%20WEB-GRP", "Show%20S01E01");
    indexer.rejected.lock().unwrap().insert(name.into());
    let engine = Engine::open(cfg).unwrap();
    for id in [&first, &second] {
        wait(|| transfer(&engine, id).is_some_and(|t| flag(&t, "ready")));
    }
    let only = |id: &str| Run {
        force: true,
        transfer: Some(id.to_owned()),
        ..Run::default()
    };
    let refused = engine.cross_seed_discover(&only(&first)).unwrap();
    assert_eq!(status(&refused, "search"), "response_rejected");
    assert_eq!(indexer.searched(name), 1);
    // The other transfer would send the same text: it goes on to its title.
    let other = engine.cross_seed_discover(&only(&second)).unwrap();
    let text = json::stringify(&other);
    assert_eq!(status(&other, "search"), "ok", "{text}");
    assert_eq!((indexer.searched(name), indexer.searched(title)), (1, 1));
}

#[test]
fn a_long_name_is_searched_by_its_leading_words_within_the_source_bound() {
    let indexer = Indexer::open();
    let name = "Show.S01E01.A.Synthetic.Episode.Title.Of.Several.Words.1080p.WEB-DL.H.264-GRP";
    let video = content(2 * BLOCK + 31, 6);
    let files = vec![(PathBuf::from("ep.mkv"), video.clone())];
    let (_scratch, mut cfg, id) = completed(&indexer, false, name, files);
    cfg.sources[0].options.cross_seed.max_query_chars = Some(40);
    // The source refuses the whole name; its first 40 characters find the
    // same release under its full name.
    let cut = "Show%20S01E01%20A%20Synthetic%20Episode%20Title%20Of";
    let whole = format!("{cut}%20Several%20Words%201080p%20WEB-DL%20H%20264-GRP");
    indexer.rejected.lock().unwrap().insert(whole.clone());
    let (found, found_id) = metainfo(name, &[("ep.mkv", &video)], "B");
    indexer.publish("found", &found);
    let answer = rss(&[("l1", name, "found", None, None)]);
    indexer.queries.lock().unwrap().insert(cut.into(), answer);
    let engine = Engine::open(cfg).unwrap();
    wait(|| transfer(&engine, &id).is_some_and(|t| flag(&t, "ready")));
    let report = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&report);
    assert_eq!(number(&report, "added"), 1, "{text}");
    assert_eq!((indexer.searched(cut), indexer.searched(&whole)), (1, 0));
    wait(|| transfer(&engine, &found_id).is_some_and(|t| flag(&t, "ready")));
    let status = engine.cross_seed_status().unwrap();
    let indexers = status.get("indexers").and_then(Value::as_array).unwrap();
    let bound = indexers[0].get("max_query_chars").and_then(Value::as_u64);
    assert_eq!(bound, Some(40));
}

#[test]
fn an_episode_is_reused_from_the_local_season_pack_its_season_search_finds() {
    let indexer = Indexer::open();
    let first = content(3 * BLOCK + 50, 3);
    let second = content(2 * BLOCK + 900, 4);
    let (scratch, cfg, pack) = completed(
        &indexer,
        false,
        "Show.S01.1080p.WEB-GRP",
        vec![
            (
                PathBuf::from("Show.S01E01.1080p.WEB-GRP.mkv"),
                first.clone(),
            ),
            (
                PathBuf::from("Show.S01E02.1080p.WEB-GRP.mkv"),
                second.clone(),
            ),
        ],
    );
    // The second episode alone, as another tracker lists it.
    let (episode, episode_id) = metainfo(
        "Show.S01E02.1080p.WEB-GRP",
        &[("Show.S01E02.1080p.WEB-GRP.mkv", &second)],
        "B",
    );
    // The first one with an `.nfo` the pack lacks: admitted, with only the
    // `.nfo` left to download.
    let nfo = content(300, 5);
    let (with_nfo, with_nfo_id) = metainfo(
        "Show.S01E01.1080p.WEB-GRP",
        &[
            ("Show.S01E01.1080p.WEB-GRP.mkv", &first),
            ("Show.S01E01.1080p.WEB-GRP.nfo", &nfo),
        ],
        "C",
    );
    // An episode whose video is no file of the pack.
    let (other, other_id) = metainfo(
        "Show.S01E03.1080p.WEB-GRP",
        &[("Show.S01E03.1080p.WEB-GRP.mkv", &content(BLOCK, 6))],
        "D",
    );
    for (key, bytes) in [("episode", &episode), ("nfo", &with_nfo), ("other", &other)] {
        indexer.publish(key, bytes);
    }
    // Only the season search finds the episodes.
    indexer.queries.lock().unwrap().insert(
        "Show%20S01".into(),
        rss(&[
            ("e2", "Show S01E02 1080p WEB-GRP", "episode", None, None),
            ("e1", "Show.S01E01.1080p.WEB-GRP", "nfo", None, None),
            ("e3", "Show S01E03 1080p WEB-GRP", "other", None, None),
            ("x1", "Show S02E01 1080p WEB-GRP", "missing", None, None),
        ]),
    );
    let engine = Engine::open(cfg.clone()).unwrap();
    wait(|| transfer(&engine, &pack).is_some_and(|t| flag(&t, "ready")));
    // One search a pass: the pack's name first, then its season.
    let named = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(number(&named, "searches"), 1);
    assert_eq!(number(&named, "added"), 0);
    let report = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&report);
    assert_eq!(number(&report, "searches"), 1, "{text}");
    assert_eq!(number(&report, "added"), 2, "{text}");
    assert_eq!(number(&report, "rejected"), 1, "{text}");
    assert_eq!(number(&report, "unmatched"), 1, "{text}");
    let lines = indexer.lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.contains("q=Show%20S01 ")),
        "{lines:?}"
    );
    wait(|| transfer(&engine, &episode_id).is_some_and(|t| flag(&t, "ready")));
    let reused = transfer(&engine, &episode_id).unwrap();
    assert!(flag(&reused, "seed_only"));
    assert_eq!(
        reused.get("cross_seed_source_id").and_then(Value::as_str),
        Some(pack.as_str())
    );
    assert!(!cfg.downloads.data_dir.join(&episode_id).exists());
    // Its video verified from the pack, the `.nfo` waits for a peer.
    wait(|| {
        transfer(&engine, &with_nfo_id)
            .is_some_and(|t| t.get("status").and_then(Value::as_str) == Some("downloading"))
    });
    assert!(transfer(&engine, &other_id).is_none());
    drop(engine);
    drop(scratch);
}

#[test]
fn a_renamed_release_is_found_by_its_title_and_size_then_verified() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    let total = (f.video.len() + f.nfo.len()) as u64;
    let files: [(&str, &[u8]); 2] = [("ep.mkv", &f.video), ("info.nfo", &f.nfo)];
    // Another source added the year and spells the codec otherwise.
    let (renamed, renamed_id) = metainfo("Show.2021.S01E01.1080p.WEB.H264-GRP", &files, "B");
    let (found, found_id) = metainfo("Show.S01E01.MULTi.1080p.WEB.x264-GRP", &files, "C");
    indexer.publish("renamed", &renamed);
    indexer.publish("found", &found);
    let renamed_title = "Show 2021 S01E01 1080p WEB H264-GRP";
    let smaller = "Show 2021 S01E01 720p WEB H264-GRP";
    let sizeless = "Show 2021 S01E01 1080p WEB H265-GRP";
    let next = "Show 2021 S01E02 1080p WEB H264-GRP";
    *indexer.feed.lock().unwrap() = rss(&[
        ("r1", renamed_title, "renamed", Some(total), None),
        // Far from the transfer's size, without a size, or another episode:
        // never downloaded.
        ("r2", smaller, "missing", Some(2 * total), None),
        ("r3", sizeless, "missing", None, None),
        ("r4", next, "missing", Some(total), None),
    ]);
    // Only the search for the episode's title finds the second one.
    let found_title = "Show S01E01 MULTi 1080p WEB x264-GRP";
    indexer.queries.lock().unwrap().insert(
        "Show%20S01E01".into(),
        rss(&[("t1", found_title, "found", Some(total), None)]),
    );
    let engine = open(&f);
    let first = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&first);
    assert_eq!(number(&first, "added"), 1, "{text}");
    assert_eq!(number(&first, "unmatched"), 3, "{text}");
    assert_eq!(indexer.downloads(), 1);
    let second = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&second);
    assert_eq!(number(&second, "searches"), 1, "{text}");
    assert_eq!(number(&second, "added"), 1, "{text}");
    assert_eq!(indexer.downloads(), 2);
    let lines = indexer.lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.contains("q=Show%20S01E01 ")),
        "{lines:?}"
    );
    for id in [&renamed_id, &found_id] {
        wait(|| transfer(&engine, id).is_some_and(|t| flag(&t, "ready")));
        let t = transfer(&engine, id).unwrap();
        assert!(flag(&t, "seed_only"));
        assert_eq!(
            t.get("cross_seed_source_id").and_then(Value::as_str),
            Some(f.source.as_str())
        );
    }
    drop(engine);
    drop(f.scratch);
}

#[test]
fn feed_entries_past_the_fetch_budget_wait_for_the_next_pass() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    // One more genuine candidate than the eight downloads a pass allows.
    let mut ids = Vec::new();
    let mut keys = Vec::new();
    for n in 0..9 {
        let files: [(&str, &[u8]); 2] = [("ep.mkv", &f.video), ("info.nfo", &f.nfo)];
        let (bytes, id) = metainfo(NAME, &files, &format!("T{n}"));
        indexer.publish(&format!("c{n}"), &bytes);
        ids.push(id);
        keys.push((format!("g{n}"), format!("c{n}")));
    }
    let items: Vec<Item> = keys
        .iter()
        .map(|(guid, key)| (guid.as_str(), TITLE, key.as_str(), None, None))
        .collect();
    *indexer.feed.lock().unwrap() = rss(&items);
    let engine = open(&f);
    let first = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&first);
    assert_eq!(number(&first, "added"), 8, "{text}");
    assert_eq!(number(&first, "deferred"), 1, "{text}");
    // The feed is not due again, yet the entry it kept is compared.
    let second = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&second);
    assert_eq!(number(&second, "added"), 1, "{text}");
    assert_eq!(number(&second, "deferred"), 0, "{text}");
    assert_eq!(indexer.downloads(), 9);
    wait(|| transfer(&engine, &ids[8]).is_some_and(|t| flag(&t, "ready")));
    let status = engine.cross_seed_status().unwrap();
    let triggers: Vec<_> = status
        .get("added")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|p| p.get("trigger").and_then(Value::as_str))
        .collect();
    assert_eq!(triggers, ["feed"; 9]);
    drop(engine);
    drop(f.scratch);
}

#[test]
fn a_cross_seed_is_hard_linked_and_seeds_after_its_source_is_removed() {
    let indexer = Indexer::open();
    let mut f = fixture(&indexer);
    f.cfg.cross_seed_folders.folder = Some("linked".into());
    // Reordered files under another source tag: each one is the source's.
    let (good, good_id) = metainfo(NAME, &[("info.nfo", &f.nfo), ("ep.mkv", &f.video)], "B");
    // Same name and lengths, other bytes: checked, then left paused.
    let forged = content(f.video.len(), 9);
    let (bad, bad_id) = metainfo(NAME, &[("ep.mkv", &forged), ("info.nfo", &f.nfo)], "C");
    // A file the source lacks would have to be downloaded: refused.
    let extra = content(30, 4);
    let files: [(&str, &[u8]); 3] = [
        ("ep.mkv", &f.video),
        ("info.nfo", &f.nfo),
        ("extra.txt", &extra),
    ];
    let (more, more_id) = metainfo(NAME, &files, "D");
    for (key, bytes) in [("good", &good), ("bad", &bad), ("more", &more)] {
        indexer.publish(key, bytes);
    }
    *indexer.feed.lock().unwrap() = rss(&[
        ("g1", TITLE, "good", None, None),
        ("g2", TITLE, "bad", None, None),
        ("g3", TITLE, "more", None, None),
    ]);
    let engine = open(&f);
    let report = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&report);
    assert_eq!(number(&report, "added"), 2, "{text}");
    assert_eq!(number(&report, "rejected"), 1, "{text}");
    assert!(transfer(&engine, &more_id).is_none());
    wait(|| transfer(&engine, &good_id).is_some_and(|t| flag(&t, "ready")));
    let linked = transfer(&engine, &good_id).unwrap();
    assert!(!flag(&linked, "seed_only") && !flag(&linked, "paused"));
    let folder = linked.get("folder").and_then(Value::as_str);
    assert_eq!(folder, Some("linked"));
    let missing = |t: &Value| {
        let message = t.get("message").and_then(Value::as_str).unwrap_or_default();
        flag(t, "paused") && message.contains("missing")
    };
    wait(|| transfer(&engine, &bad_id).is_some_and(|t| missing(&t)));
    assert!(!flag(&transfer(&engine, &bad_id).unwrap(), "ready"));
    // Each placed file is the source's file itself, never written.
    let data = f.cfg.downloads.data_dir.clone();
    let identity = |file: &fs::Metadata| (file.dev(), file.ino());
    for (name, bytes) in [("ep.mkv", &f.video), ("info.nfo", &f.nfo)] {
        let original = fs::metadata(data.join(&f.source).join(NAME).join(name)).unwrap();
        let path = data.join("linked").join(NAME).join(name);
        let placed = fs::metadata(&path).unwrap();
        assert_eq!(identity(&original), identity(&placed));
        assert_eq!(placed.nlink(), 2);
        assert_eq!(fs::read(&path).unwrap(), *bytes);
    }
    assert!(!data.join("linked").join(NAME).join("extra.txt").exists());
    // The cross-seed keeps its files and seeds once its source is gone.
    engine.remove_transfer(&f.source, true).unwrap();
    // The client retires the transfer, then deletes its folder.
    wait(|| !data.join(&f.source).exists());
    let path = data.join("linked").join(NAME).join("ep.mkv");
    assert_eq!(fs::read(&path).unwrap(), f.video);
    assert!(flag(&transfer(&engine, &good_id).unwrap(), "ready"));
    let status = engine.cross_seed_status().unwrap();
    assert_eq!(status.get("hard_links"), Some(&Value::Bool(true)));
    let sources: Vec<_> = status
        .get("added")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|p| p.get("source_transfer_id").and_then(Value::as_str))
        .collect();
    assert_eq!(sources, [f.source.as_str(); 2]);
    drop(engine);
    drop(f.scratch);
}

/// A whole candidate, and one with a small file the source lacks, from an
/// indexer kept for seeding and cross-seeding only.
fn seed_only_offers(indexer: &Indexer, f: &mut Fixture) -> (String, String) {
    f.cfg.sources[0].options.downloads = false;
    let (whole, whole_id) = metainfo(NAME, &[("info.nfo", &f.nfo), ("ep.mkv", &f.video)], "B");
    let extra = content(30, 4);
    let files: [(&str, &[u8]); 3] = [
        ("ep.mkv", &f.video),
        ("info.nfo", &f.nfo),
        ("extra.txt", &extra),
    ];
    let (more, more_id) = metainfo(NAME, &files, "C");
    indexer.publish("whole", &whole);
    indexer.publish("more", &more);
    *indexer.feed.lock().unwrap() = rss(&[
        ("g1", TITLE, "whole", None, None),
        ("g2", TITLE, "more", None, None),
    ]);
    (whole_id, more_id)
}

/// The source is still read; only the whole candidate is added, and the
/// other is skipped, not rejected.
fn assert_seed_only_pass(engine: &Engine, indexer: &Indexer, more_id: &str) {
    let report = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&report);
    assert_eq!(indexer.downloads(), 2, "{text}");
    assert_eq!(number(&report, "added"), 1, "{text}");
    assert_eq!(number(&report, "skipped"), 1, "{text}");
    assert_eq!(number(&report, "rejected"), 0, "{text}");
    assert!(transfer(engine, more_id).is_none());
    let status = engine.cross_seed_status().unwrap();
    let indexers = status.get("indexers").and_then(Value::as_array).unwrap();
    assert_eq!(indexers[0].get("downloads"), Some(&Value::Bool(false)));
    let skipped = status.get("counts").and_then(|c| c.get("skipped"));
    let reason = skipped.and_then(|s| s.get("downloads_off"));
    assert_eq!(reason.and_then(Value::as_str), Some("1"));
}

#[test]
fn an_indexer_kept_for_seeding_cross_seeds_in_place_only_what_is_here() {
    let indexer = Indexer::open();
    let mut f = fixture(&indexer);
    // Within the extras bound, a file another indexer would download.
    assert!(f.cfg.cross_seed_missing_bytes >= 30);
    let (whole_id, more_id) = seed_only_offers(&indexer, &mut f);
    let engine = open(&f);
    assert_seed_only_pass(&engine, &indexer, &more_id);
    wait(|| transfer(&engine, &whole_id).is_some_and(|t| flag(&t, "ready")));
    assert!(flag(&transfer(&engine, &whole_id).unwrap(), "seed_only"));
    assert_eq!(data_dirs(&f.cfg.downloads.data_dir), 1);
    drop(engine);
    drop(f.scratch);
}

#[test]
fn an_indexer_kept_for_seeding_hard_links_only_what_is_here_for_good() {
    let indexer = Indexer::open();
    let mut f = fixture(&indexer);
    f.cfg.cross_seed_folders.folder = Some("linked".into());
    let (whole_id, more_id) = seed_only_offers(&indexer, &mut f);
    let engine = open(&f);
    assert_seed_only_pass(&engine, &indexer, &more_id);
    wait(|| transfer(&engine, &whole_id).is_some_and(|t| flag(&t, "ready")));
    let state = &f.cfg.downloads.state_dir;
    assert!(state.join(format!("{whole_id}.seedonly")).exists());
    let data = &f.cfg.downloads.data_dir;
    assert!(!data.join("linked").join(NAME).join("extra.txt").exists());
    drop(engine);
    drop(f.scratch);
}

#[test]
fn a_scanned_entry_is_found_by_name_and_seeded_where_it_is() {
    let indexer = Indexer::open();
    let mut f = fixture(&indexer);
    f.cfg.cross_seed_folders.scan = vec!["kept".into()];
    f.cfg.cross_seed_folders.scan_interval_secs = Some(86_400);
    let kept = f.cfg.downloads.data_dir.join("kept");
    // A release another client left there, and one whose file differs.
    let name = "Film.2020.1080p.BluRay.x264";
    let film = content(2 * BLOCK + 5, 6);
    let subtitles = content(50, 7);
    let files: [(&str, &[u8]); 2] = [("film.mkv", &film), ("film.srt", &subtitles)];
    let (release, release_id) = metainfo(name, &files, "S");
    let other = "Film.2020.720p.WEB.x264";
    let (resized, resized_id) = metainfo(other, &[("film.mkv", &content(BLOCK, 8))], "T");
    for (folder, file, bytes) in [
        (name, "film.mkv", &film),
        (name, "film.srt", &subtitles),
        (other, "film.mkv", &content(BLOCK + 1, 8)),
    ] {
        fs::create_dir_all(kept.join(folder)).unwrap();
        fs::write(kept.join(folder).join(file), bytes).unwrap();
    }
    indexer.publish("release", &release);
    indexer.publish("resized", &resized);
    let total = (film.len() + subtitles.len()) as u64;
    let (found, smaller) = ("Film 2020 1080p BluRay x264", "Film 2020 720p WEB x264");
    *indexer.search.lock().unwrap() = rss(&[
        ("k1", found, "release", Some(total), None),
        ("k2", smaller, "resized", None, None),
    ]);
    let scanned = |report: &Value| report.get("scanned_entries").and_then(Value::as_u64);
    let engine = open(&f);
    // One search a pass: the transfer's name and title, then each entry.
    let first = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(scanned(&first), Some(2));
    engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(indexer.downloads(), 0);
    let third = engine.cross_seed_discover(&Run::default()).unwrap();
    let text = json::stringify(&third);
    assert_eq!(number(&third, "added"), 1, "{text}");
    wait(|| transfer(&engine, &release_id).is_some_and(|t| flag(&t, "ready")));
    let seeded = transfer(&engine, &release_id).unwrap();
    assert!(!flag(&seeded, "paused"));
    let folder = seeded.get("folder").and_then(Value::as_str);
    assert_eq!(folder, Some("kept"));
    // The seeded release is searched for too, before the other entry.
    let mut rejected = 0;
    for _ in 0..4 {
        let report = engine.cross_seed_discover(&Run::default()).unwrap();
        rejected += number(&report, "rejected");
    }
    assert_eq!(rejected, 1);
    assert!(transfer(&engine, &resized_id).is_none());
    let path = kept.join(name).join("film.mkv");
    assert_eq!(fs::read(&path).unwrap(), film);
    assert_eq!(fs::metadata(&path).unwrap().nlink(), 1);
    // Listed again, the entry its transfer now holds is left out.
    let again = engine
        .cross_seed_discover(&Run {
            force: true,
            ..Run::default()
        })
        .unwrap();
    assert_eq!(scanned(&again), Some(1));
    let status = engine.cross_seed_status().unwrap();
    let triggers: Vec<_> = status
        .get("added")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|p| p.get("trigger").and_then(Value::as_str))
        .collect();
    assert_eq!(triggers, ["scan"]);
    drop(engine);
    drop(f.scratch);
}

/// How long after a 403 a candidate's `.torrent` is fetched again.
const RETRY: u64 = 6 * 3_600;

/// The candidates waiting to be fetched again, as the status shows them.
fn waiting(engine: &Engine) -> Vec<Value> {
    let status = engine.cross_seed_status().unwrap();
    let retries = status.get("retries").and_then(Value::as_array).unwrap();
    assert_eq!(
        status.get("retries_waiting").and_then(Value::as_u64),
        Some(retries.len() as u64)
    );
    retries.to_vec()
}
/// A time of the status, in Unix seconds.
fn at(value: &Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(Value::as_str)
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| panic!("missing {key} in {}", json::stringify(value)))
}
fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}
/// The latest outcome of the status.
fn latest(engine: &Engine) -> Value {
    let status = engine.cross_seed_status().unwrap();
    status.get("recent").and_then(Value::as_array).unwrap()[0].clone()
}
fn counted(engine: &Engine, result: &str, reason: &str) -> Option<String> {
    let status = engine.cross_seed_status().unwrap();
    let counts = status.get("counts").unwrap();
    text(counts.get(result)?, reason).map(str::to_owned)
}
/// Neither a report nor the status shows the link or its key.
fn no_link(shown: &[String]) {
    for text in shown {
        for leak in ["fixture-secret", "passkey", "/dl/"] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
    }
}

#[test]
fn a_torrent_refused_with_403_is_fetched_again_every_six_hours_until_it_comes() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    let key = "fresh?passkey=fixture-secret";
    let (fresh, fresh_id) = metainfo(NAME, &[("ep.mkv", &f.video), ("info.nfo", &f.nfo)], "B");
    indexer.publish(key, &fresh);
    // A fresh upload whose .torrent the tracker refuses for now. The feed
    // and the searches list it.
    indexer.answer(key, Some(403));
    *indexer.feed.lock().unwrap() = rss(&[("g1", TITLE, key, None, None)]);
    *indexer.search.lock().unwrap() = rss(&[("s1", TITLE, key, None, None)]);
    let engine = open(&f);
    let mut shown = Vec::new();
    let mut pass = |run: &Run| {
        let report = engine.cross_seed_discover(run).unwrap();
        shown.push(json::stringify(&report));
        shown.push(json::stringify(&engine.cross_seed_status().unwrap()));
        report
    };

    let before = mynou::store::now();
    let first = pass(&Run::default());
    let report = json::stringify(&first);
    // The feed fetched it once; the search of the same pass left it alone.
    assert_eq!(indexer.fetched(key), 1, "{report}");
    assert_eq!(number(&first, "searches"), 1, "{report}");
    assert_eq!(number(&first, "deferred"), 2, "{report}");
    assert_eq!(number(&first, "rejected"), 0, "{report}");
    let outcomes = first.get("indexers").and_then(Value::as_array).unwrap()[0]
        .get("outcomes")
        .and_then(Value::as_array)
        .unwrap()
        .to_vec();
    assert_eq!(outcomes.len(), 1, "{report}");
    assert_eq!(text(&outcomes[0], "result"), Some("deferred"));
    assert_eq!(text(&outcomes[0], "reason"), Some("link_refused_retry"));
    let retries = waiting(&engine);
    assert_eq!(retries.len(), 1);
    let retry = &retries[0];
    assert_eq!(text(retry, "indexer"), Some("tracker-b"));
    assert_eq!(text(retry, "trigger"), Some("feed"));
    assert_eq!(text(retry, "source_transfer_id"), Some(f.source.as_str()));
    assert_eq!(retry.get("attempts").and_then(Value::as_u64), Some(1));
    let first_at = at(retry, "first_refused_at");
    assert!(first_at >= before && first_at <= mynou::store::now());
    assert_eq!(at(retry, "next_retry_at"), first_at + RETRY);
    let status = engine.cross_seed_status().unwrap();
    let source = &status.get("indexers").and_then(Value::as_array).unwrap()[0];
    assert_eq!(
        source.get("retries_waiting").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(at(source, "next_retry_at"), first_at + RETRY);
    // The feed remembers the entry: it is no new entry while it waits.
    assert_eq!(
        source.get("remembered_entries").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(text(&latest(&engine), "reason"), Some("link_refused_retry"));

    // Not before its time, not even in a forced pass, which reads the feed
    // and searches again.
    pass(&Run::default());
    pass(&Run {
        force: true,
        ..Run::default()
    });
    engine.cross_seed_age_retries_for_tests(RETRY - 60).unwrap();
    pass(&Run::default());
    assert_eq!(indexer.fetched(key), 1);
    assert_eq!(waiting(&engine).len(), 1);

    // Six hours after it was refused, it is fetched again: refused again,
    // it waits six more hours.
    engine.cross_seed_age_retries_for_tests(60).unwrap();
    let refused = mynou::store::now();
    let second = pass(&Run::default());
    assert_eq!(indexer.fetched(key), 2);
    assert_eq!(number(&second, "retried"), 1);
    assert_eq!(number(&second, "deferred"), 1);
    let retry = &waiting(&engine)[0];
    assert_eq!(retry.get("attempts").and_then(Value::as_u64), Some(2));
    assert_eq!(at(retry, "first_refused_at"), first_at - RETRY);
    assert!(at(retry, "next_retry_at") >= refused + RETRY);
    engine.cross_seed_age_retries_for_tests(RETRY).unwrap();
    pass(&Run::default());
    assert_eq!(indexer.fetched(key), 3);
    let retry = &waiting(&engine)[0];
    assert_eq!(retry.get("attempts").and_then(Value::as_u64), Some(3));
    assert_eq!(
        counted(&engine, "deferred", "link_refused_retry").as_deref(),
        Some("3")
    );

    // Once the tracker gives it, it is added as any candidate.
    indexer.answer(key, None);
    engine.cross_seed_age_retries_for_tests(RETRY).unwrap();
    let added = pass(&Run::default());
    let report = json::stringify(&added);
    assert_eq!(number(&added, "added"), 1, "{report}");
    assert_eq!(number(&added, "retried"), 1, "{report}");
    assert_eq!(indexer.fetched(key), 4);
    assert!(waiting(&engine).is_empty());
    wait(|| transfer(&engine, &fresh_id).is_some_and(|t| flag(&t, "ready")));
    let outcome = latest(&engine);
    assert_eq!(text(&outcome, "result"), Some("added"));
    assert_eq!(text(&outcome, "trigger"), Some("feed"));
    assert_eq!(text(&outcome, "candidate_id"), Some(fresh_id.as_str()));
    let status = engine.cross_seed_status().unwrap();
    let source = &status.get("indexers").and_then(Value::as_array).unwrap()[0];
    assert_eq!(
        source.get("retries_waiting").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(source.get("next_retry_at"), Some(&Value::Null));
    let added = status.get("added").and_then(Value::as_array).unwrap();
    assert_eq!(text(&added[0], "trigger"), Some("feed"));

    // Nothing is asked again.
    engine.cross_seed_age_retries_for_tests(RETRY).unwrap();
    pass(&Run::default());
    assert_eq!(indexer.fetched(key), 4);
    no_link(&shown);
    drop(engine);
    drop(f.scratch);
}

#[test]
fn a_404_ends_the_wait_and_is_never_fetched_again_as_before() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    let (fresh, _) = metainfo(NAME, &[("ep.mkv", &f.video), ("info.nfo", &f.nfo)], "B");
    indexer.publish("fresh", &fresh);
    indexer.answer("fresh", Some(403));
    // The search for the name finds it, and another one that is gone.
    let name = "Show%20S01E01%201080p%20WEB-GRP";
    indexer.queries.lock().unwrap().insert(
        name.into(),
        rss(&[
            ("s1", TITLE, "fresh", None, None),
            ("s2", TITLE, "gone", None, None),
        ]),
    );
    let engine = open(&f);
    let first = engine.cross_seed_discover(&Run::default()).unwrap();
    let report = json::stringify(&first);
    assert_eq!(indexer.fetched("fresh"), 1, "{report}");
    assert_eq!(indexer.fetched("gone"), 1, "{report}");
    // The 404 is given up at once; the 403 waits.
    assert_eq!(number(&first, "rejected"), 1, "{report}");
    assert_eq!(number(&first, "deferred"), 1, "{report}");
    let retries = waiting(&engine);
    assert_eq!(retries.len(), 1);
    assert_eq!(text(&retries[0], "trigger"), Some("completion"));

    // Asked again, it answers 404: it ends as any refusal does.
    indexer.answer("fresh", Some(404));
    engine.cross_seed_age_retries_for_tests(RETRY).unwrap();
    let second = engine.cross_seed_discover(&Run::default()).unwrap();
    let report = json::stringify(&second);
    assert_eq!(indexer.fetched("fresh"), 2, "{report}");
    assert_eq!(number(&second, "retried"), 1, "{report}");
    assert_eq!(number(&second, "rejected"), 1, "{report}");
    assert!(waiting(&engine).is_empty());
    let outcome = latest(&engine);
    assert_eq!(text(&outcome, "result"), Some("rejected"));
    assert_eq!(text(&outcome, "reason"), Some("metainfo_unavailable"));
    assert_eq!(text(&outcome, "trigger"), Some("completion"));
    assert_eq!(
        counted(&engine, "rejected", "metainfo_unavailable").as_deref(),
        Some("2")
    );
    assert_eq!(
        counted(&engine, "deferred", "link_refused_retry").as_deref(),
        Some("1")
    );

    // Neither is fetched again.
    engine.cross_seed_age_retries_for_tests(RETRY).unwrap();
    engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(indexer.fetched("fresh"), 2);
    assert_eq!(indexer.fetched("gone"), 1);
    drop(engine);
    drop(f.scratch);
}

#[test]
fn a_candidate_waiting_for_its_torrent_survives_a_restart() {
    let indexer = Indexer::open();
    let f = fixture(&indexer);
    let key = "fresh?passkey=fixture-secret";
    let (fresh, fresh_id) = metainfo(NAME, &[("ep.mkv", &f.video), ("info.nfo", &f.nfo)], "B");
    indexer.publish(key, &fresh);
    indexer.answer(key, Some(403));
    *indexer.feed.lock().unwrap() = rss(&[("g1", TITLE, key, None, None)]);
    let engine = open(&f);
    engine.cross_seed_discover(&Run::default()).unwrap();
    let before = waiting(&engine);
    assert_eq!(before.len(), 1);
    drop(engine);

    // Reopened, it waits as before, and the feed read again leaves it alone.
    let engine = open(&f);
    let after = waiting(&engine);
    assert_eq!(after, before);
    engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(indexer.fetched(key), 1);

    indexer.answer(key, None);
    engine.cross_seed_age_retries_for_tests(RETRY).unwrap();
    let added = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(number(&added, "added"), 1, "{}", json::stringify(&added));
    assert_eq!(indexer.fetched(key), 2);
    wait(|| transfer(&engine, &fresh_id).is_some_and(|t| flag(&t, "ready")));
    assert!(waiting(&engine).is_empty());
    no_link(&[json::stringify(&engine.cross_seed_status().unwrap())]);
    drop(engine);
    drop(f.scratch);
}

#[test]
fn a_scanned_entry_whose_torrent_is_refused_with_403_is_fetched_again() {
    let indexer = Indexer::open();
    let mut f = fixture(&indexer);
    f.cfg.cross_seed_folders.scan = vec!["kept".into()];
    f.cfg.cross_seed_folders.scan_interval_secs = Some(86_400);
    let kept = f.cfg.downloads.data_dir.join("kept");
    let name = "Film.2020.1080p.BluRay.x264";
    let film = content(2 * BLOCK + 5, 6);
    let (release, release_id) = metainfo(name, &[("film.mkv", &film)], "S");
    fs::create_dir_all(kept.join(name)).unwrap();
    fs::write(kept.join(name).join("film.mkv"), &film).unwrap();
    indexer.publish("release", &release);
    indexer.answer("release", Some(403));
    indexer.queries.lock().unwrap().insert(
        "Film%202020%201080p%20BluRay%20x264".into(),
        rss(&[("k1", "Film 2020 1080p BluRay x264", "release", None, None)]),
    );
    let engine = open(&f);
    // One search a pass: the transfer's name and title, then the entry.
    for _ in 0..3 {
        engine.cross_seed_discover(&Run::default()).unwrap();
    }
    assert_eq!(indexer.fetched("release"), 1);
    let retries = waiting(&engine);
    assert_eq!(retries.len(), 1);
    assert_eq!(text(&retries[0], "trigger"), Some("scan"));
    assert_eq!(retries[0].get("source_transfer_id"), Some(&Value::Null));

    indexer.answer("release", None);
    engine.cross_seed_age_retries_for_tests(RETRY).unwrap();
    let added = engine.cross_seed_discover(&Run::default()).unwrap();
    assert_eq!(number(&added, "added"), 1, "{}", json::stringify(&added));
    assert_eq!(indexer.fetched("release"), 2);
    wait(|| transfer(&engine, &release_id).is_some_and(|t| flag(&t, "ready")));
    let seeded = transfer(&engine, &release_id).unwrap();
    assert_eq!(seeded.get("folder").and_then(Value::as_str), Some("kept"));
    assert!(waiting(&engine).is_empty());
    drop(engine);
    drop(f.scratch);
}
