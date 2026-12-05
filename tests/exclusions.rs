//! Exclusions through the HTTP API: friends' requests, the owner's requests,
//! series and season packs, jobs and files. Synthetic titles only.
use crate::library_support;
use crate::requester_support;
use crate::series_support;
use library_support::{Directory, TOKEN, files, run_until};
use mynou::{
    engine::{Engine, lock},
    json::{self, Value},
    net::HttpClient,
    server::Api,
    store::Request,
};
use requester_support::{Accounts, enable};
use series_support::{Catalog, episode};
use std::{
    collections::BTreeMap,
    fs,
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::Duration,
};

struct Server {
    engine: Arc<Engine>,
    origin: String,
    thread: Option<JoinHandle<mynou::Result<()>>>,
}

impl Server {
    fn open(engine: Arc<Engine>) -> Self {
        let api = Api::bind(engine.clone()).unwrap();
        let origin = format!("http://{}", api.address().unwrap());
        Self {
            engine,
            origin,
            thread: Some(thread::spawn(move || api.run())),
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
        let headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Authorization".into(), format!("Bearer {TOKEN}")),
        ];
        let body = body.map_or_else(Vec::new, |text| text.as_bytes().to_vec());
        let response = HttpClient::new()
            .without_proxy()
            .with_timeout(Duration::from_secs(10))
            .with_max_body(4_194_304)
            .request(method, &format!("{}{path}", self.origin), &headers, &body)
            .unwrap();
        let value = json::parse(std::str::from_utf8(&response.body).unwrap()).unwrap();
        (response.status, value)
    }

    /// An exclusion change that must succeed.
    fn control(&self, body: &str) -> Value {
        let (status, value) = self.call("POST", "/api/exclusions/control", Some(body));
        assert_eq!(status, 200, "{}", json::stringify(&value));
        value
    }

    fn listed(&self, query: &str) -> Value {
        let (status, value) = self.call("GET", &format!("/api/exclusions{query}"), None);
        assert_eq!(status, 200, "{}", json::stringify(&value));
        value
    }

    /// Each demand of an account by what it asks for: its state and job.
    fn demands(&self, account: &str) -> BTreeMap<String, (String, Option<String>)> {
        let path = format!("/api/requesters/{account}?limit=200");
        let (status, value) = self.call("GET", &path, None);
        assert_eq!(status, 200, "{}", json::stringify(&value));
        value
            .get("demands")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|demand| {
                let request = demand.get("request").unwrap();
                let state = demand.get("state").and_then(Value::as_str).unwrap();
                let job = demand.get("job_id").and_then(Value::as_str);
                (label(request), (state.to_owned(), job.map(str::to_owned)))
            })
            .collect()
    }

    fn job(&self, id: &str) -> mynou::store::Job {
        lock(&self.engine.store).unwrap().get(id).unwrap().unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.engine.stopped.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) if !thread::panicking() => panic!("API fixture failed: {error}"),
                Err(error) if !thread::panicking() => std::panic::resume_unwind(error),
                _ => {}
            }
        }
    }
}

/// "movie 7" or "episode 42 S1E2". A request writes its TMDB identity as a
/// decimal string, like every identifier it holds.
fn label(request: &Value) -> String {
    let number = |name| request.get(name).and_then(Value::as_u64).unwrap_or(0);
    let tmdb = request.get("tmdb_id").and_then(Value::as_str).unwrap();
    match request.get("kind").and_then(Value::as_str).unwrap() {
        "movie" => format!("movie {tmdb}"),
        kind => format!("{kind} {tmdb} S{}E{}", number("season"), number("episode")),
    }
}

fn state<'a>(demands: &'a BTreeMap<String, (String, Option<String>)>, key: &str) -> &'a str {
    &demands[key].0
}

fn count(report: &Value, field: &str) -> u64 {
    report
        .get("requests")
        .and_then(|requests| requests.get(field))
        .and_then(Value::as_u64)
        .unwrap()
}

fn error(reply: &Value) -> &str {
    reply.get("error").and_then(Value::as_str).unwrap()
}

/// A series with two aired seasons of two episodes, and two films.
fn catalog() -> Catalog {
    let catalog = Catalog::open(vec![
        episode(1, 1, Some("2024-01-01"), "First"),
        episode(1, 2, Some("2024-01-08"), "Second"),
    ]);
    catalog.response(
        "/3/tv/42",
        200,
        json::parse(
            r#"{"id":42,"name":"Fixture Series","first_air_date":"2024-01-01",
            "seasons":[{"season_number":0},{"season_number":1},{"season_number":2}]}"#,
        )
        .unwrap(),
    );
    catalog.episodes(
        2,
        vec![
            episode(2, 1, Some("2025-01-01"), "Third"),
            episode(2, 2, Some("2025-01-08"), "Fourth"),
        ],
    );
    for id in [7, 8] {
        let details = format!(r#"{{"id":{id},"runtime":100,"original_language":"en"}}"#);
        catalog.response(
            &format!("/3/movie/{id}"),
            200,
            json::parse(&details).unwrap(),
        );
    }
    catalog
}

#[test]
fn friends_requests_for_excluded_titles_wait_as_excluded_and_return_when_lifted() {
    let directory = Directory::new();
    let accounts = Accounts::open();
    let catalog = catalog();
    let mut config = accounts.config(&directory.0);
    config.catalog = catalog.config(&directory.0).catalog;
    accounts.watchlist(
        "alice",
        vec![
            requester_support::movie(7, "Fixture Movie"),
            requester_support::movie(8, "Other Fixture Movie"),
            requester_support::show(),
        ],
    );
    let server = Server::open(Engine::open_for_management(config).unwrap());
    let engine = server.engine.clone();

    // A film, a season and an episode are excluded before anyone asks.
    let added = server.control(
        r#"{"action":"add","items":[
            {"kind":"movie","tmdb_id":7,"title":"Fixture Movie","year":2024},
            {"kind":"season","tmdb_id":42,"season":2,"title":"Fixture Series"},
            {"kind":"episode","tmdb_id":42,"season":1,"episode":2,"title":"Fixture Series"}]}"#,
    );
    assert_eq!(added.get("changed").and_then(Value::as_u64), Some(3));
    engine.sync_requesters().unwrap();
    enable(&engine, "alice");
    let demands = server.demands("alice");
    assert_eq!(demands.len(), 6, "{demands:?}");
    for key in [
        "movie 7",
        "episode 42 S1E2",
        "episode 42 S2E1",
        "episode 42 S2E2",
    ] {
        assert_eq!(demands[key], ("excluded".into(), None), "{key}");
    }
    for key in ["movie 8", "episode 42 S1E1"] {
        assert_eq!(state(&demands, key), "active", "{key}");
        assert!(demands[key].1.is_some(), "{key}");
    }
    assert_eq!(lock(&engine.store).unwrap().list().unwrap().len(), 2);
    let first = demands["episode 42 S1E1"].1.clone().unwrap();

    // Excluding the whole series cancels the episode that had not started,
    // and the series' title is read from what Mynou already knows.
    let series = server.control(r#"{"action":"add","items":[{"kind":"series","tmdb_id":42}]}"#);
    assert_eq!(count(&series, "cancelled"), 1);
    let job = server.job(&first);
    assert_eq!(job.state, "cancelled");
    assert!(job.last_error.unwrap().starts_with("Excluded:"));
    let demands = server.demands("alice");
    assert_eq!(state(&demands, "episode 42 S1E1"), "excluded");
    assert_eq!(state(&demands, "movie 8"), "active");
    // Neither the owner nor a retry brings it back while it is excluded.
    let (status, reply) = server.call("POST", &format!("/api/jobs/{first}/retry"), None);
    assert_eq!(status, 409, "{}", json::stringify(&reply));
    assert!(error(&reply).contains("the series Fixture Series"));

    let listed = server.listed("");
    assert_eq!(listed.get("total").and_then(Value::as_u64), Some(4));
    let rows = listed.get("exclusions").and_then(Value::as_array).unwrap();
    let summary: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.get("label").and_then(Value::as_str).unwrap().to_owned(),
                row.get("requests").and_then(Value::as_u64).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("the film Fixture Movie".to_owned(), 1),
            ("the series Fixture Series".to_owned(), 4),
            ("season 2 of Fixture Series".to_owned(), 2),
            ("Fixture Series S01E02".to_owned(), 1),
        ]
    );
    assert_eq!(
        rows[0].get("requesters"),
        Some(&Value::Array(vec!["alice".into()]))
    );
    assert_eq!(
        rows[1].get("title").and_then(Value::as_str),
        Some("Fixture Series")
    );
    let only = server.listed("?kind=series&tmdb_id=42");
    assert_eq!(
        only.get("exclusions")
            .and_then(Value::as_array)
            .unwrap()
            .len(),
        3
    );

    // Lifting the series brings its cancelled episode back as it was.
    let lifted = server.control(r#"{"action":"remove","items":[{"kind":"series","tmdb_id":42}]}"#);
    assert_eq!(count(&lifted, "restored"), 1);
    assert_eq!(server.job(&first).state, "queued");
    let demands = server.demands("alice");
    assert_eq!(state(&demands, "episode 42 S1E1"), "active");
    assert_eq!(state(&demands, "episode 42 S1E2"), "excluded");

    // Lifting the rest admits what was asked, without anyone asking again.
    server.control(
        r#"{"action":"remove","items":[
            {"kind":"movie","tmdb_id":7},
            {"kind":"season","tmdb_id":42,"season":2},
            {"kind":"episode","tmdb_id":42,"season":1,"episode":2}]}"#,
    );
    let demands = server.demands("alice");
    for (key, (state, job)) in &demands {
        assert_eq!(state, "active", "{key}");
        assert!(job.is_some(), "{key}");
    }
    assert_eq!(lock(&engine.store).unwrap().list().unwrap().len(), 6);
    assert_eq!(
        server.listed("").get("total").and_then(Value::as_u64),
        Some(0)
    );
}

fn movie(tmdb_id: u64, title: &str) -> Request {
    let mut request = library_support::movie(title);
    request.tmdb_id = Some(tmdb_id);
    request
}

#[test]
fn owner_requests_are_refused_jobs_cancelled_files_kept_and_bad_input_rejected() {
    let directory = Directory::new();
    let config = library_support::config(&directory.0, None, r#"{"resolutions":[1080]}"#);
    let engine = Engine::open(config.clone()).unwrap();

    // A film already in the library, and a partial download, stay untouched.
    let source = directory.0.join("Kept-Film.mp4");
    fs::write(&source, include_bytes!("fixtures/demo.mp4")).unwrap();
    let mut kept = movie(10, "Kept Film");
    kept.source_path = Some(source.to_str().unwrap().into());
    let kept = engine.submit(kept).unwrap().remove(0);
    let kept = run_until(&engine, &kept.id, "ready");
    fs::create_dir_all(&config.downloads.data_dir).unwrap();
    fs::write(config.downloads.data_dir.join("partial.bin"), b"partial").unwrap();
    let library = files(&config.movies_root);
    let downloads = files(&config.downloads.data_dir);
    assert!(!library.is_empty());
    let pending = engine.submit(movie(9, "Pending Film")).unwrap().remove(0);

    let server = Server::open(engine);
    let added = server.control(
        r#"{"action":"add","items":[
            {"kind":"movie","tmdb_id":7,"title":"Fixture Movie"},
            {"kind":"movie","tmdb_id":9,"title":"Pending Film"},
            {"kind":"movie","tmdb_id":10},
            {"kind":"series","tmdb_id":44,"title":"Third Series"},
            {"kind":"season","tmdb_id":42,"season":1,"title":"Fixture Series"},
            {"kind":"episode","tmdb_id":43,"season":1,"episode":3,"title":"Other Series"}]}"#,
    );
    assert_eq!(added.get("applied"), Some(&Value::Bool(true)));
    assert_eq!(count(&added, "cancelled"), 1);
    let rows = added.get("items").and_then(Value::as_array).unwrap();
    let added_only = |row: &Value| row.get("result").and_then(Value::as_str) == Some("added");
    assert!(rows.iter().all(added_only));
    assert_eq!(
        rows[2].get("title").and_then(Value::as_str),
        Some("Kept Film")
    );

    // The pending film is cancelled; the imported one and every file stay.
    let job = server.job(&pending.id);
    assert_eq!(job.state, "cancelled");
    assert!(job.last_error.unwrap().starts_with("Excluded:"));
    assert_eq!(server.job(&kept.id), kept);
    assert_eq!(files(&config.movies_root), library);
    assert_eq!(files(&config.downloads.data_dir), downloads);

    // The owner's own requests for excluded titles are refused with 409.
    for (body, text) in [
        (
            r#"{"kind":"movie","title":"Fixture Movie","year":2024,"tmdb_id":7}"#,
            "the film Fixture Movie",
        ),
        (
            r#"{"kind":"series","title":"Third Series","year":2024,"tmdb_id":44}"#,
            "the series Third Series",
        ),
        (
            r#"{"kind":"episode","title":"Third Series","year":2024,"tmdb_id":44,"season":7,"episode":1}"#,
            "the series Third Series",
        ),
        (
            r#"{"kind":"episode","title":"Fixture Series","year":2024,"tmdb_id":42,"season":1,"episode":5}"#,
            "season 1 of Fixture Series",
        ),
        (
            r#"{"kind":"episode","title":"Other Series","year":2024,"tmdb_id":43,"season":1,"episode":3}"#,
            "Other Series S01E03",
        ),
    ] {
        let (status, reply) = server.call("POST", "/api/jobs", Some(body));
        assert_eq!(status, 409, "{body}: {}", json::stringify(&reply));
        assert!(error(&reply).starts_with("Excluded: "), "{body}");
        assert!(error(&reply).contains(text), "{body}");
    }
    // Other episodes of the same series are not excluded.
    let (status, reply) = server.call(
        "POST",
        "/api/jobs",
        Some(r#"{"kind":"episode","title":"Other Series","year":2024,"tmdb_id":43,"season":1,"episode":4}"#),
    );
    assert_eq!(status, 201, "{}", json::stringify(&reply));
    let (status, _) = server.call("POST", &format!("/api/jobs/{}/retry", pending.id), None);
    assert_eq!(status, 409);

    // Bad requests are refused whole, with a clear error.
    for (body, text) in [
        (
            r#"{"action":"add","items":[{"kind":"film","tmdb_id":1}]}"#,
            "kind must be movie, series, season or episode",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1,"season":1}]}"#,
            "a movie takes no season",
        ),
        (
            r#"{"action":"add","items":[{"kind":"season","tmdb_id":1}]}"#,
            "a season needs its season number",
        ),
        (
            r#"{"action":"add","items":[{"kind":"episode","tmdb_id":1,"season":1}]}"#,
            "an episode needs its episode number",
        ),
        (
            r#"{"action":"add","items":[{"kind":"season","tmdb_id":1,"season":1,"episode":1}]}"#,
            "only an episode takes an episode number",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1,"comment":"x"}]}"#,
            "an item to add holds",
        ),
        (
            r#"{"action":"remove","items":[{"kind":"movie","tmdb_id":7,"title":"x"}]}"#,
            "an item to lift holds",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1},{"kind":"movie","tmdb_id":1}]}"#,
            "listed twice",
        ),
        (r#"{"action":"add","items":[]}"#, "items must hold 1 to 200"),
        (
            r#"{"action":"clear","items":[{"kind":"movie","tmdb_id":1}]}"#,
            "action must be add or remove",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1}],"apply":true}"#,
            "Unexpected request field",
        ),
    ] {
        let (status, reply) = server.call("POST", "/api/exclusions/control", Some(body));
        assert_eq!(status, 400, "{body}");
        assert!(error(&reply).contains(text), "{body}: {}", error(&reply));
    }
    for query in [
        "?limit=0",
        "?limit=201",
        "?after=film:1",
        "?kind=movie",
        "?colour=red",
    ] {
        let (status, _) = server.call("GET", &format!("/api/exclusions{query}"), None);
        assert_eq!(status, 400, "{query}");
    }
    assert_eq!(
        server.listed("").get("total").and_then(Value::as_u64),
        Some(6)
    );

    // Pages follow their cursor; adding twice or lifting what is absent
    // changes nothing.
    let first = server.listed("?limit=4");
    assert_eq!(
        first
            .get("exclusions")
            .and_then(Value::as_array)
            .unwrap()
            .len(),
        4
    );
    let next = first.get("next").and_then(Value::as_str).unwrap();
    let rest = server.listed(&format!("?limit=4&after={}", next.replace(':', "%3A")));
    assert_eq!(
        rest.get("exclusions")
            .and_then(Value::as_array)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(rest.get("next"), Some(&Value::Null));
    let again = server.control(r#"{"action":"add","items":[{"kind":"movie","tmdb_id":7}]}"#);
    assert_eq!(again.get("applied"), Some(&Value::Bool(false)));
    let absent = server.control(r#"{"action":"remove","items":[{"kind":"movie","tmdb_id":5}]}"#);
    let rows = absent.get("items").and_then(Value::as_array).unwrap();
    assert_eq!(
        rows[0].get("result").and_then(Value::as_str),
        Some("absent")
    );

    // Lifting requeues what the exclusion cancelled; files are still untouched.
    let lifted = server.control(r#"{"action":"remove","items":[{"kind":"movie","tmdb_id":9}]}"#);
    assert_eq!(count(&lifted, "restored"), 1);
    let job = server.job(&pending.id);
    assert_eq!((job.state.as_str(), job.last_error), ("queued", None));
    assert_eq!(files(&config.movies_root), library);
    drop(server);

    // Exclusions survive a restart.
    let reopened = Server::open(Engine::open(config).unwrap());
    let listed = reopened.listed("");
    assert_eq!(listed.get("total").and_then(Value::as_u64), Some(5));
    let (status, _) = reopened.call(
        "POST",
        "/api/jobs",
        Some(r#"{"kind":"movie","title":"Fixture Movie","year":2024,"tmdb_id":7}"#),
    );
    assert_eq!(status, 409);
}

#[test]
fn followed_series_and_season_packs_leave_excluded_episodes_out() {
    let directory = Directory::new();
    let catalog = Catalog::open(vec![
        episode(1, 1, Some("2024-01-01"), "First"),
        episode(1, 2, Some("2024-01-08"), "Second"),
        episode(1, 3, Some("2024-01-15"), "Third"),
    ]);
    let config = catalog.config(&directory.0);
    let server = Server::open(Engine::open(config).unwrap());
    let engine = server.engine.clone();
    server.control(
        r#"{"action":"add","items":[
            {"kind":"episode","tmdb_id":42,"season":1,"episode":2,"title":"Fixture Series"}]}"#,
    );

    // A followed series requests every aired episode but the excluded one.
    let record = engine
        .track_series(&series_support::request(), false, false)
        .unwrap();
    assert_eq!(record.get("submitted").and_then(Value::as_u64), Some(2));
    let requested = |engine: &Engine| {
        let mut numbers: Vec<_> = lock(&engine.store)
            .unwrap()
            .list()
            .unwrap()
            .iter()
            .filter(|job| job.state != "cancelled")
            .map(|job| (job.request.season, job.request.episode))
            .collect();
        numbers.sort();
        numbers
    };
    assert_eq!(requested(&engine), [(1, 1), (1, 3)]);

    // A season pack maps every file, but brings only what is not excluded.
    let route = format!("/api/series/{}/packs", series_support::id(&record));
    let pack = r#"{"source_url":"https://provider.invalid/pack.torrent","episodes":[
        {"season":1,"episode":1,"file_path":"Pack/01.mkv"},
        {"season":1,"episode":2,"file_path":"Pack/02.mkv"}]}"#;
    let (status, reply) = server.call("POST", &route, Some(pack));
    assert_eq!(status, 200, "{}", json::stringify(&reply));
    let left = reply.get("excluded").and_then(Value::as_array).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].get("episode").and_then(Value::as_u64), Some(2));
    let jobs = reply.get("jobs").and_then(Value::as_array).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(requested(&engine), [(1, 1), (1, 3)]);

    // With the whole season excluded, nothing is left for a pack to bring,
    // and the episodes that had not started are cancelled.
    let season =
        server.control(r#"{"action":"add","items":[{"kind":"season","tmdb_id":42,"season":1}]}"#);
    assert_eq!(count(&season, "cancelled"), 2);
    assert!(requested(&engine).is_empty());
    let (status, reply) = server.call("POST", &route, Some(pack));
    assert_eq!(status, 409, "{}", json::stringify(&reply));
    assert!(error(&reply).contains("season 1 of Fixture Series"));

    // Lifting both brings the cancelled episodes back; the next pass of the
    // series requests the one that was never asked for.
    server.control(
        r#"{"action":"remove","items":[
            {"kind":"season","tmdb_id":42,"season":1},
            {"kind":"episode","tmdb_id":42,"season":1,"episode":2}]}"#,
    );
    assert_eq!(requested(&engine), [(1, 1), (1, 3)]);
    engine
        .track_series(&series_support::request(), false, false)
        .unwrap();
    assert_eq!(requested(&engine), [(1, 1), (1, 2), (1, 3)]);
}
