//! The films of the library that were asked for and have no file yet: each
//! shows from its request on, tells where the request stands, and gives way
//! to its version. Synthetic jobs and local files only.
use crate::jobs_state;
use crate::library_support::{Directory, config, movie};
use mynou::{
    engine::{Engine, lock},
    exclusions::ControlRequest,
    json::{self, Value},
    library::TitleQuery,
    store::{self, Job, Request},
    wanted::Availability,
};
use std::{
    fs,
    time::{Duration, Instant},
};

const HD: &str = r#"{"resolutions":[1080,720],"languages":["en"]}"#;
const DAY: u64 = 86_400;

fn film(number: u64, tmdb_id: u64, state: &str) -> Job {
    let request = Request {
        tmdb_id: Some(tmdb_id),
        ..movie(&format!("Invented Film {tmdb_id}"))
    };
    let mut value = Value::object();
    value.insert("id", format!("{number:032x}"));
    value.insert("key", request.canonical_key());
    value.insert("request", request.to_json());
    value.insert("state", state);
    value.insert("progress", Value::Number(0.0));
    value.insert("files", Value::Array(Vec::new()));
    value.insert("imports", Value::Array(Vec::new()));
    for name in ["attempts", "updated_at", "next_attempt_at", "lease_until"] {
        value.insert(name, "0");
    }
    value.insert("created_at", number.to_string());
    Job::from_json(&value).unwrap()
}

/// A film that can be found from `out_at` on.
fn dated(mut film: Job, out_at: u64) -> Job {
    film.availability = Some(Availability {
        at: out_at,
        checked_at: 1,
        basis: "digital".into(),
        theatrical_at: None,
    });
    film
}

fn titles(engine: &Engine, query: &str) -> Value {
    let query = TitleQuery::parse(query).unwrap();
    engine.library_titles(&query).unwrap()
}

fn rows(page: &Value) -> &[Value] {
    page.get("titles").and_then(Value::as_array).unwrap()
}

fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}

fn count(value: &Value, name: &str) -> u64 {
    value.get(name).and_then(Value::as_u64).unwrap()
}

/// Each row's identity with the state of its request.
fn requested(page: &Value) -> Vec<(u64, Option<&str>)> {
    rows(page)
        .iter()
        .map(|row| {
            let state = text(row.get("requested").unwrap(), "state");
            (count(row, "tmdb_id"), state)
        })
        .collect()
}

#[test]
fn a_film_asked_for_is_in_the_library_with_the_state_of_its_request() {
    let directory = Directory::new();
    let config = config(&directory.0, None, HD);
    let soon = store::now() + 30 * DAY;
    let mut retried = film(8, 7008, "failed");
    retried.next_attempt_at = store::now() + DAY;
    let mut grabbed = film(9, 7009, "queued");
    grabbed.download_id = Some("ab".repeat(20));
    // Found, but its disk is full.
    let mut held = film(13, 7013, "queued");
    held.download_id = Some("cd".repeat(20));
    held.last_error = Some(format!("{}: 1 GB free", mynou::disk::WAITING));
    let mut episode = film(10, 7010, "wanted");
    (episode.request.kind, episode.request.season) = ("episode".into(), 1);
    episode.request.episode = 1;
    episode.key = episode.request.canonical_key();
    drop(Engine::open_for_management(config.clone()).unwrap());
    jobs_state::rebuild(
        &config.store_dir,
        &[
            film(1, 7001, "downloading"),
            film(2, 7002, "importing"),
            film(3, 7003, "wanted"),
            dated(film(4, 7004, "wanted"), soon),
            dated(film(5, 7005, "wanted"), DAY),
            film(6, 7006, "failed"),
            film(7, 7007, "cancelled"),
            retried,
            grabbed,
            episode,
            // Given up once, then asked for again: the open request shows.
            film(11, 7011, "cancelled"),
            film(12, 7011, "processing"),
            held,
            // Imported; Plex has not listed it yet.
            film(14, 7014, "scanning"),
            // Its file just arrived in the library's folders.
            film(15, 7015, "imported"),
        ],
    );
    let engine = Engine::open(config).unwrap();
    let page = titles(&engine, "sort=added&order=asc");
    assert_eq!(
        requested(&page),
        [
            (7001, Some("downloading")),
            (7002, Some("importing")),
            (7003, Some("wanted")),
            (7004, Some("upcoming")),
            (7005, Some("wanted")),
            (7006, Some("failed")),
            (7008, Some("wanted")),
            (7009, Some("downloading")),
            (7011, Some("wanted")),
            (7013, Some("waiting")),
            (7014, Some("importing")),
            (7015, Some("importing")),
        ]
    );
    let summary = page.get("summary").unwrap();
    for (name, expected) in [
        ("titles", 12),
        ("movies", 12),
        ("busy", 6),
        ("wanted", 6),
        ("files", 0),
        ("size_bytes", 0),
        ("missing", 0),
        ("missing_files", 0),
        ("upgradable", 0),
    ] {
        assert_eq!(count(summary, name), expected, "{name}");
    }
    let first = &rows(&page)[0];
    for (name, expected) in [
        ("kind", "movie"),
        ("title", "Invented Film 7001"),
        ("busy", "download"),
        ("health", "requested"),
        ("profile", "fixture"),
        ("added_at", "1"),
        ("imported_at", "0"),
    ] {
        assert_eq!(text(first, name), Some(expected), "{name}");
    }
    assert_eq!(first.get("job_id"), Some(&Value::Null));
    assert_eq!(first.get("followed"), Some(&Value::Bool(true)));
    let request = first.get("requested").unwrap();
    assert_eq!(
        text(request, "job_id"),
        Some(format!("{:032x}", 1).as_str())
    );
    assert_eq!(request.get("available_at"), Some(&Value::Null));
    let upcoming = rows(&page)[3].get("requested").unwrap();
    assert_eq!(
        text(upcoming, "available_at"),
        Some(soon.to_string().as_str())
    );

    let ids = |query: &str| -> Vec<u64> {
        let page = titles(&engine, &format!("sort=added&order=asc&{query}"));
        rows(&page)
            .iter()
            .map(|row| count(row, "tmdb_id"))
            .collect()
    };
    assert_eq!(ids("state=busy"), [7001, 7002, 7009, 7013, 7014, 7015]);
    let wanted = [7003, 7004, 7005, 7006, 7008, 7011];
    assert_eq!(ids("state=wanted"), wanted);
    assert!(ids("state=complete").is_empty() && ids("state=missing").is_empty());
    assert!(ids("on_disk=true").is_empty());
    assert_eq!(ids("q=7004"), [7004]);
    // Nothing looks for a film whose request failed for good.
    assert_eq!(ids("followed=false"), [7006]);

    let detail = engine.library_title("movie", "7004", "").unwrap().unwrap();
    assert_eq!(text(&detail, "state"), Some("wanted"));
    let named = detail.get("request").unwrap();
    assert_eq!(text(named, "title"), Some("Invented Film 7004"));
    let row = detail.get("title").unwrap();
    assert_eq!(
        text(row.get("requested").unwrap(), "state"),
        Some("upcoming")
    );
    assert!(
        detail
            .get("versions")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        detail
            .get("history")
            .and_then(Value::as_array)
            .unwrap()
            .len(),
        1
    );
    // Given up: out of the list, its page still tells its story.
    let detail = engine.library_title("movie", "7007", "").unwrap().unwrap();
    assert_eq!(detail.get("title"), Some(&Value::Null));
    assert_eq!(text(&detail, "state"), Some("cancelled"));
}

#[test]
fn a_film_shows_at_once_when_asked_for_and_gives_way_to_its_version() {
    let directory = Directory::new();
    let engine = Engine::open(config(&directory.0, None, HD)).unwrap();
    assert!(rows(&titles(&engine, "")).is_empty());

    // No identity on the catalog: its name and year tell it apart.
    let id = engine.submit(movie("Fixture Movie")).unwrap().remove(0).id;
    let page = titles(&engine, "");
    assert_eq!(rows(&page).len(), 1);
    let row = &rows(&page)[0];
    assert_eq!(text(row.get("requested").unwrap(), "state"), Some("wanted"));
    let key = text(row, "id").unwrap().to_owned();
    let detail = engine.library_title("movie", &key, "").unwrap().unwrap();
    let history = detail.get("history").and_then(Value::as_array).unwrap();
    assert_eq!(text(&history[0], "id"), Some(id.as_str()));

    engine.cancel(&id).unwrap();
    assert!(rows(&titles(&engine, "")).is_empty());

    // From its request to its import, it never leaves the list.
    let source = directory.0.join("fixture.mp4");
    fs::write(&source, include_bytes!("fixtures/demo.mp4")).unwrap();
    let mut request = movie("Fixture Movie");
    request.source_path = Some(source.to_str().unwrap().into());
    let id = engine.submit(request).unwrap().remove(0).id;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let job = lock(&engine.store).unwrap().get(&id).unwrap().unwrap();
        assert_eq!(rows(&titles(&engine, "")).len(), 1, "{}", job.state);
        if job.state == "ready" {
            break;
        }
        assert!(job.state != "failed" && Instant::now() < deadline);
        engine.tick().unwrap();
    }
    let page = titles(&engine, "");
    assert_eq!(rows(&page).len(), 1);
    let row = &rows(&page)[0];
    assert_eq!(text(row, "id"), Some(key.as_str()));
    assert_eq!(row.get("requested"), Some(&Value::Null));
    assert_eq!(count(row, "files"), 1);
    let summary = page.get("summary").unwrap();
    assert_eq!((count(summary, "wanted"), count(summary, "busy")), (0, 0));
    assert_eq!(
        lock(&engine.store).unwrap().library_jobs().unwrap().len(),
        1
    );
}

#[test]
fn an_excluded_film_on_its_way_is_told_as_excluded_and_not_in_progress() {
    let directory = Directory::new();
    let config = config(&directory.0, None, HD);
    drop(Engine::open_for_management(config.clone()).unwrap());
    let mut kept = film(1, 7201, "downloading");
    kept.download_id = Some("ab".repeat(20));
    jobs_state::rebuild(&config.store_dir, &[kept]);
    let engine = Engine::open(config).unwrap();
    assert_eq!(rows(&titles(&engine, "state=busy")).len(), 1);
    let control = json::parse(
        r#"{"action":"add","items":[{"kind":"movie","tmdb_id":7201,"title":"Invented Film"}]}"#,
    )
    .unwrap();
    let control = ControlRequest::from_json(&control).unwrap();
    engine.exclusion_control(&control).unwrap();
    assert!(rows(&titles(&engine, "state=busy")).is_empty());
    assert!(rows(&titles(&engine, "state=wanted")).is_empty());
    let page = titles(&engine, "state=excluded");
    assert_eq!(requested(&page), [(7201, Some("downloading"))]);
    assert_eq!(text(&rows(&page)[0], "excluded"), Some("title"));
}
