//! Exclusion scopes, strict requests, storage and how requests follow them.
//! Synthetic titles only.
use super::*;
use crate::{config, pack::SharedFile, store::Store};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let suffix = crate::requesters::digest(&random_bytes::<16>().unwrap());
        let path = std::env::temp_dir().join(format!("mynou-exclusions-{suffix}"));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn request(kind: &str, tmdb_id: Option<u64>, season: u32, episode: u32) -> Request {
    Request {
        kind: kind.into(),
        title: "Fixture Title".into(),
        year: 2024,
        season,
        episode,
        source_path: None,
        source_url: None,
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
        tmdb_id,
    }
}

fn exclusion(scope: Scope, title: &str) -> Exclusion {
    Exclusion {
        scope,
        title: title.into(),
        year: 2024,
        created_at: 1,
    }
}

fn set(scopes: &[Scope]) -> Set {
    Set(Arc::new(
        scopes
            .iter()
            .map(|scope| (*scope, exclusion(*scope, "Fixture Title")))
            .collect(),
    ))
}

fn parse(text: &str) -> Result<ControlRequest> {
    ControlRequest::from_json(&json::parse(text).unwrap())
}

#[test]
fn a_series_covers_every_season_and_episode_and_a_season_its_episodes() {
    let series = set(&[Scope::series(42)]);
    for (season, episode) in [(1, 1), (0, 3), (99, 999)] {
        let covered = series.covering(&request("episode", Some(42), season, episode));
        assert_eq!(covered.unwrap().scope, Scope::series(42));
    }
    assert!(
        series
            .covering(&request("series", Some(42), 0, 0))
            .is_some()
    );
    assert!(
        series
            .covering(&request("series", Some(42), 3, 0))
            .is_some()
    );
    // The same number names another title for films; no identity, no match.
    assert!(series.covering(&request("movie", Some(42), 0, 0)).is_none());
    assert!(series.covering(&request("episode", None, 1, 1)).is_none());
    assert!(
        series
            .covering(&request("episode", Some(43), 1, 1))
            .is_none()
    );

    let season = set(&[Scope::season(42, 2)]);
    assert!(
        season
            .covering(&request("episode", Some(42), 2, 7))
            .is_some()
    );
    assert!(
        season
            .covering(&request("series", Some(42), 2, 0))
            .is_some()
    );
    assert!(
        season
            .covering(&request("episode", Some(42), 1, 7))
            .is_none()
    );
    assert!(
        season
            .covering(&request("series", Some(42), 0, 0))
            .is_none()
    );

    let episode = set(&[Scope::episode(42, 2, 7)]);
    assert!(
        episode
            .covering(&request("episode", Some(42), 2, 7))
            .is_some()
    );
    assert!(
        episode
            .covering(&request("episode", Some(42), 2, 8))
            .is_none()
    );
    assert!(
        episode
            .covering(&request("series", Some(42), 2, 0))
            .is_none()
    );

    let film = set(&[Scope::movie(7)]);
    assert!(film.covering(&request("movie", Some(7), 0, 0)).is_some());
    assert!(film.covering(&request("movie", Some(8), 0, 0)).is_none());
    assert!(film.covering(&request("episode", Some(7), 1, 1)).is_none());

    // The widest exclusion is the one reported.
    let both = set(&[Scope::series(42), Scope::episode(42, 1, 1)]);
    let covered = both.covering(&request("episode", Some(42), 1, 1)).unwrap();
    assert_eq!(covered.scope, Scope::series(42));
}

#[test]
fn a_file_shared_by_episodes_is_excluded_when_any_of_them_is() {
    let directory = Directory::new();
    let mut store = Store::open(&directory.0).unwrap();
    let mut job = store.submit(request("episode", Some(42), 1, 3)).unwrap();
    job.shared_file = Some(SharedFile {
        torrent_id: "a".repeat(40),
        file_path: "Fixture/Fixture.S01E03E04.mkv".into(),
        tmdb_id: 42,
        title: "Fixture Title".into(),
        year: 2024,
        season: 1,
        first_episode: 3,
        last_episode: 4,
        import_path: String::new(),
    });
    assert!(set(&[Scope::episode(42, 1, 4)]).job(&job).is_some());
    assert!(set(&[Scope::episode(42, 1, 3)]).job(&job).is_some());
    assert!(set(&[Scope::season(42, 1)]).job(&job).is_some());
    assert!(set(&[Scope::episode(42, 1, 5)]).job(&job).is_none());
    assert!(set(&[Scope::season(42, 2)]).job(&job).is_none());
    assert!(Set::default().job(&job).is_none());
}

#[test]
fn items_are_read_strictly_with_a_clear_error() {
    let refused = [
        (
            r#"{"action":"add","items":[{"kind":"film","tmdb_id":1}]}"#,
            "kind must be movie, series, season or episode",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie"}]}"#,
            "tmdb_id must be a positive TMDB identity",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":0}]}"#,
            "tmdb_id must be a positive TMDB identity",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1,"season":1}]}"#,
            "a movie takes no season",
        ),
        (
            r#"{"action":"add","items":[{"kind":"series","tmdb_id":1,"season":null}]}"#,
            "a series takes no season",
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
            r#"{"action":"add","items":[{"kind":"season","tmdb_id":1,"season":1,"episode":2}]}"#,
            "only an episode takes an episode number, not a season",
        ),
        (
            r#"{"action":"add","items":[{"kind":"series","tmdb_id":1,"episode":2}]}"#,
            "only an episode takes an episode number, not a series",
        ),
        (
            r#"{"action":"add","items":[{"kind":"episode","tmdb_id":1,"season":1,"episode":0}]}"#,
            "episode must be a number from 1 to 99999",
        ),
        (
            r#"{"action":"add","items":[{"kind":"season","tmdb_id":1,"season":10000}]}"#,
            "season must be a number from 0 to 9999",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1,"note":"x"}]}"#,
            "an item to add holds",
        ),
        (
            r#"{"action":"remove","items":[{"kind":"movie","tmdb_id":1,"title":"x"}]}"#,
            "an item to lift holds",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1,"title":" "}]}"#,
            "title must be a text",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1,"year":10000}]}"#,
            "year must be a number from 0 to 9999",
        ),
        (
            r#"{"action":"exclude","items":[{"kind":"movie","tmdb_id":1}]}"#,
            "action must be add or remove",
        ),
        (r#"{"action":"add","items":[]}"#, "items must hold 1 to 200"),
        (r#"{"action":"add"}"#, "items must be a list"),
        (
            r#"{"action":"add","items":[1]}"#,
            "each item must be a JSON object",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1},{"kind":"movie","tmdb_id":1}]}"#,
            "listed twice",
        ),
        (
            r#"{"action":"add","items":[{"kind":"movie","tmdb_id":1}],"apply":true}"#,
            "holds action and items only",
        ),
    ];
    for (text, expected) in refused {
        let error = parse(text).unwrap_err();
        assert!(error.starts_with("Exclusion: "), "{text}: {error}");
        assert!(error.contains(expected), "{text}: {error}");
    }
    let many: Vec<_> = (1..=201)
        .map(|id| format!(r#"{{"kind":"movie","tmdb_id":{id}}}"#))
        .collect();
    let text = format!(r#"{{"action":"add","items":[{}]}}"#, many.join(","));
    assert!(parse(&text).unwrap_err().contains("1 to 200"));

    let accepted = parse(
        r#"{"action":"add","items":[
            {"kind":"movie","tmdb_id":7,"title":"  Fixture Film ","year":2024},
            {"kind":"series","tmdb_id":42},
            {"kind":"season","tmdb_id":42,"season":0},
            {"kind":"episode","tmdb_id":42,"season":2,"episode":5}]}"#,
    )
    .unwrap();
    assert!(accepted.add);
    assert_eq!(
        accepted
            .items
            .iter()
            .map(|item| item.scope)
            .collect::<Vec<_>>(),
        [
            Scope::movie(7),
            Scope::series(42),
            Scope::season(42, 0),
            Scope::episode(42, 2, 5)
        ]
    );
    assert_eq!(accepted.items[0].title.as_deref(), Some("Fixture Film"));
    assert_eq!(accepted.items[0].year, Some(2024));
    assert_eq!(accepted.items[1].title, None);
    let lifted = parse(r#"{"action":"remove","items":[{"kind":"series","tmdb_id":42}]}"#).unwrap();
    assert!(!lifted.add);
}

#[test]
fn scopes_round_trip_through_keys_json_and_cursors() {
    for scope in [
        Scope::movie(7),
        Scope::series(9_007_199_254_740_991),
        Scope::season(42, 0),
        Scope::season(42, 9999),
        Scope::episode(42, 3, 99_999),
    ] {
        assert_eq!(Scope::from_key(&scope.key()).unwrap(), scope);
        assert_eq!(Scope::from_json(&scope.to_json()).unwrap(), scope);
        assert_eq!(Scope::parse_cursor(&scope.cursor()).unwrap(), scope);
    }
    assert_eq!(Scope::episode(42, 3, 4).cursor(), "episode:42:3:4");
    assert!(Scope::movie(7).to_json().get("season").is_none());
    assert_eq!(
        Scope::season(42, 2)
            .to_json()
            .get("season")
            .and_then(Value::as_u64),
        Some(2)
    );
    // Films come first, then each series followed by its seasons and episodes.
    let mut keys = [
        Scope::episode(42, 1, 1),
        Scope::series(43),
        Scope::movie(99),
        Scope::season(42, 2),
        Scope::series(42),
    ]
    .map(|scope| (scope.key(), scope));
    keys.sort();
    assert_eq!(
        keys.map(|(_, scope)| scope),
        [
            Scope::movie(99),
            Scope::series(42),
            Scope::season(42, 2),
            Scope::episode(42, 1, 1),
            Scope::series(43)
        ]
    );
    for cursor in [
        "",
        "movie",
        "movie:",
        "movie:0",
        "movie:7:1",
        "season:42",
        "episode:42:1:0",
        "film:7",
        "movie:+7",
        "movie:12345678901234567",
    ] {
        assert!(Scope::parse_cursor(cursor).is_err(), "{cursor}");
    }
    let mut key = Scope::movie(7).key();
    key[40] = 1;
    assert!(Scope::from_key(&key).is_err());
}

#[test]
fn page_queries_are_bounded_and_strict() {
    let page = PageQuery::parse("").unwrap();
    assert_eq!((page.title, page.after, page.limit), (None, None, 100));
    let page = PageQuery::parse("limit=2&after=season%3A42%3A1&kind=series&tmdb_id=42").unwrap();
    assert_eq!(page.limit, 2);
    assert_eq!(page.after, Some(Scope::season(42, 1)));
    assert_eq!(page.title, Some(Scope::series(42)));
    for query in [
        "limit=0",
        "limit=201",
        "limit=02",
        "limit=x",
        "after=film:1",
        "kind=movie",
        "tmdb_id=4",
        "kind=season&tmdb_id=4",
        "kind=movie&tmdb_id=0",
        "colour=red",
        "limit=2&limit=3",
        "limit",
    ] {
        assert!(PageQuery::parse(query).is_err(), "{query}");
    }
}

#[test]
fn people_read_what_is_excluded() {
    let cases = [
        (Scope::movie(7), "Fixture Film", "the film Fixture Film"),
        (Scope::series(42), "Fixture Show", "the series Fixture Show"),
        (
            Scope::season(42, 2),
            "Fixture Show",
            "season 2 of Fixture Show",
        ),
        (
            Scope::season(42, 0),
            "Fixture Show",
            "the specials of Fixture Show",
        ),
        (
            Scope::episode(42, 2, 5),
            "Fixture Show",
            "Fixture Show S02E05",
        ),
        (Scope::movie(7), "", "the film TMDB 7"),
    ];
    for (scope, title, text) in cases {
        assert_eq!(exclusion(scope, title).describe(), text);
    }
    let text = refusal(&exclusion(Scope::movie(7), "Fixture Film"));
    assert!(refused(&text));
    assert_eq!(status(&text), 409);
    assert!(text.contains("the film Fixture Film is on the exclusion list"));
    assert_eq!(status("Exclusion: invalid title"), 400);
    assert_eq!(clean_title(" A\u{7}B \n"), "AB");
    assert_eq!(clean_title(&"é".repeat(400)).len(), 512);
}

#[test]
fn exclusions_survive_reopening_and_stay_unsettled_until_requests_follow() {
    let directory = Directory::new();
    let mut store = Exclusions::open(&directory.0, false).unwrap();
    assert_eq!(store.sequence().unwrap(), 0);
    assert!(!store.unsettled());
    assert!(!directory.0.join(INDEX).exists(), "reads create nothing");
    store
        .commit(&[
            (
                Scope::season(42, 2),
                Some(exclusion(Scope::season(42, 2), "Show")),
            ),
            (Scope::movie(7), Some(exclusion(Scope::movie(7), "Film"))),
            (
                Scope::series(42),
                Some(exclusion(Scope::series(42), "Show")),
            ),
            (
                Scope::episode(43, 1, 1),
                Some(exclusion(Scope::episode(43, 1, 1), "")),
            ),
        ])
        .unwrap();
    assert!(store.unsettled());
    let sequence = store.sequence().unwrap();
    drop(store);

    let mut store = Exclusions::open(&directory.0, false).unwrap();
    assert_eq!(store.count(), 4);
    assert!(store.unsettled(), "an interrupted pass is resumed");
    assert_eq!(store.set().get(&Scope::movie(7)).unwrap().title, "Film");
    let (first, next) = store.page(None, None, 3).unwrap();
    assert_eq!(
        first.iter().map(|e| e.scope).collect::<Vec<_>>(),
        [Scope::movie(7), Scope::series(42), Scope::season(42, 2)]
    );
    let (rest, last) = store.page(None, next.as_ref(), 3).unwrap();
    assert_eq!(rest[0].scope, Scope::episode(43, 1, 1));
    assert_eq!(last, None);
    let (one, _) = store.page(Some(&Scope::series(42)), None, 10).unwrap();
    assert_eq!(
        one.iter().map(|e| e.scope).collect::<Vec<_>>(),
        [Scope::series(42), Scope::season(42, 2)]
    );
    assert!(store.page(None, None, 0).is_err());

    // A change after the pass began keeps the store unsettled.
    store.commit(&[(Scope::movie(7), None)]).unwrap();
    assert!(!store.settled(sequence).unwrap());
    assert!(store.unsettled());
    let current = store.sequence().unwrap();
    assert!(store.settled(current).unwrap());
    assert!(!store.unsettled());
    // Lifting what is absent changes nothing.
    store.commit(&[(Scope::movie(404), None)]).unwrap();
    assert!(!store.unsettled());
    drop(store);

    let mut read_only = Exclusions::open(&directory.0, true).unwrap();
    assert_eq!(read_only.count(), 3);
    assert!(!read_only.unsettled());
    let film = exclusion(Scope::movie(8), "Film");
    assert!(read_only.commit(&[(Scope::movie(8), Some(film))]).is_err());
    assert!(read_only.set().get(&Scope::movie(8)).is_none());
}

#[test]
fn only_requests_that_have_not_started_are_cancelled() {
    let directory = Directory::new();
    let mut store = Store::open(&directory.0).unwrap();
    let queued = store.submit(request("movie", Some(7), 0, 0)).unwrap();
    let mut transfer = store.submit(request("movie", Some(8), 0, 0)).unwrap();
    transfer.download_id = Some("b".repeat(40));
    store.update(transfer.clone()).unwrap();
    let cancelled = store.exclude(&queued.id, CANCELLED).unwrap().unwrap();
    assert_eq!(cancelled.state, "cancelled");
    assert_eq!(cancelled.last_error.as_deref(), Some(CANCELLED));
    assert!(lifted(&cancelled));
    assert!(store.exclude(&queued.id, CANCELLED).unwrap().is_none());
    assert!(store.exclude(&transfer.id, CANCELLED).unwrap().is_none());
    assert_eq!(store.get(&transfer.id).unwrap().unwrap().state, "queued");

    let leased = store.submit(request("movie", Some(9), 0, 0)).unwrap();
    let claimed = store
        .claim_filtered(crate::store::now(), 60, |job| Ok(job.id == leased.id))
        .unwrap()
        .unwrap();
    assert!(store.exclude(&leased.id, CANCELLED).unwrap().is_none());
    let lease = claimed.lease_id.unwrap();
    store.release_lease(&leased.id, &lease).unwrap();
    assert!(store.exclude(&leased.id, CANCELLED).unwrap().is_some());
}

fn engine(directory: &Directory) -> Arc<Engine> {
    let mut value = config::default_json();
    value.get_mut("downloads").unwrap().insert("enabled", false);
    let config = config::from_json(&value, &directory.0).unwrap();
    Engine::open_for_management(config).unwrap()
}

fn control(engine: &Engine, add: bool, scope: Scope, title: Option<&str>) -> Value {
    let request = ControlRequest {
        add,
        items: vec![Item {
            scope,
            title: title.map(str::to_owned),
            year: None,
        }],
    };
    engine.exclusion_control(&request).unwrap()
}

fn item(report: &Value, field: &str) -> String {
    report.get("items").and_then(Value::as_array).unwrap()[0]
        .get(field)
        .and_then(Value::as_str)
        .unwrap()
        .to_owned()
}

fn settled(report: &Value, field: &str) -> u64 {
    report
        .get("requests")
        .and_then(|requests| requests.get(field))
        .and_then(Value::as_u64)
        .unwrap()
}

#[test]
fn excluding_cancels_or_holds_requests_and_lifting_brings_them_back() {
    let directory = Directory::new();
    let engine = engine(&directory);
    let (queued, held) = {
        let mut store = lock(&engine.store).unwrap();
        let queued = store.submit(request("episode", Some(42), 1, 1)).unwrap();
        let mut held = store.submit(request("episode", Some(42), 1, 2)).unwrap();
        held.download_id = Some("c".repeat(40));
        store.update(held.clone()).unwrap();
        (queued, held)
    };
    let added = control(&engine, true, Scope::series(42), Some("Fixture Show"));
    assert_eq!(added.get("changed").and_then(Value::as_u64), Some(1));
    assert_eq!(
        (settled(&added, "cancelled"), settled(&added, "held")),
        (1, 1)
    );
    assert_eq!(item(&added, "result"), "added");
    assert_eq!(item(&added, "title"), "Fixture Show");
    assert!(!lock(&engine.exclusions).unwrap().unsettled());
    let job = |id: &str| lock(&engine.store).unwrap().get(id).unwrap().unwrap();
    assert_eq!(job(&queued.id).state, "cancelled");
    assert_eq!(job(&held.id).state, "queued");
    assert_eq!(job(&held.id).download_id, held.download_id);

    // Owners cannot ask again, nor retry, while it is excluded.
    let error = engine
        .submit(request("episode", Some(42), 3, 1))
        .unwrap_err();
    assert!(error.starts_with(REFUSED), "{error}");
    assert!(error.contains("the series Fixture Show"), "{error}");
    assert!(refused(&engine.retry(&queued.id).unwrap_err()));

    // Adding it again changes nothing; a narrower exclusion keeps it after a lift.
    let again = control(&engine, true, Scope::series(42), None);
    assert_eq!(again.get("applied"), Some(&Value::Bool(false)));
    assert_eq!(item(&again, "result"), "unchanged");
    let episode = control(&engine, true, Scope::episode(42, 1, 1), None);
    // A title left out is read from the requests Mynou already holds.
    assert_eq!(item(&episode, "title"), "Fixture Title");
    let lift = control(&engine, false, Scope::series(42), None);
    assert_eq!(settled(&lift, "restored"), 0);
    assert_eq!(job(&queued.id).state, "cancelled");
    let lift = control(&engine, false, Scope::episode(42, 1, 1), None);
    assert_eq!(settled(&lift, "restored"), 1);
    assert_eq!(job(&queued.id).state, "queued");
    assert_eq!(job(&queued.id).last_error, None);
    let absent = control(&engine, false, Scope::episode(42, 1, 1), None);
    assert_eq!(item(&absent, "result"), "absent");

    // A request being worked on waits for the next pass.
    let claimed = {
        let mut store = lock(&engine.store).unwrap();
        let film = store.submit(request("movie", Some(7), 0, 0)).unwrap();
        store
            .claim_filtered(crate::store::now(), 60, |job| Ok(job.id == film.id))
            .unwrap()
            .unwrap()
    };
    let excluded = control(&engine, true, Scope::movie(7), None);
    assert_eq!(settled(&excluded, "deferred"), 1);
    assert!(lock(&engine.exclusions).unwrap().unsettled());
    let lease = claimed.lease_id.clone().unwrap();
    lock(&engine.store)
        .unwrap()
        .release_lease(&claimed.id, &lease)
        .unwrap();
    engine.settle_exclusions_if_needed();
    assert!(!lock(&engine.exclusions).unwrap().unsettled());
    assert_eq!(job(&claimed.id).state, "cancelled");
}
