//! The release calendar over HTTP: its window, the episodes of the tracked
//! series and the films in the library or asked for, each with its state.
//! Synthetic records only; the catalog is off, so nothing is asked of it.
use crate::api_support::{Reply, Server};
use crate::jobs_state;
use crate::library_support::Directory;
use crate::series_support::record_id;
use mynou::{
    config::{self, Config},
    date,
    engine::Engine,
    json::{self, Value},
    numbering::EpisodeNumber,
    series::{Episode, Plan, Record, SeriesStore},
    store::{Job, Request},
    wanted::Availability,
};
use std::collections::BTreeMap;

const DAY: u64 = 86_400;

fn config(directory: &Directory) -> Config {
    let mut value = config::default_json();
    value.insert("listen", "127.0.0.1:0");
    value.get_mut("downloads").unwrap().insert("enabled", false);
    let config = config::from_json(&value, &directory.0).unwrap();
    assert!(!config.catalog.enabled);
    config
}

/// The day `offset` days from today.
fn day(offset: i64) -> String {
    date::add(&date::today(), offset).unwrap()
}

/// The start of that day, in Unix seconds.
fn start(offset: i64) -> u64 {
    u64::try_from(date::day(&day(offset)).unwrap()).unwrap() * DAY
}

fn request(kind: &str, title: &str, tmdb_id: u64, number: (u32, u32)) -> Request {
    Request {
        kind: kind.into(),
        title: title.into(),
        year: 2026,
        season: number.0,
        episode: number.1,
        source_path: None,
        source_url: None,
        tmdb_id: Some(tmdb_id),
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
    }
}

/// A tracked series whose episode `n` airs on the day of `airs[n - 1]`, or
/// has no date.
fn series(id: u64, tmdb_id: u64, title: &str, monitored: bool, airs: &[Option<i64>]) -> Record {
    let episodes: Vec<Episode> = airs
        .iter()
        .zip(1..)
        .map(|(offset, number)| Episode {
            catalog_id: Some(tmdb_id * 1_000 + u64::from(number)),
            season: 1,
            episode: number,
            title: format!("Part {number}"),
            air_date: offset.map(day),
            runtime_minutes: None,
        })
        .collect();
    let anchors = episodes
        .iter()
        .map(|episode| {
            let number = EpisodeNumber {
                season: episode.season,
                episode: episode.episode,
            };
            (episode.catalog_id.unwrap(), number)
        })
        .collect();
    Record {
        id: record_id(id),
        plan: Plan {
            request: request("series", title, tmdb_id, (0, 0)),
            episodes,
        },
        monitored,
        include_specials: false,
        start_date: None,
        excluded: Default::default(),
        revision: 1,
        created_at: 1,
        updated_at: 1,
        checked_at: 1,
        next_check_at: u64::MAX / 2,
        last_error: None,
        anchors,
        numbering: BTreeMap::new(),
    }
}

/// A job of `state` for `request`.
fn job(number: u64, request: Request, state: &str) -> Job {
    let mut value = Value::object();
    value.insert("id", format!("{number:032x}"));
    value.insert("key", request.canonical_key());
    value.insert("request", request.to_json());
    value.insert("state", state);
    value.insert("progress", Value::Number(0.0));
    value.insert("files", Value::Array(Vec::new()));
    value.insert("imports", Value::Array(Vec::new()));
    for name in [
        "attempts",
        "created_at",
        "updated_at",
        "next_attempt_at",
        "lease_until",
    ] {
        value.insert(name, "0");
    }
    value.insert("created_at", number.to_string());
    Job::from_json(&value).unwrap()
}

fn film(number: u64, tmdb_id: u64, state: &str, dates: Option<(i64, &str, Option<i64>)>) -> Job {
    let mut job = job(
        number,
        request(
            "movie",
            &format!("Invented Film {tmdb_id}"),
            tmdb_id,
            (0, 0),
        ),
        state,
    );
    job.availability = dates.map(|(out, basis, cinema)| Availability {
        at: start(out),
        checked_at: start(-30),
        basis: basis.into(),
        theatrical_at: cinema.map(start),
    });
    job
}

fn episode(number: u64, tmdb_id: u64, title: &str, episode: u32, state: &str) -> Job {
    job(
        number,
        request("episode", title, tmdb_id, (1, episode)),
        state,
    )
}

/// A server over the given series and jobs.
fn open(directory: &Directory, records: Vec<Record>, jobs: &[Job]) -> Server {
    let config = config(directory);
    drop(Engine::open_for_management(config.clone()).unwrap());
    SeriesStore::seed_for_tests(&config.store_dir, records).unwrap();
    jobs_state::rebuild(&config.store_dir, jobs);
    Server::open(config)
}

fn get(server: &Server, route: &str) -> Reply {
    server.call("GET", route, &[], "")
}

fn calendar(server: &Server, from: i64, to: i64) -> Value {
    let reply = get(
        server,
        &format!("/api/calendar/days?from={}&to={}", day(from), day(to)),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.no_secrets();
    json::parse(&reply.body).unwrap()
}

fn items(value: &Value) -> &[Value] {
    value.get("items").and_then(Value::as_array).unwrap()
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

#[test]
fn a_calendar_window_is_validated_before_anything_is_read() {
    let directory = Directory::new();
    let server = open(&directory, Vec::new(), &[]);
    for route in [
        "/api/calendar/days",
        "/api/calendar/days?from=2026-12-01",
        "/api/calendar/days?to=2026-12-31",
        "/api/calendar/days?from=2026-11-30&to=2027-01-11",
        "/api/calendar/days?from=2026-12-31&to=2026-12-01",
        "/api/calendar/days?from=2026-02-30&to=2026-03-02",
        "/api/calendar/days?from=2026-12-01&to=2026-12-31&kind=movie",
        "/api/calendar/days?from=2026-12-01&from=2026-12-02&to=2026-12-31",
    ] {
        let reply = get(&server, route);
        assert_eq!(reply.status, 400, "{route}: {}", reply.body);
        assert!(json::parse(&reply.body).unwrap().get("error").is_some());
    }
    // Six weeks hold the grid of any month; an empty store has nothing on it.
    let reply = get(&server, "/api/calendar/days?from=2026-11-30&to=2027-01-10");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let value = json::parse(&reply.body).unwrap();
    assert!(items(&value).is_empty());
    assert_eq!(
        (
            text(&value, "from"),
            text(&value, "to"),
            text(&value, "until")
        ),
        ("2026-11-30", "2027-01-10", "2027-01-10")
    );
    assert_eq!(value.get("truncated"), Some(&Value::Bool(false)));
}

#[test]
fn episodes_sit_on_their_air_dates_with_the_state_of_their_jobs() {
    let directory = Directory::new();
    let followed = series(
        1,
        42,
        "Invented Series",
        true,
        &[
            Some(-10),
            Some(-3),
            Some(-2),
            Some(-1),
            Some(5),
            None,
            Some(30),
        ],
    );
    let quiet = series(2, 43, "Quiet Series", false, &[Some(-5)]);
    let mut grabbed = episode(3, 42, "Invented Series", 2, "queued");
    grabbed.download_id = Some("ab".repeat(20));
    let jobs = [
        episode(1, 42, "Invented Series", 1, "cancelled"),
        episode(2, 42, "Invented Series", 1, "ready"),
        grabbed,
        episode(4, 42, "Invented Series", 3, "wanted"),
    ];
    let server = open(&directory, vec![followed, quiet], &jobs);
    let value = calendar(&server, -20, 20);
    let seen: Vec<_> = items(&value)
        .iter()
        .map(|item| {
            let number = item.get("episode").and_then(Value::as_u64).unwrap();
            (
                text(item, "date").to_owned(),
                text(item, "title"),
                number,
                text(item, "state"),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (day(-10), "Invented Series", 1, "library"),
            (day(-5), "Quiet Series", 1, "missing"),
            (day(-3), "Invented Series", 2, "downloading"),
            (day(-2), "Invented Series", 3, "wanted"),
            (day(-1), "Invented Series", 4, "missing"),
            (day(5), "Invented Series", 5, "upcoming"),
        ]
    );
    let first = &items(&value)[0];
    assert_eq!(text(first, "kind"), "episode");
    assert_eq!(text(first, "episode_title"), "Part 1");
    assert_eq!(text(first, "series_id"), record_id(1));
    // The library version tells the state, not the request cancelled before it.
    assert_eq!(text(first, "job_id"), format!("{:032x}", 2));
    assert_eq!(first.get("tmdb_id").and_then(Value::as_u64), Some(42));
    assert_eq!(first.get("season").and_then(Value::as_u64), Some(1));
    assert_eq!(first.get("monitored"), Some(&Value::Bool(true)));
    assert_eq!(items(&value)[1].get("monitored"), Some(&Value::Bool(false)));
    assert_eq!(items(&value)[4].get("job_id"), Some(&Value::Null));
    // The episode without an air date is counted, not placed.
    let undated = value.get("undated").unwrap();
    assert_eq!(undated.get("episodes").and_then(Value::as_u64), Some(1));
    assert_eq!(undated.get("series").and_then(Value::as_u64), Some(0));
    // A narrower window holds only its days.
    let week = calendar(&server, 0, 6);
    assert_eq!(items(&week).len(), 1);
    assert_eq!(text(&items(&week)[0], "date"), day(5));
}

#[test]
fn films_sit_on_the_day_they_come_out_and_on_their_cinema_release() {
    let directory = Directory::new();
    let jobs = [
        // In the library: out on a digital release four days ago.
        film(1, 7001, "ready", Some((-4, "digital", Some(-60)))),
        // Asked for, not out yet; in cinemas ten days ago.
        film(2, 7002, "wanted", Some((15, "physical", Some(-10)))),
        // Out, sought, and one on its way.
        film(3, 7003, "wanted", Some((-1, "theatrical", None))),
        film(4, 7004, "downloading", Some((-2, "tv", None))),
        // Given up: not on the calendar.
        film(5, 7005, "cancelled", Some((3, "digital", None))),
        // In the library without dates, and a series Mynou does not track.
        film(6, 7006, "ready", None),
        episode(7, 44, "Untracked Series", 1, "ready"),
        episode(8, 44, "Untracked Series", 2, "ready"),
    ];
    let server = open(&directory, Vec::new(), &jobs);
    let value = calendar(&server, -20, 20);
    let seen: Vec<_> = items(&value)
        .iter()
        .map(|item| {
            let tmdb = item.get("tmdb_id").and_then(Value::as_u64).unwrap();
            (
                text(item, "date").to_owned(),
                tmdb,
                text(item, "event"),
                text(item, "state"),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (day(-10), 7002, "cinema", "upcoming"),
            (day(-4), 7001, "release", "library"),
            (day(-2), 7004, "release", "downloading"),
            (day(-1), 7003, "release", "wanted"),
            (day(15), 7002, "release", "upcoming"),
        ]
    );
    let soon = &items(&value)[4];
    for (name, expected) in [
        ("kind", "movie"),
        ("title", "Invented Film 7002"),
        ("basis", "physical"),
        ("release_date", &day(15)),
        ("cinema_date", &day(-10)),
        ("job_id", &format!("{:032x}", 2)),
    ] {
        assert_eq!(text(soon, name), expected, "{name}");
    }
    assert_eq!(soon.get("year").and_then(Value::as_u64), Some(2026));
    let undated = value.get("undated").unwrap();
    assert_eq!(undated.get("films").and_then(Value::as_u64), Some(1));
    assert_eq!(undated.get("series").and_then(Value::as_u64), Some(1));
}
