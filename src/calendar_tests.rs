//! Windows, states and entries of the release calendar, on synthetic jobs
//! and series.
use super::*;
use crate::{series::Plan, store::Request};

const NOW: u64 = 2_000_000_000;

fn at(day: &str) -> u64 {
    u64::try_from(date::day(day).unwrap()).unwrap() * DAY
}

fn window(from: &str, to: &str) -> Window {
    Window::parse(&format!("from={from}&to={to}")).unwrap()
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

#[test]
fn a_window_is_one_day_to_six_weeks_of_valid_days() {
    let month = Window::parse("from=2026-11-30&to=2027-01-10").unwrap();
    assert_eq!(
        (month.from.as_str(), month.to.as_str()),
        ("2026-11-30", "2027-01-10")
    );
    assert!(month.holds("2026-12-31") && month.holds("2027-01-10") && !month.holds("2027-01-11"));
    let leap = Window::parse("to=2024-02-29&from=2024-02-29").unwrap();
    assert_eq!(leap.to, "2024-02-29");
    for invalid in [
        "",
        "from=2026-12-01",
        "to=2026-12-31",
        // Seven weeks, and a window that ends before it starts.
        "from=2026-11-30&to=2027-01-11",
        "from=2026-12-02&to=2026-12-01",
        "from=2026-02-30&to=2026-03-02",
        "from=2026-12-1&to=2026-12-31",
        "from=today&to=2026-12-31",
        "from=2026-12-01&to=2026-12-31&from=2026-12-01",
        "from=2026-12-01&to=2026-12-31&days=7",
        "from=2026-12-01&to",
    ] {
        assert!(Window::parse(invalid).is_err(), "{invalid}");
    }
    assert!(Window::parse(&"x".repeat(300)).is_err());
}

fn record(monitored: bool, episodes: Vec<Episode>) -> Record {
    Record {
        id: "c".repeat(32),
        plan: Plan {
            request: Request {
                kind: "series".into(),
                title: "Synthetic Show".into(),
                year: 2026,
                season: 0,
                episode: 0,
                source_path: None,
                source_url: None,
                tmdb_id: Some(77),
                runtime_minutes: None,
                source_numbering: None,
                original_language: None,
            },
            episodes,
        },
        monitored,
        include_specials: false,
        start_date: None,
        excluded: BTreeSet::new(),
        revision: 1,
        created_at: 1,
        updated_at: 1,
        checked_at: 1,
        next_check_at: 1,
        last_error: None,
        anchors: BTreeMap::new(),
        numbering: BTreeMap::new(),
    }
}

fn aired(number: u32, day: Option<&str>) -> Episode {
    Episode {
        catalog_id: Some(1_000 + u64::from(number)),
        season: 2,
        episode: number,
        title: format!("Chapter {number}"),
        air_date: day.map(str::to_owned),
        runtime_minutes: None,
    }
}

/// A job of `state` for a film, or for an episode when `episode` is set.
fn job(state: &str, number: u64, episode: Option<u32>) -> Job {
    let mut job = crate::wanted::tests::queued_film();
    job.id = format!("{number:032x}");
    job.state = state.into();
    job.request.title = format!("Synthetic film {number}");
    job.request.tmdb_id = Some(number);
    if let Some(episode) = episode {
        job.request.kind = "episode".into();
        job.request.title = "Synthetic Show".into();
        job.request.tmdb_id = Some(77);
        (job.request.season, job.request.episode) = (2, episode);
    }
    job
}

#[test]
fn an_episode_stands_where_its_job_is_and_its_air_date_says() {
    let today = "2026-12-09";
    let series = record(true, Vec::new());
    let state = |day: &str, job: Option<&Job>| {
        let entry = episode(&series, &aired(3, Some(day)), job, today).unwrap();
        text(&entry, "state").to_owned()
    };
    let ready = job("ready", 1, Some(3));
    let mut grabbed = job("queued", 2, Some(3));
    grabbed.download_id = Some("ab".repeat(20));
    let mut retried = job("failed", 3, Some(3));
    retried.next_attempt_at = 5;
    for (day, held, expected) in [
        ("2026-12-01", Some(&ready), "library"),
        (
            "2026-12-01",
            Some(&job("downloading", 4, Some(3))),
            "downloading",
        ),
        (
            "2026-12-01",
            Some(&job("importing", 4, Some(3))),
            "downloading",
        ),
        ("2026-12-01", Some(&grabbed), "downloading"),
        // A search under way, or one to come, is still a title sought.
        ("2026-12-01", Some(&job("queued", 5, Some(3))), "wanted"),
        ("2026-12-01", Some(&job("wanted", 6, Some(3))), "wanted"),
        ("2026-12-01", Some(&retried), "wanted"),
        ("2026-12-01", Some(&job("failed", 7, Some(3))), "missing"),
        ("2026-12-01", Some(&job("cancelled", 8, Some(3))), "missing"),
        ("2026-12-09", None, "missing"),
        ("2026-12-10", None, "upcoming"),
        (
            "2026-12-10",
            Some(&job("cancelled", 8, Some(3))),
            "upcoming",
        ),
    ] {
        assert_eq!(
            state(day, held),
            expected,
            "{day} {:?}",
            held.map(|j| &j.state)
        );
    }
    let entry = episode(&series, &aired(3, Some("2026-12-10")), Some(&ready), today).unwrap();
    for (name, expected) in [
        ("kind", "episode"),
        ("date", "2026-12-10"),
        ("title", "Synthetic Show"),
        ("series_id", series.id.as_str()),
        ("episode_title", "Chapter 3"),
        ("job_id", ready.id.as_str()),
    ] {
        assert_eq!(text(&entry, name), expected, "{name}");
    }
    let number = |name| entry.get(name).and_then(Value::as_u64);
    assert_eq!(
        (number("tmdb_id"), number("season"), number("episode")),
        (Some(77), Some(2), Some(3))
    );
    assert_eq!(entry.get("monitored"), Some(&Value::Bool(true)));
    // An episode no longer followed says so; one without a date has no day.
    let unfollowed = record(false, Vec::new());
    let entry = episode(&unfollowed, &aired(4, Some("2026-12-01")), None, today).unwrap();
    assert_eq!(entry.get("monitored"), Some(&Value::Bool(false)));
    assert!(episode(&series, &aired(5, None), None, today).is_none());
}

fn dated(mut job: Job, out: &str, basis: &str, cinema: Option<&str>, checked_at: u64) -> Job {
    job.availability = Some(Availability {
        at: at(out),
        checked_at,
        basis: basis.into(),
        theatrical_at: cinema.map(at),
    });
    job
}

#[test]
fn films_sit_on_the_day_they_come_out_and_on_their_cinema_release() {
    let december = window("2026-11-30", "2027-01-10");
    // In the library, out on a digital release that its request recorded.
    let kept = dated(
        job("ready", 10, None),
        "2026-12-04",
        "digital",
        Some("2026-09-02"),
        5,
    );
    // Not out yet: found from its cinema release plus the delay.
    let soon = dated(
        job("wanted", 11, None),
        "2027-01-08",
        "theatrical",
        Some("2026-12-09"),
        5,
    );
    // Out and sought; a later request of the same film shows its newer dates.
    let older = dated(
        job("cancelled", 12, None),
        "2026-11-01",
        "theatrical",
        None,
        1,
    );
    let mut sought = dated(job("wanted", 12, None), "2026-12-07", "physical", None, 9);
    sought.id = format!("{:032x}", 112);
    // On its way before it is out; a failure that ends it is a missing film.
    let coming = dated(job("downloading", 13, None), "2026-12-20", "tv", None, 5);
    let lost = dated(job("failed", 14, None), "2026-12-05", "release", None, 5);
    // Given up: not on the calendar. Out of the window: not either.
    let dropped = dated(job("cancelled", 15, None), "2026-12-22", "digital", None, 5);
    let later = dated(
        job("wanted", 16, None),
        "2027-03-01",
        "digital",
        Some("2026-11-29"),
        5,
    );
    // In the library without dates, or with none known: undated.
    let adopted = job("ready", 17, None);
    let unknown = dated(job("wanted", 18, None), "1970-01-01", "unknown", None, 5);
    // The upgrade of a film in the library leaves it shown as in the library.
    let mut upgrade = job("queued", 19, None);
    upgrade.request = kept.request.clone();
    let rows: Vec<Row> = [
        kept, soon, older, sought, coming, lost, dropped, later, adopted, unknown, upgrade,
    ]
    .iter()
    .map(|job| Row::new(job, NOW))
    .collect();
    let now = at("2026-12-09");
    let (mut entries, undated) = films(&rows, &december, now).unwrap();
    assert_eq!(undated, 2);
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let tmdb = |value: &Value| value.get("tmdb_id").and_then(Value::as_u64).unwrap();
    let seen: Vec<_> = entries
        .iter()
        .map(|(day, value)| {
            (
                day.as_str(),
                tmdb(value),
                text(value, "event"),
                text(value, "state"),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("2026-12-04", 10, "release", "library"),
            ("2026-12-05", 14, "release", "missing"),
            ("2026-12-07", 12, "release", "wanted"),
            ("2026-12-09", 11, "cinema", "upcoming"),
            ("2026-12-20", 13, "release", "downloading"),
            ("2027-01-08", 11, "release", "upcoming"),
        ]
    );
    let cinema = &entries[3].1;
    for (name, expected) in [
        ("kind", "movie"),
        ("basis", "theatrical"),
        ("title", "Synthetic film 11"),
        ("release_date", "2027-01-08"),
        ("cinema_date", "2026-12-09"),
    ] {
        assert_eq!(text(cinema, name), expected, "{name}");
    }
    assert_eq!(cinema.get("year").and_then(Value::as_u64), Some(2026));
    assert_eq!(text(&entries[0].1, "job_id"), format!("{:032x}", 10));
    assert_eq!(text(&entries[2].1, "job_id"), format!("{:032x}", 112));
    assert_eq!(entries[2].1.get("cinema_date"), Some(&Value::Null));
    // A cinema release on the day it comes out is one entry.
    let same = dated(
        job("wanted", 20, None),
        "2026-12-25",
        "theatrical",
        Some("2026-12-25"),
        5,
    );
    let (entries, _) = films(&[Row::new(&same, NOW)], &december, now).unwrap();
    assert_eq!(entries.len(), 1);
}

#[test]
fn the_library_series_are_told_apart_by_identity_or_name() {
    let mut untitled = job("ready", 30, Some(1));
    untitled.request.tmdb_id = None;
    untitled.request.title = "  Synthetic   show ".into();
    let rows: Vec<Row> = [
        job("ready", 31, Some(1)),
        job("ready", 32, Some(2)),
        job("wanted", 33, Some(3)),
        untitled,
        job("ready", 34, None),
    ]
    .iter()
    .map(|job| Row::new(job, NOW))
    .collect();
    let series = library_series(&rows);
    assert_eq!(
        series.into_iter().collect::<Vec<_>>(),
        ["title:synthetic show:2026", "tmdb:77"]
    );
}

fn item(day: &str, kind: &str, title: &str, number: u32) -> (String, Value) {
    let mut value = Value::object();
    value.insert("kind", kind);
    value.insert("date", day);
    value.insert("title", title);
    if kind == "episode" {
        value.insert("season", 1_u32);
        value.insert("episode", number);
    } else {
        value.insert("event", if number == 0 { "release" } else { "cinema" });
    }
    (day.to_owned(), value)
}

#[test]
fn an_answer_lists_its_days_in_order_and_stops_before_a_day_it_cannot_hold_whole() {
    let days = window("2026-12-01", "2026-12-31");
    let items = vec![
        item("2026-12-03", "episode", "beta", 2),
        item("2026-12-03", "episode", "Beta", 1),
        item("2026-12-03", "movie", "Zeta", 0),
        item("2026-12-02", "episode", "alpha", 9),
        item("2026-12-03", "episode", "Alpha", 1),
    ];
    let undated = Undated {
        films: 3,
        series: 2,
        episodes: 1,
    };
    let value = answer(&days, items.clone(), None, undated).unwrap();
    let order: Vec<_> = value
        .get("items")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .map(|item| {
            format!(
                "{} {} {}",
                text(item, "date"),
                text(item, "title"),
                item.get("episode").and_then(Value::as_u64).unwrap_or(0)
            )
        })
        .collect();
    assert_eq!(
        order,
        [
            "2026-12-02 alpha 9",
            "2026-12-03 Zeta 0",
            "2026-12-03 Alpha 1",
            "2026-12-03 Beta 1",
            "2026-12-03 beta 2"
        ]
    );
    assert_eq!(
        (
            text(&value, "from"),
            text(&value, "to"),
            text(&value, "until")
        ),
        ("2026-12-01", "2026-12-31", "2026-12-31")
    );
    assert_eq!(value.get("truncated"), Some(&Value::Bool(false)));
    assert_eq!(text(&value, "today"), date::today());
    let count = |name| {
        value
            .get("undated")
            .and_then(|undated| undated.get(name))
            .and_then(Value::as_u64)
    };
    assert_eq!(
        (count("films"), count("series"), count("episodes")),
        (Some(3), Some(2), Some(1))
    );

    // Episodes read only up to a day: the answer ends the day before.
    let cut = answer(&days, items, Some("2026-12-03".into()), Undated::default()).unwrap();
    assert_eq!(cut.get("items").and_then(Value::as_array).unwrap().len(), 1);
    assert_eq!(
        (text(&cut, "until"), cut.get("truncated")),
        ("2026-12-02", Some(&Value::Bool(true)))
    );

    // Past the bound, the day that would cross it is left out whole.
    let mut many: Vec<_> = (0..MAX_ITEMS as u32 - 1)
        .map(|n| item("2026-12-05", "episode", "Busy", n + 1))
        .collect();
    many.push(item("2026-12-06", "episode", "Next", 1));
    many.push(item("2026-12-06", "episode", "Next", 2));
    let full = answer(&days, many, None, Undated::default()).unwrap();
    assert_eq!(
        full.get("items").and_then(Value::as_array).unwrap().len(),
        MAX_ITEMS - 1
    );
    assert_eq!(
        (text(&full, "until"), full.get("truncated")),
        ("2026-12-05", Some(&Value::Bool(true)))
    );
}
