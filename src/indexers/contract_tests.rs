//! Independently authored synthetic contracts for the ten direct sources of a
//! private replacement manifest, published only by alias. Each contract keeps
//! the source's protocol family, parameter names, authentication placement and
//! response fields; hosts, paths, accounts and credentials stay private. Every
//! request goes to a loopback fixture: no provider is contacted.
use crate::{
    config::{self, Config, Source},
    integrations,
    json::{self, Value},
    store::Request,
};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Item fields of the bearer-authenticated filter API shared by three sources.
const FILTER_API: &str = r#"{"results":"data","title":"attributes.name","url":"attributes.download_link","seeders":"attributes.seeders","size":"attributes.size","details":"attributes.details_link","tmdb_id":"attributes.tmdb_id","info_hash":"attributes.info_hash","params":{"query":"name","kind":"","year":"","season":"seasonNumber","episode":"episodeNumber","absolute":"","api_key":"","tmdb_id":"tmdbId"},"fixed_params":{"perPage":"100","sortField":"created_at","sortDirection":"desc"}}"#;
/// A flat JSON search API keyed by a query parameter.
const FLAT_API: &str = r#"{"results":"results","title":"title","url":"download","seeders":"seeders","size":"size","details":"details","tmdb_id":"tmdbid","info_hash":"infohash","params":{"kind":"","year":"","episode":"ep","absolute":"","tmdb_id":"tmdbid"},"fixed_params":{"limit":"100"}}"#;

#[derive(Clone, Copy, PartialEq)]
enum Family {
    Filter,
    Flat,
    Torznab,
}

const CONTRACTS: [(&str, Family); 10] = [
    ("source-01", Family::Filter),
    ("source-02", Family::Filter),
    ("source-03", Family::Filter),
    ("source-04", Family::Torznab),
    ("source-05", Family::Torznab),
    ("source-06", Family::Torznab),
    ("source-07", Family::Flat),
    ("source-08", Family::Torznab),
    ("source-09", Family::Torznab),
    ("source-10", Family::Torznab),
];

const TOKEN_SOURCE: &str = "source-03";
const TOKEN: &str = r#"{"use_token":"1"}"#;
const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

struct Directory(std::path::PathBuf);
impl Directory {
    fn new(alias: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let p = std::env::temp_dir().join(format!(
            "mynou-contract-{alias}-{}",
            crate::crypto::random_bytes::<8>()
                .unwrap()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        Self(p)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Reply = (u16, String, Vec<u8>);
/// Answers each request with the next queued reply (404 when none is left) and
/// records its request line and headers.
struct Fixture {
    url: String,
    heads: Arc<Mutex<Vec<String>>>,
    replies: Arc<Mutex<Vec<Reply>>>,
}
/// Whether a request head accepts any media type as a fallback.
fn accepts_any(head: &str) -> bool {
    head.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("accept:") && line.contains("*/*")
    })
}
impl Fixture {
    fn new() -> Self {
        Self::serving(false)
    }
    /// Like a site that refuses with HTTP 406 any request that does not
    /// accept every media type, whatever reply is queued.
    fn picky() -> Self {
        Self::serving(true)
    }
    fn serving(picky: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let heads = Arc::new(Mutex::new(Vec::new()));
        let replies: Arc<Mutex<Vec<Reply>>> = Arc::new(Mutex::new(Vec::new()));
        let (log, queue) = (heads.clone(), replies.clone());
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
                let refused = picky && !accepts_any(&head);
                log.lock().unwrap().push(head);
                let (status, headers, body) = {
                    let mut queue = queue.lock().unwrap();
                    if refused {
                        (406, String::new(), Vec::new())
                    } else if queue.is_empty() {
                        (404, String::new(), Vec::new())
                    } else {
                        queue.remove(0)
                    }
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Fixture\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .and_then(|()| stream.write_all(&body));
            }
        });
        Self {
            url,
            heads,
            replies,
        }
    }
    fn reply(&self, status: u16, headers: &str, body: impl Into<Vec<u8>>) {
        self.replies
            .lock()
            .unwrap()
            .push((status, headers.into(), body.into()));
    }
    fn requests(&self) -> usize {
        self.heads.lock().unwrap().len()
    }
    fn last(&self) -> String {
        self.heads
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

fn configuration(alias: &str, family: Family, url: &str, dir: &Directory) -> Config {
    let mut v = config::default_json();
    v.insert("listen", "127.0.0.1:0");
    v.get_mut("downloads").unwrap().insert("enabled", false);
    let mut source = Value::object();
    source.insert("id", alias);
    source.insert("name", alias);
    source.insert("url", format!("{url}/api"));
    match family {
        Family::Filter => {
            // The bearer token is the only credential; no API key is sent.
            source.insert("kind", "json");
            source.insert("api_key_env", "MYNOU_ABSENT_CONTRACT_FIXTURE_KEY_336");
            let mut auth = Value::object();
            auth.insert("method", "bearer");
            auth.insert("token_env", "MYNOU_TEST_SECRET_B");
            source.insert("authentication", auth);
            let mut mapping = json::parse(FILTER_API).unwrap();
            if alias == TOKEN_SOURCE {
                // That source's current downloads spend a freeleech token.
                mapping.insert("download_params", json::parse(TOKEN).unwrap());
            }
            source.insert("mapping", mapping);
        }
        Family::Flat => {
            source.insert("kind", "json");
            source.insert("api_key_env", "MYNOU_TEST_SECRET_A");
            source.insert("mapping", json::parse(FLAT_API).unwrap());
        }
        Family::Torznab => {
            source.insert("kind", "torznab");
            source.insert("api_key_env", "MYNOU_TEST_SECRET_A");
        }
    }
    v.insert("indexers", Value::Array(vec![source]));
    config::from_json(&v, &dir.0).unwrap()
}

fn movie() -> Request {
    Request {
        kind: "movie".into(),
        title: "Fixture Movie".into(),
        year: 2024,
        season: 0,
        episode: 0,
        tmdb_id: Some(603),
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
        source_path: None,
        source_url: None,
    }
}
fn episode() -> Request {
    Request {
        kind: "episode".into(),
        title: "Fixture Show".into(),
        season: 2,
        episode: 5,
        tmdb_id: Some(1399),
        ..movie()
    }
}

/// `(title, download path, details id)` rendered in the family's format.
fn listing(family: Family, url: &str, items: &[(&str, &str, u32)]) -> Vec<u8> {
    let field = |key: &str, value: Value| (key.to_owned(), value);
    match family {
        Family::Torznab => {
            let mut body = String::from(
                r#"<?xml version="1.0"?><rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>"#,
            );
            for (title, path, id) in items {
                body.push_str(&format!(
                    "<item><title>{title}</title><guid>{url}/details/{id}</guid><comments>{url}/details/{id}</comments>\
                     <enclosure url=\"{url}{path}\" length=\"1048576\" type=\"application/x-bittorrent\"/>\
                     <torznab:attr name=\"seeders\" value=\"7\"/><torznab:attr name=\"tmdbid\" value=\"603\"/>\
                     <torznab:attr name=\"infohash\" value=\"{HASH}\"/></item>"
                ));
            }
            body.push_str("</channel></rss>");
            body.into_bytes()
        }
        Family::Filter | Family::Flat => {
            let rows: Vec<Value> = items
                .iter()
                .map(|(title, path, id)| {
                    let fields = if family == Family::Filter {
                        vec![
                            field("name", (*title).into()),
                            field("download_link", format!("{url}{path}").into()),
                            field("details_link", format!("{url}/details/{id}").into()),
                            field("seeders", 7_u32.into()),
                            field("size", 1_048_576_u32.into()),
                            field("tmdb_id", 603_u32.into()),
                            field("info_hash", HASH.into()),
                        ]
                    } else {
                        vec![
                            field("title", (*title).into()),
                            field("download", format!("{url}{path}").into()),
                            field("details", format!("{url}/details/{id}").into()),
                            field("seeders", "7".into()),
                            field("size", "1048576".into()),
                            field("tmdbid", "603".into()),
                            field("infohash", HASH.into()),
                        ]
                    };
                    let mut item = Value::object();
                    for (key, value) in fields {
                        item.insert(&key, value);
                    }
                    if family == Family::Filter {
                        let mut row = Value::object();
                        row.insert("attributes", item);
                        row
                    } else {
                        item
                    }
                })
                .collect();
            let mut v = Value::object();
            v.insert(
                if family == Family::Filter {
                    "data"
                } else {
                    "results"
                },
                Value::Array(rows),
            );
            json::stringify(&v).into_bytes()
        }
    }
}
fn empty(family: Family, url: &str) -> Vec<u8> {
    listing(family, url, &[])
}
fn malformed(family: Family) -> Vec<u8> {
    match family {
        Family::Torznab => b"<?xml version=\"1.0\"?><rss><channel><item>".to_vec(),
        _ => br#"{"data":[{"attributes":"#.to_vec(),
    }
}

fn health(c: &Config) -> Value {
    super::report(&c.sources)
        .get("sources")
        .unwrap()
        .as_array()
        .unwrap()[0]
        .clone()
}
fn last_parse(c: &Config) -> Option<bool> {
    match health(c).get("last_parse") {
        Some(Value::Bool(b)) => Some(*b),
        _ => None,
    }
}
fn accepted(report: &Value) -> Vec<String> {
    report
        .get("accepted")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|c| c.get("title").and_then(Value::as_str).unwrap().to_owned())
        .collect()
}
fn source(c: &Config) -> &Source {
    &c.sources[0]
}
fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// Request parameters and credential placement expected by each family.
fn expect_request(family: Family, head: &str, expected: &[&str], absent: &[&str]) {
    let line = head.lines().next().unwrap();
    for part in expected {
        assert!(line.contains(part), "{part} missing from {line}");
    }
    for part in absent {
        assert!(!line.contains(part), "{part} unexpected in {line}");
    }
    let bearer = format!("Bearer {}", std::env::var("MYNOU_TEST_SECRET_B").unwrap());
    match family {
        Family::Filter => {
            assert!(head.contains(&bearer), "missing bearer token");
            assert!(!line.contains("apikey="));
        }
        Family::Flat | Family::Torznab => {
            assert!(line.contains("apikey="), "missing API key in {line}");
            assert!(!head.to_ascii_lowercase().contains("authorization:"));
        }
    }
}

fn no_secrets(v: &Value) {
    let text = json::stringify(v);
    for name in ["MYNOU_TEST_SECRET_A", "MYNOU_TEST_SECRET_B"] {
        let value = std::env::var(name).unwrap();
        assert!(!text.contains(&value), "{name} leaked");
    }
}

fn contract(alias: &str, family: Family) {
    let dir = Directory::new(alias);
    let f = Fixture::new();
    let c = configuration(alias, family, &f.url, &dir);
    let url = f.url.clone();

    // Movie search: identifiers and roles follow the contract; only the
    // release with the requested identity is a candidate.
    f.reply(
        200,
        "",
        listing(
            family,
            &url,
            &[
                ("Fixture Movie 2024 1080p WEB-DL x264-GRP", "/dl/1", 1),
                ("Other Film 2024 1080p WEB-DL x264-GRP", "/dl/2", 2),
            ],
        ),
    );
    let report = integrations::search_report(&c, &movie()).unwrap();
    assert_eq!(
        accepted(&report),
        ["Fixture Movie 2024 1080p WEB-DL x264-GRP"],
        "{alias}"
    );
    no_secrets(&report);
    let (movie_expected, movie_absent): (&[&str], &[&str]) = match family {
        Family::Filter => (
            &["tmdbId=603", "perPage=100", "sortField=created_at"],
            &["name=", "seasonNumber=", "episodeNumber="],
        ),
        Family::Flat => (&["tmdbid=603", "limit=100"], &["q=", "season=", "ep="]),
        Family::Torznab => (&["t=movie", "q=Fixture%20Movie"], &["season=", "ep="]),
    };
    expect_request(family, &f.last(), movie_expected, movie_absent);
    assert_eq!(last_parse(&c), Some(true), "{alias}");

    // Episode search sends the season and episode numbers.
    f.reply(
        200,
        "",
        listing(
            family,
            &url,
            &[("Fixture Show S02E05 1080p WEB-DL x264-GRP", "/dl/3", 3)],
        ),
    );
    let report = integrations::search_report(&c, &episode()).unwrap();
    assert_eq!(
        accepted(&report),
        ["Fixture Show S02E05 1080p WEB-DL x264-GRP"],
        "{alias}"
    );
    let (episode_expected, episode_absent): (&[&str], &[&str]) = match family {
        Family::Filter => (
            &["seasonNumber=2", "episodeNumber=5", "tmdbId=1399"],
            &["name="],
        ),
        Family::Flat => (&["season=2", "ep=5", "tmdbid=1399"], &["q="]),
        Family::Torznab => (&["t=tvsearch", "q=Fixture%20Show", "season=2", "ep=5"], &[]),
    };
    expect_request(family, &f.last(), episode_expected, episode_absent);

    // An empty answer parses and selects nothing; a malformed one is a parse
    // failure, never a release.
    f.reply(200, "", empty(family, &url));
    let report = integrations::search_report(&c, &movie()).unwrap();
    assert!(accepted(&report).is_empty(), "{alias}");
    assert_eq!(last_parse(&c), Some(true), "{alias}");
    f.reply(200, "", malformed(family));
    let _ = integrations::search_report(&c, &movie());
    assert_eq!(last_parse(&c), Some(false), "{alias}");

    // The newest-entries read used by feed watching and cross-seed discovery.
    f.reply(
        200,
        "",
        listing(
            family,
            &url,
            &[
                ("Fixture Movie 2024 2160p WEB-DL x265-GRP", "/dl/4", 4),
                ("Fixture Show S02E06 1080p WEB-DL x264-GRP", "/dl/5", 5),
            ],
        ),
    );
    let poll = integrations::poll_feed(source(&c), deadline()).unwrap();
    assert_eq!((poll.entries.len(), poll.skipped), (2, 0), "{alias}");
    let (feed_expected, feed_absent): (&[&str], &[&str]) = match family {
        Family::Filter => (&["sortDirection=desc", "perPage=100"], &["name="]),
        Family::Flat => (&["limit=100"], &["q="]),
        Family::Torznab => (&["t=search"], &["q="]),
    };
    expect_request(family, &f.last(), feed_expected, feed_absent);

    // Cross-seed completion search: the name alone, with size and hash.
    f.reply(
        200,
        "",
        listing(
            family,
            &url,
            &[("Fixture Show S02E06 1080p WEB-DL x264-GRP", "/dl/5", 5)],
        ),
    );
    let offers = integrations::offers_before(
        source(&c),
        Some("Fixture Show S02E06 1080p WEB-DL x264-GRP"),
        deadline(),
    )
    .unwrap();
    assert_eq!(offers.len(), 1, "{alias}");
    assert_eq!(
        (offers[0].size, offers[0].info_hash.as_deref()),
        (Some(1_048_576), Some(HASH))
    );
    let query = match family {
        Family::Filter => "name=Fixture%20Show%20S02E06",
        _ => "q=Fixture%20Show%20S02E06",
    };
    expect_request(family, &f.last(), &[query], &["tmdb", "season"]);

    // Details lookup by release name: one details page, TMDB ID and hash.
    f.reply(
        200,
        "",
        listing(
            family,
            &url,
            &[("Fixture.Movie.2024.1080p.WEB-DL.x264-GRP", "/dl/6", 6)],
        ),
    );
    let details = integrations::details_before(
        source(&c),
        "Fixture Movie 2024 1080p WEB-DL x264-GRP",
        deadline(),
    )
    .unwrap();
    assert_eq!(details.len(), 1, "{alias}");
    assert_eq!(details[0].details, format!("{url}/details/6"));
    assert_eq!(details[0].tmdb_ids, ["603"]);
    assert_eq!(details[0].info_hashes, [HASH]);
    let token = if alias == TOKEN_SOURCE {
        "?use_token=1"
    } else {
        ""
    };
    let enclosure = format!("{url}/dl/6{token}");
    assert_eq!(details[0].enclosure.as_deref(), Some(&*enclosure));

    // Authenticated metainfo: same origin, no redirects, failures rejected.
    f.reply(200, "", b"d4:infod4:name1:xee".to_vec());
    let body = integrations::indexer_metainfo_before(source(&c), &enclosure, deadline()).unwrap();
    assert_eq!(body, b"d4:infod4:name1:xee");
    // The enclosure carries any query credential itself; only the header
    // authentication is added.
    let head = f.last();
    assert!(head.starts_with(&format!("GET /dl/6{token} ")), "{alias}");
    assert_eq!(
        head.contains("Authorization: Bearer "),
        family == Family::Filter,
        "{alias}"
    );
    for (status, headers) in [(302, "Location: /elsewhere\r\n"), (404, ""), (500, "")] {
        f.reply(status, headers, Vec::new());
        let before = f.requests();
        assert!(
            integrations::indexer_metainfo_before(source(&c), "/dl/7", deadline()).is_err(),
            "{alias} {status}"
        );
        assert_eq!(f.requests(), before + 1, "{alias} {status}");
    }
    // A link on another origin is fetched without the source's credentials;
    // a request the source builds never leaves its origin.
    let other = Fixture::new();
    other.reply(200, "", b"d4:infod4:name1:yee".to_vec());
    let link = format!("{}/dl/8?key=link", other.url);
    let body = integrations::indexer_metainfo_before(source(&c), &link, deadline()).unwrap();
    assert_eq!(body, b"d4:infod4:name1:yee", "{alias}");
    let head = other.last().to_ascii_lowercase();
    assert!(head.starts_with("get /dl/8?key=link "), "{alias}");
    assert!(!head.contains("authorization:"), "{alias}");
    assert!(!head.contains("cookie:"), "{alias}");
    let before = (f.requests(), other.requests());
    let error = super::fetch(source(&c), &link, "text/plain", deadline()).unwrap_err();
    assert_eq!(
        before,
        (f.requests(), other.requests()),
        "{alias}: foreign origin contacted"
    );
    let moved = "Indexer: request origin changed from 127.0.0.1 port ";
    assert!(error.starts_with(moved), "{error}");
    assert!(!error.contains("/dl/"), "{error}");
    assert!(!error.contains("key="), "{error}");
    let row = health(&c);
    assert_eq!(
        row.get("last_error").and_then(Value::as_str),
        Some("origin_rejected"),
        "{alias}"
    );

    // Denial never falls back to an anonymous request and leaks nothing.
    f.reply(401, "", Vec::new());
    let _ = integrations::search_report(&c, &movie());
    let row = health(&c);
    assert_eq!(
        row.get("last_error").and_then(Value::as_str),
        Some("authentication_rejected"),
        "{alias}"
    );
    no_secrets(&row);

    // A 429 rests the source for its Retry-After delay without another request.
    f.reply(429, "Retry-After: 120\r\n", Vec::new());
    let _ = integrations::search_report(&c, &movie());
    let before = f.requests();
    f.reply(200, "", empty(family, &url));
    let _ = integrations::search_report(&c, &movie());
    assert!(integrations::poll_feed(source(&c), deadline()).is_err());
    assert_eq!(f.requests(), before, "{alias}: rested source contacted");
    assert_eq!(
        health(&c).get("last_error").and_then(Value::as_str),
        Some("rate_limited"),
        "{alias}"
    );
}

#[test]
fn every_direct_source_contract_holds_against_its_synthetic_fixture() {
    for (alias, family) in CONTRACTS {
        contract(alias, family);
    }
}

#[test]
fn a_download_link_on_another_host_follows_its_redirects() {
    let dir = Directory::new("redirects");
    let f = Fixture::new();
    let c = configuration("source-01", Family::Filter, &f.url, &dir);
    let fetch = |url: &str| integrations::indexer_metainfo_before(source(&c), url, deadline());
    let cause = || {
        let failure = health(&c).get("last_failure").cloned().unwrap();
        failure
            .get("cause")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    // A link on another host goes out without the source's bearer token.
    // That host moves it within itself, then to a third host.
    let mirror = Fixture::new();
    let files = Fixture::new();
    let link = format!("{}/dl/1?key=link", mirror.url);
    let moved = format!("Location: {}/torrent/1\r\n", files.url);
    mirror.reply(302, "Location: file/1\r\n", Vec::new());
    mirror.reply(307, &moved, Vec::new());
    files.reply(200, "", b"d4:infod4:name1:xee".to_vec());
    assert_eq!(fetch(&link).unwrap(), b"d4:infod4:name1:xee");
    assert_eq!(mirror.requests(), 2);
    assert!(mirror.last().starts_with("GET /dl/file/1 "));
    let head = files.last().to_ascii_lowercase();
    assert!(head.starts_with("get /torrent/1 "), "{head}");
    assert!(!head.contains("authorization:"), "{head}");
    assert_eq!(f.requests(), 0);
    assert_eq!(
        health(&c).get("last_status").and_then(Value::as_u64),
        Some(200)
    );

    // A link that keeps moving is given up at the limit, named as such.
    for _ in 0..6 {
        mirror.reply(302, "Location: /dl/1\r\n", Vec::new());
    }
    let error = fetch(&link).unwrap_err();
    assert_eq!(error, "Indexer: network request failed");
    assert_eq!(mirror.requests(), 2 + 6);
    assert_eq!(cause().as_deref(), Some("redirect_limit"));
    // No answer was used: no status is reported for it.
    assert_eq!(health(&c).get("last_status"), Some(&Value::Null));

    // On the source's own origin, where its bearer token goes, a redirect,
    // as to a login page, is refused at once and named as such.
    f.reply(302, "Location: /login\r\n", Vec::new());
    let error = fetch("/dl/2").unwrap_err();
    assert_eq!(error, "Indexer: network request failed");
    assert_eq!(f.requests(), 1);
    assert_eq!(cause().as_deref(), Some("redirect_refused"));
    no_secrets(&health(&c));
}

#[test]
fn a_site_that_refuses_unlisted_media_types_still_answers_every_request() {
    // Against a site that answers HTTP 406 unless a request accepts any
    // media type, and serves its files under generic types, searches, feed
    // reads and downloads of each family are answered all the same.
    for (alias, family) in [
        ("source-01", Family::Filter),
        ("source-07", Family::Flat),
        ("source-04", Family::Torznab),
    ] {
        let dir = Directory::new(alias);
        let f = Fixture::picky();
        let c = configuration(alias, family, &f.url, &dir);
        let title = "Fixture Movie 2024 1080p WEB-DL x264-GRP";
        let listed = listing(family, &f.url, &[(title, "/dl/1", 1)]);
        let plain = "Content-Type: text/plain\r\n";
        f.reply(200, plain, listed.clone());
        let report = integrations::search_report(&c, &movie()).unwrap();
        assert_eq!(accepted(&report), [title], "{alias}");
        f.reply(200, plain, listed);
        let poll = integrations::poll_feed(source(&c), deadline()).unwrap();
        assert_eq!(poll.entries.len(), 1, "{alias}");

        // A download link served as plain bytes is answered as it is.
        let metainfo = b"d4:infod4:name1:xee".to_vec();
        let bytes = "Content-Type: application/octet-stream\r\n";
        f.reply(200, bytes, metainfo.clone());
        let link = format!("{}/dl/1", f.url);
        let body = integrations::indexer_metainfo_before(source(&c), &link, deadline());
        assert_eq!(body.unwrap(), metainfo, "{alias}");
        assert!(f.last().contains("Accept: application/x-bittorrent, "));
        // A page in its place is answered too: the metainfo parser that
        // checks every download, not the media type, refuses it.
        f.reply(200, "Content-Type: text/html\r\n", "<html></html>");
        let page = integrations::indexer_metainfo_before(source(&c), &link, deadline());
        assert!(crate::torrent::candidate_layout(&page.unwrap()).is_err());
        let heads = f.heads.lock().unwrap().clone();
        assert!(heads.iter().all(|head| accepts_any(head)), "{alias}");

        // A request that names one media type only is what the site refuses.
        let strict = "application/x-bittorrent";
        let (error, status) = super::fetch_link(source(&c), &link, strict, deadline()).unwrap_err();
        assert_eq!(error, "Indexer: response rejected", "{alias}");
        assert_eq!(status, Some(406), "{alias}");
        assert_eq!(
            health(&c).get("last_status").and_then(Value::as_u64),
            Some(406)
        );
    }
}

#[test]
fn links_may_leave_the_source_origin_but_never_for_plain_http() {
    use super::{Scope, reachable};
    let url = |s: &str| crate::net::parse_url(s).unwrap();
    let home = url("https://api.example/api");
    let elsewhere = url("https://www.example/download/7?passkey=secret");
    assert!(reachable(&home, &elsewhere, Scope::Link).is_ok());
    let error = reachable(&home, &elsewhere, Scope::Source).unwrap_err();
    assert_eq!(
        error,
        "Indexer: request origin changed from api.example to www.example"
    );
    let plain = url("http://www.example/download/7?passkey=secret");
    let error = reachable(&home, &plain, Scope::Link).unwrap_err();
    assert_eq!(
        error,
        "Indexer: download link on www.example uses HTTP while api.example uses HTTPS"
    );
    // A port or a scheme alone is another origin too.
    let port = url("https://api.example:8443/api");
    let error = reachable(&home, &port, Scope::Source).unwrap_err();
    assert_eq!(
        error,
        "Indexer: request origin changed from api.example to api.example port 8443"
    );
    let scheme = url("http://api.example/api");
    let error = reachable(&home, &scheme, Scope::Source).unwrap_err();
    assert_eq!(error, "Indexer: request scheme changed on api.example");
    // A plain HTTP source may link to HTTPS.
    assert!(reachable(&scheme, &elsewhere, Scope::Link).is_ok());
    assert!(reachable(&home, &home, Scope::Source).is_ok());
}

#[test]
fn a_network_failure_reports_its_phase_and_cause_without_text() {
    let dir = Directory::new("failure");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let c = configuration("source-04", Family::Torznab, &url, &dir);
    let server = thread::spawn(move || {
        let mut held = None;
        for n in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                head.push(byte[0]);
            }
            // The first request gets a closed connection, the second no
            // answer at all: its connection stays open until the test ends.
            if n == 1 {
                held = Some(stream);
            }
        }
        held
    });
    let api = format!("{url}/api");
    let fetch = |deadline: Instant| super::fetch(source(&c), &api, "text/plain", deadline);
    let code = |row: &Value, key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    let number = |row: &Value, key: &str| row.get(key).and_then(Value::as_u64).unwrap();

    let error = fetch(deadline()).unwrap_err();
    assert_eq!(error, "Indexer: network request failed");
    let closed = health(&c).get("last_failure").cloned().unwrap();
    assert_eq!(code(&closed, "phase").as_deref(), Some("headers"));
    assert_eq!(code(&closed, "cause").as_deref(), Some("closed"));
    assert!(number(&closed, "after_ms") < number(&closed, "timeout_ms"));
    assert!(number(&closed, "timeout_ms") <= 5_000);

    let error = fetch(Instant::now() + Duration::from_millis(400)).unwrap_err();
    assert_eq!(error, "Indexer: network request failed");
    let late = health(&c).get("last_failure").cloned().unwrap();
    assert_eq!(code(&late, "phase").as_deref(), Some("headers"));
    assert_eq!(code(&late, "cause").as_deref(), Some("deadline"));
    assert!(number(&late, "timeout_ms") <= 400);
    assert!(number(&late, "after_ms") >= number(&late, "timeout_ms") - 50);
    // Codes and numbers only: no address, path or message.
    let row = json::stringify(&health(&c));
    for text in ["127.0.0.1", "/api", "Unable", "connection"] {
        assert!(!row.contains(text), "{row}");
    }
    drop(server.join().unwrap());
}

#[test]
fn the_health_of_a_source_tells_its_last_success_failures_in_a_row_and_cooldown() {
    let dir = Directory::new("health");
    let f = Fixture::new();
    let c = configuration("source-04", Family::Torznab, &f.url, &dir);
    let api = format!("{}/api", f.url);
    let fetch = || super::fetch(source(&c), &api, "text/plain", deadline());
    let succeeded = |row: &Value| {
        row.get("last_success_at")
            .and_then(Value::as_str)
            .and_then(|at| at.parse::<u64>().ok())
    };
    let streak = |row: &Value| row.get("consecutive_failures").and_then(Value::as_u64);

    // Before any request: no success yet, nothing failed, no cooldown.
    let row = health(&c);
    assert_eq!(row.get("last_success_at"), Some(&Value::Null));
    assert_eq!(streak(&row), Some(0));
    assert_eq!(row.get("cooldown_secs"), Some(&Value::Null));

    let before = crate::store::now();
    f.reply(200, "", b"fixture".to_vec());
    fetch().unwrap();
    let first = succeeded(&health(&c)).unwrap();
    assert!(first >= before && first <= crate::store::now());

    // Failures count in a row and leave the last success as it was.
    f.reply(500, "", Vec::new());
    f.reply(503, "", Vec::new());
    assert!(fetch().is_err() && fetch().is_err());
    let row = health(&c);
    assert_eq!(streak(&row), Some(2));
    assert_eq!(succeeded(&row), Some(first));
    assert_eq!(row.get("cooldown_secs"), Some(&Value::Null));

    // A success ends the streak.
    f.reply(200, "", b"fixture".to_vec());
    fetch().unwrap();
    assert_eq!(streak(&health(&c)), Some(0));

    // A 429 rests the source: its cooldown counts down from Retry-After.
    f.reply(429, "Retry-After: 120\r\n", Vec::new());
    assert!(fetch().is_err());
    let row = health(&c);
    assert_eq!(streak(&row), Some(1));
    let cooldown = row.get("cooldown_secs").and_then(Value::as_u64).unwrap();
    assert!((115..=120).contains(&cooldown), "{cooldown}");
    assert_eq!(
        super::cooldown(source(&c)).map(|wait| wait.as_secs() <= 120),
        Some(true)
    );
    no_secrets(&row);
}
