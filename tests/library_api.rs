//! Authenticated library controls and CLI routing; all services are synthetic and local.
use crate::library_support;

use library_support::*;
use mynou::config;
use mynou::engine::{Engine, lock};
use mynou::json::{self, Value};
use mynou::net::HttpClient;
use mynou::server::Api;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const HD: &str = r#"{"resolutions":[1080,720],"languages":["en"]}"#;
const BASELINE: &str = "Fixture.Movie.2024.720p.WEB-DL.EN";
const BETTER: &str = "Fixture.Movie.2024.1080p.WEB-DL.EN";

struct Server {
    engine: Arc<Engine>,
    origin: String,
    thread: Option<JoinHandle<mynou::Result<()>>>,
}

impl Server {
    fn open(directory: &Path, configuration: &Value) -> Self {
        let engine = Engine::open(config::from_json(configuration, directory).unwrap()).unwrap();
        let api = Api::bind(engine.clone()).unwrap();
        let origin = format!("http://{}", api.address().unwrap());
        Self {
            engine,
            origin,
            thread: Some(thread::spawn(move || api.run())),
        }
    }

    fn call(
        &self,
        method: &str,
        route: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut headers = vec![("Content-Type".into(), "application/json".into())];
        if let Some(token) = token {
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        let bytes = body.map_or_else(Vec::new, |value| json::stringify(value).into_bytes());
        let response = HttpClient::new()
            .without_proxy()
            .with_timeout(Duration::from_secs(5))
            .request(method, &format!("{}{route}", self.origin), &headers, &bytes)
            .unwrap();
        (
            response.status,
            json::parse(std::str::from_utf8(&response.body).unwrap()).unwrap(),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.engine.stopped.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) if !thread::panicking() => {
                    panic!("Library API fixture failed: {error}")
                }
                Err(error) if !thread::panicking() => std::panic::resume_unwind(error),
                _ => {}
            }
        }
    }
}

fn candidate_indexer() -> Indexer {
    Indexer::open(Value::Array(vec![release(
        BETTER,
        2,
        &format!("http://127.0.0.1:1/fixture.torrent?token={DOWNLOAD_SECRET}"),
    )]))
}

fn object(key: &str, value: impl Into<Value>) -> Value {
    let mut body = Value::object();
    body.insert(key, value);
    body
}

#[test]
fn api_exposes_owned_entries_and_requires_explicit_application_of_upgrades() {
    let directory = Directory::new();
    let indexer = candidate_indexer();
    let server = Server::open(&directory.0, &configuration(Some(&indexer), HD));
    let original = local_import(&server.engine, &directory.0, "Fixture Movie");
    let (status, library) = server.call("GET", "/api/library", Some(TOKEN), None);
    assert_eq!(status, 200);
    let entry = &library.get("library").unwrap().as_array().unwrap()[0];
    assert_eq!(
        entry.get("id").and_then(Value::as_str),
        Some(original.id.as_str())
    );
    assert_eq!(entry.get("baseline_required"), Some(&Value::Bool(true)));
    assert_eq!(entry.get("imports_present"), Some(&Value::Bool(true)));
    assert_eq!(entry.get("pending_upgrade_id"), Some(&Value::Null));
    assert!(entry.get("lease_id").is_none());
    assert_redacted(&library);

    let baseline_route = format!("/api/library/{}/baseline", original.id);
    let (status, job) = server.call(
        "POST",
        &baseline_route,
        Some(TOKEN),
        Some(&object("release_title", BASELINE)),
    );
    assert_eq!(status, 200, "{}", json::stringify(&job));
    assert_eq!(
        job.get("release")
            .unwrap()
            .get("title")
            .and_then(Value::as_str),
        Some(BASELINE)
    );
    assert_redacted(&job);
    let before = files(&directory.0);
    let (status, preview) =
        server.call("POST", "/api/upgrades", Some(TOKEN), Some(&Value::object()));
    assert_eq!(status, 200, "{}", json::stringify(&preview));
    assert_eq!(preview.get("apply"), Some(&Value::Bool(false)));
    assert_eq!(preview.get("queued").and_then(Value::as_u64), Some(0));
    assert_eq!(
        preview.get("entries").unwrap().as_array().unwrap()[0]
            .get("action")
            .and_then(Value::as_str),
        Some("upgrade_available")
    );
    assert_eq!(files(&directory.0), before);
    assert_eq!(lock(&server.engine.store).unwrap().list().unwrap().len(), 1);
    assert_redacted(&preview);

    let (status, applied) = server.call(
        "POST",
        "/api/upgrades",
        Some(TOKEN),
        Some(&object("apply", true)),
    );
    assert_eq!(status, 200, "{}", json::stringify(&applied));
    assert_eq!(applied.get("queued").and_then(Value::as_u64), Some(1));
    assert_redacted(&applied);
    let (_, library) = server.call("GET", "/api/library", Some(TOKEN), None);
    let library = library.get("library").unwrap();
    assert_eq!(library.as_array().unwrap().len(), 1);
    let pending = library.as_array().unwrap()[0]
        .get("pending_upgrade_id")
        .unwrap()
        .as_str()
        .unwrap();
    assert_ne!(pending, original.id);
    let child = lock(&server.engine.store)
        .unwrap()
        .get(pending)
        .unwrap()
        .unwrap();
    assert_eq!(child.upgrade_parent.as_deref(), Some(original.id.as_str()));
    assert_eq!(child.state, "queued");
    assert_redacted(library);
}

#[test]
fn api_rejects_malformed_controls_without_modifying_state() {
    let directory = Directory::new();
    let indexer = candidate_indexer();
    let server = Server::open(&directory.0, &configuration(Some(&indexer), HD));
    let original = local_import(&server.engine, &directory.0, "Fixture Movie");
    let baseline_route = format!("/api/library/{}/baseline", original.id);
    let monitor_route = format!("/api/library/{}/monitor", original.id);
    let before = files(&directory.0);
    for (route, bodies) in [
        (
            "/api/upgrades",
            vec![
                Value::Null,
                Value::Array(Vec::new()),
                object("apply", "true"),
                object("unexpected", true),
            ],
        ),
        (
            monitor_route.as_str(),
            vec![
                Value::object(),
                object("enabled", "false"),
                object("enabled", 1_u32),
                object("unexpected", false),
            ],
        ),
        (
            baseline_route.as_str(),
            vec![
                Value::object(),
                object("release_title", ""),
                object("release_title", 42_u32),
                object("release_title", "Another.Movie.2024.720p.EN"),
                object("unexpected", BASELINE),
            ],
        ),
    ] {
        for body in bodies {
            let (status, error) = server.call("POST", route, Some(TOKEN), Some(&body));
            assert_eq!(
                status,
                400,
                "Accepted {route}: {} => {}",
                json::stringify(&body),
                json::stringify(&error)
            );
            assert!(error.get("error").and_then(Value::as_str).is_some());
            assert_redacted(&error);
        }
    }
    assert_eq!(indexer.calls.load(Ordering::Relaxed), 0);
    assert_eq!(files(&directory.0), before);
    assert_eq!(
        lock(&server.engine.store)
            .unwrap()
            .get(&original.id)
            .unwrap()
            .unwrap(),
        original
    );
}

/// One entry of `POST /api/library/adopt`: the film the fixtures use, its
/// file and the release that file came from.
fn adoption(path: &Path, release_title: &str) -> Value {
    let mut request = Value::object();
    request.insert("kind", "movie");
    request.insert("title", "Fixture Movie");
    request.insert("year", 2024_u32);
    request.insert("tmdb_id", 42_u32);
    let mut entry = Value::object();
    entry.insert("request", request);
    entry.insert("path", path.to_str().unwrap());
    entry.insert("release_title", release_title);
    entry
}

fn adopt_body(entries: Vec<Value>, apply: bool) -> Value {
    let mut body = object("entries", Value::Array(entries));
    body.insert("apply", apply);
    body
}

fn actions(report: &Value) -> Vec<String> {
    report
        .get("entries")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry.get("action").and_then(Value::as_str).unwrap().into())
        .collect()
}

#[test]
fn api_adopts_a_library_file_only_when_applied_and_never_touches_it() {
    let directory = Directory::new();
    let indexer = candidate_indexer();
    let server = Server::open(&directory.0, &configuration(Some(&indexer), HD));
    let folder = directory.0.join("library/movies/Fixture Movie (2024)");
    fs::create_dir_all(&folder).unwrap();
    let film = folder.join("Fixture Movie (2024).mp4");
    fs::write(&film, include_bytes!("fixtures/demo.mp4")).unwrap();
    let before = files(&directory.0);
    let entries = vec![adoption(&film, BASELINE)];
    let (status, preview) = server.call(
        "POST",
        "/api/library/adopt",
        Some(TOKEN),
        Some(&adopt_body(entries.clone(), false)),
    );
    assert_eq!(status, 200, "{}", json::stringify(&preview));
    assert_eq!(actions(&preview), ["adoptable"]);
    let entry = &preview.get("entries").unwrap().as_array().unwrap()[0];
    assert_eq!(
        entry.get("profile").and_then(Value::as_str),
        Some("fixture")
    );
    assert_eq!(entry.get("cutoff_reached"), Some(&Value::Bool(false)));
    assert_eq!(preview.get("adopted").and_then(Value::as_u64), Some(0));
    assert_eq!(files(&directory.0), before);
    let jobs = lock(&server.engine.store).unwrap().list().unwrap();
    assert!(jobs.is_empty());

    let (status, applied) = server.call(
        "POST",
        "/api/library/adopt",
        Some(TOKEN),
        Some(&adopt_body(entries.clone(), true)),
    );
    assert_eq!(status, 200, "{}", json::stringify(&applied));
    assert_eq!(actions(&applied), ["adopted"]);
    assert_eq!(applied.get("adopted").and_then(Value::as_u64), Some(1));
    let id = applied.get("entries").unwrap().as_array().unwrap()[0]
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned();
    let job = lock(&server.engine.store)
        .unwrap()
        .get(&id)
        .unwrap()
        .unwrap();
    assert_eq!(job.state, "ready");
    assert_eq!(job.imports, [film.to_str().unwrap()]);
    assert_eq!(job.release.as_ref().unwrap().title, BASELINE);
    assert!(job.monitored);
    assert_eq!(
        fs::read(&film).unwrap(),
        include_bytes!("fixtures/demo.mp4")
    );

    // Adopting the same file again changes nothing.
    let (status, again) = server.call(
        "POST",
        "/api/library/adopt",
        Some(TOKEN),
        Some(&adopt_body(entries, true)),
    );
    assert_eq!(status, 200, "{}", json::stringify(&again));
    assert_eq!(actions(&again), ["already_adopted"]);
    assert_eq!(again.get("adopted").and_then(Value::as_u64), Some(0));
    assert_eq!(lock(&server.engine.store).unwrap().list().unwrap().len(), 1);

    let (_, library) = server.call("GET", "/api/library", Some(TOKEN), None);
    let listed = &library.get("library").unwrap().as_array().unwrap()[0];
    assert_eq!(listed.get("id").and_then(Value::as_str), Some(id.as_str()));
    assert_eq!(listed.get("adopted"), Some(&Value::Bool(true)));
    assert_eq!(listed.get("baseline_required"), Some(&Value::Bool(false)));
    assert_redacted(&library);
    assert_eq!(indexer.calls.load(Ordering::Relaxed), 0);
}

#[test]
fn api_refuses_to_adopt_what_an_upgrade_could_not_safely_replace() {
    let directory = Directory::new();
    let indexer = candidate_indexer();
    let server = Server::open(&directory.0, &configuration(Some(&indexer), HD));
    let movies = directory.0.join("library/movies");
    let folder = movies.join("Fixture Movie (2024)");
    let elsewhere = directory.0.join("elsewhere");
    let season = directory.0.join("library/series/Fixture Show/Season 01");
    for created in [&folder, &elsewhere, &season] {
        fs::create_dir_all(created).unwrap();
    }
    let demo = include_bytes!("fixtures/demo.mp4");
    let film = folder.join("Fixture Movie (2024).mp4");
    let outside = elsewhere.join("Fixture Movie (2024).mp4");
    let in_root = movies.join("Fixture Movie (2024).mp4");
    let not_video = folder.join("Fixture Movie (2024).txt");
    let invalid = folder.join("Fixture Movie (2024) invalid.mp4");
    let double = season.join("Fixture Show - S01E01E02.mp4");
    let single = season.join("Fixture Show - S01E03.mp4");
    for (path, bytes) in [
        (&film, &demo[..]),
        (&outside, &demo[..]),
        (&in_root, &demo[..]),
        (&not_video, &demo[..]),
        (&invalid, &b"not a video"[..]),
        (&double, &demo[..]),
        (&single, &demo[..]),
    ] {
        fs::write(path, bytes).unwrap();
    }
    let linked = directory.0.join("library/movies/Linked Movie (2024)");
    std::os::unix::fs::symlink(&folder, &linked).unwrap();
    let dotted = folder.join("../Fixture Movie (2024)/Fixture Movie (2024).mp4");
    let episode = |path: &Path, number: u32, release_title: &str| {
        let mut request = Value::object();
        request.insert("kind", "episode");
        request.insert("title", "Fixture Show");
        request.insert("season", 1_u32);
        request.insert("episode", number);
        request.insert("tmdb_id", 7_u32);
        let mut entry = Value::object();
        entry.insert("request", request);
        entry.insert("path", path.to_str().unwrap());
        entry.insert("release_title", release_title);
        entry
    };
    let before = files(&directory.0);
    let refused = vec![
        adoption(&outside, BASELINE),
        adoption(&in_root, BASELINE),
        adoption(&folder.join("Missing.mp4"), BASELINE),
        adoption(&not_video, BASELINE),
        adoption(&invalid, BASELINE),
        adoption(&linked.join("Fixture Movie (2024).mp4"), BASELINE),
        adoption(&dotted, BASELINE),
        adoption(&film, "Another.Movie.2024.720p.WEB-DL.EN"),
        adoption(&film, ""),
        episode(&double, 1, "Fixture.Show.S01E01.720p.WEB-DL.EN"),
        episode(&single, 4, "Fixture.Show.S01E04.720p.WEB-DL.EN"),
    ];
    let count = refused.len();
    let (status, report) = server.call(
        "POST",
        "/api/library/adopt",
        Some(TOKEN),
        Some(&adopt_body(refused, true)),
    );
    assert_eq!(status, 200, "{}", json::stringify(&report));
    // A file that is no video at all is refused as damaged: its container
    // cannot be read.
    let mut expected = vec!["refused"; count];
    expected[4] = "damaged";
    assert_eq!(actions(&report), expected);
    for entry in report.get("entries").unwrap().as_array().unwrap() {
        assert!(entry.get("reason").and_then(Value::as_str).is_some());
        assert!(entry.get("job_id").is_none());
    }
    assert_eq!(report.get("adopted").and_then(Value::as_u64), Some(0));
    // A file that names its one episode can be adopted.
    let (status, report) = server.call(
        "POST",
        "/api/library/adopt",
        Some(TOKEN),
        Some(&adopt_body(
            vec![episode(&single, 3, "Fixture.Show.S01E03.720p.WEB-DL.EN")],
            false,
        )),
    );
    assert_eq!(status, 200, "{}", json::stringify(&report));
    assert_eq!(actions(&report), ["adoptable"]);

    // Malformed calls are refused whole.
    let mut with_source = adoption(&film, BASELINE);
    with_source
        .get_mut("request")
        .unwrap()
        .insert("source_path", film.to_str().unwrap());
    let mut without_identity = adoption(&film, BASELINE);
    let Value::Object(request) = without_identity.get_mut("request").unwrap() else {
        panic!("request object")
    };
    request.remove("tmdb_id");
    let mut unknown = adoption(&film, BASELINE);
    unknown.insert("unexpected", true);
    let mut unmonitored = adoption(&film, BASELINE);
    unmonitored.insert("monitored", "false");
    let mut series = adoption(&film, BASELINE);
    series.get_mut("request").unwrap().insert("kind", "series");
    let mut untitled = adoption(&film, BASELINE);
    let Value::Object(fields) = &mut untitled else {
        panic!("entry object")
    };
    fields.remove("release_title");
    let too_many = vec![adoption(&film, BASELINE); 101];
    for body in [
        Value::object(),
        object("entries", Value::Array(Vec::new())),
        adopt_body(too_many, false),
        object("entries", Value::Array(vec![Value::Null])),
        adopt_body(vec![with_source], true),
        adopt_body(vec![without_identity], true),
        adopt_body(vec![unknown], true),
        adopt_body(vec![unmonitored], true),
        adopt_body(vec![series], true),
        adopt_body(vec![untitled], true),
        {
            let mut body = adopt_body(vec![adoption(&film, BASELINE)], true);
            body.insert("apply", "true");
            body
        },
    ] {
        let (status, error) = server.call("POST", "/api/library/adopt", Some(TOKEN), Some(&body));
        assert_eq!(
            status,
            400,
            "Accepted {} => {}",
            json::stringify(&body),
            json::stringify(&error)
        );
        assert!(error.get("error").and_then(Value::as_str).is_some());
    }
    assert_eq!(files(&directory.0), before);
    let jobs = lock(&server.engine.store).unwrap().list().unwrap();
    assert!(jobs.is_empty());
    assert_eq!(indexer.calls.load(Ordering::Relaxed), 0);
}

const OTHER: &str = "Another.Fixture.2024.1080p.WEB-DL.EN";

fn film(path: &Path, title: &str, tmdb_id: u32, release_title: &str) -> Value {
    let mut request = Value::object();
    request.insert("kind", "movie");
    request.insert("title", title);
    request.insert("year", 2024_u32);
    request.insert("tmdb_id", tmdb_id);
    let mut entry = Value::object();
    entry.insert("request", request);
    entry.insert("path", path.to_str().unwrap());
    entry.insert("release_title", release_title);
    entry
}

fn listed(page: &Value) -> Vec<String> {
    let titles = page.get("titles").unwrap().as_array().unwrap();
    titles
        .iter()
        .map(|title| title.get("id").and_then(Value::as_str).unwrap().to_owned())
        .collect()
}

#[test]
fn api_pages_library_titles_with_their_health_and_opens_each_one() {
    let directory = Directory::new();
    let indexer = candidate_indexer();
    let server = Server::open(&directory.0, &configuration(Some(&indexer), HD));
    let mut entries = Vec::new();
    let films = [
        ("Fixture Movie", 42, BASELINE),
        ("Another Fixture", 43, OTHER),
    ];
    for (title, tmdb_id, release) in films {
        let folder = directory.0.join(format!("library/movies/{title} (2024)"));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("{title} (2024).mp4"));
        fs::write(&file, include_bytes!("fixtures/demo.mp4")).unwrap();
        entries.push(film(&file, title, tmdb_id, release));
    }
    let body = adopt_body(entries, true);
    let (status, applied) = server.call("POST", "/api/library/adopt", Some(TOKEN), Some(&body));
    assert_eq!(status, 200, "{}", json::stringify(&applied));
    assert_eq!(actions(&applied), ["adopted", "adopted"]);

    let titles = |query: &str| {
        let route = format!("/api/library/titles{query}");
        let (status, page) = server.call("GET", &route, Some(TOKEN), None);
        assert_eq!(status, 200, "{query}: {}", json::stringify(&page));
        assert_redacted(&page);
        page
    };
    let page = titles("");
    assert_eq!(listed(&page), ["43", "42"]);
    assert_eq!(page.get("total").and_then(Value::as_u64), Some(2));
    let summary = page.get("summary").unwrap();
    assert_eq!(summary.get("movies").and_then(Value::as_u64), Some(2));
    assert_eq!(summary.get("files").and_then(Value::as_u64), Some(2));
    assert!(summary.get("size_bytes").and_then(Value::as_u64).unwrap() > 0);
    let row = &page.get("titles").unwrap().as_array().unwrap()[1];
    for (field, expected) in [
        ("kind", "movie"),
        ("title", "Fixture Movie"),
        ("cutoff", "below"),
        ("health", "upgrade"),
        ("profile", "fixture"),
    ] {
        assert_eq!(
            row.get(field).and_then(Value::as_str),
            Some(expected),
            "{field}"
        );
    }
    for (field, expected) in [("tmdb_id", 42), ("resolution", 720), ("files", 1)] {
        assert_eq!(
            row.get(field).and_then(Value::as_u64),
            Some(expected),
            "{field}"
        );
    }
    assert_eq!(row.get("missing_files").and_then(Value::as_u64), Some(0));
    assert_eq!(row.get("followed"), Some(&Value::Bool(true)));
    assert_eq!(row.get("busy"), Some(&Value::Null));

    assert_eq!(listed(&titles("?q=another")), ["43"]);
    assert_eq!(listed(&titles("?q=2024")), ["43", "42"]);
    assert_eq!(listed(&titles("?resolution=1080")), ["43"]);
    assert_eq!(listed(&titles("?sort=title&order=desc")), ["42", "43"]);
    assert_eq!(listed(&titles("?on_disk=true&followed=true")), ["43", "42"]);
    assert!(listed(&titles("?state=upgrade")).contains(&"42".to_owned()));
    assert!(listed(&titles("?kind=series")).is_empty());
    assert!(listed(&titles("?state=damaged")).is_empty());
    let window = titles("?limit=1&offset=1");
    assert_eq!(listed(&window), ["42"]);
    assert_eq!(window.get("matched").and_then(Value::as_u64), Some(2));
    assert_eq!(window.get("next"), Some(&Value::Null));
    let next = titles("?limit=1").get("next").and_then(Value::as_u64);
    assert_eq!(next, Some(1));
    for query in [
        "?sort=rating",
        "?limit=0",
        "?limit=501",
        "?kind=movie&kind=series",
        "?colour=red",
    ] {
        let route = format!("/api/library/titles{query}");
        let status = server.call("GET", &route, Some(TOKEN), None).0;
        assert_eq!(status, 400, "{query}");
    }

    let (status, title) = server.call("GET", "/api/library/titles/movie/42", Some(TOKEN), None);
    assert_eq!(status, 200, "{}", json::stringify(&title));
    assert_redacted(&title);
    assert_eq!(title.get("state").and_then(Value::as_str), Some("library"));
    let versions = title.get("versions").unwrap().as_array().unwrap();
    assert_eq!(versions.len(), 1);
    let version = &versions[0];
    assert_eq!(
        version.get("release_title").and_then(Value::as_str),
        Some(BASELINE)
    );
    assert_eq!(version.get("present"), Some(&Value::Bool(true)));
    let id: String = version.get("id").and_then(Value::as_str).unwrap().into();
    let history = title.get("history").unwrap().as_array().unwrap();
    assert_eq!(history[0].get("id"), version.get("id"));
    for route in [
        "/api/library/titles/movie/44",
        "/api/library/titles/book/42",
        "/api/library/titles/movie/042",
        "/api/library/titles/movie",
    ] {
        let status = server.call("GET", route, Some(TOKEN), None).0;
        assert_eq!(status, 404, "{route}");
    }
    let route = "/api/library/titles/series/42?season=1";
    assert_eq!(server.call("GET", route, Some(TOKEN), None).0, 400);

    let route = format!("/api/library/{id}/media");
    let (status, media) = server.call("GET", &route, Some(TOKEN), None);
    assert_eq!(status, 200, "{}", json::stringify(&media));
    let file = &media.get("files").unwrap().as_array().unwrap()[0];
    assert!(file.get("error").is_none(), "{}", json::stringify(file));
    assert!(file.get("container").and_then(Value::as_str).is_some());

    // One reviewed change sets the profile of both films; one check reads both.
    let both = r#"[{"kind":"movie","tmdb_id":42},{"kind":"movie","tmdb_id":43}]"#;
    let body = format!(r#"{{"action":"set","titles":{both},"profile":"fixture"}}"#);
    let body = json::parse(&body).unwrap();
    let route = "/api/title-profiles/control";
    let (status, preview) = server.call("POST", route, Some(TOKEN), Some(&body));
    assert_eq!(status, 200, "{}", json::stringify(&preview));
    assert_eq!(preview.get("bind").and_then(Value::as_u64), Some(2));
    let body = json::parse(&format!(r#"{{"action":"start","titles":{both}}}"#)).unwrap();
    let route = "/api/library/check/control";
    let (status, started) = server.call("POST", route, Some(TOKEN), Some(&body));
    assert_eq!(status, 200, "{}", json::stringify(&started));
    let (_, check) = server.call("GET", "/api/library/check", Some(TOKEN), None);
    let scopes = check
        .get("scopes")
        .and_then(Value::as_array)
        .map(<[Value]>::len);
    assert_eq!(scopes, Some(2), "{}", json::stringify(&check));

    // The owner picks a release from a search: it upgrades the film.
    let route = format!("/api/library/{id}/upgrade");
    let wrong = object("candidate_id", "0".repeat(64));
    let status = server.call("POST", &route, Some(TOKEN), Some(&wrong)).0;
    assert_eq!(status, 400);
    let mut request = lock(&server.engine.store)
        .unwrap()
        .get(&id)
        .unwrap()
        .unwrap()
        .request;
    request.source_path = None;
    let body = request.to_json();
    let (status, report) = server.call("POST", "/api/search", Some(TOKEN), Some(&body));
    assert_eq!(status, 200, "{}", json::stringify(&report));
    let candidate = report.get("selected_candidate_id").unwrap().clone();
    let (status, child) = server.call(
        "POST",
        &route,
        Some(TOKEN),
        Some(&object("candidate_id", candidate)),
    );
    assert_eq!(status, 201, "{}", json::stringify(&child));
    assert_redacted(&child);
    assert_eq!(
        child.get("upgrade_parent").and_then(Value::as_str),
        Some(id.as_str())
    );
    assert_eq!(child.get("state").and_then(Value::as_str), Some("queued"));
    let busy = titles("?state=busy");
    assert_eq!(listed(&busy), ["42"]);
    let row = &busy.get("titles").unwrap().as_array().unwrap()[0];
    assert_eq!(row.get("busy").and_then(Value::as_str), Some("upgrade"));
}
