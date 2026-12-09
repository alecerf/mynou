//! The release calendar: what comes out day by day, within a window of at
//! most six weeks. The episodes of the tracked series sit on their air
//! dates. The films in the library or asked for sit on the day they can be
//! found (their digital, physical or TV release, else their cinema release
//! plus the delay: see `crate::wanted`), and on their cinema release when it
//! is known. Each entry says where its title stands: in the library, on its
//! way, wanted, not out yet, or out and missing.
//!
//! Everything comes from what Mynou already keeps: the series calendar
//! index, the dates TMDB gave for each film request, and the jobs. No
//! catalog is asked. A film whose dates were never read, such as one found
//! in the library rather than requested, has no day; the answer counts it.
use crate::{
    Result,
    activity::Row,
    date,
    integrations::{report_integer, report_text},
    json::Value,
    series::{Episode, Record},
    store::Job,
    wanted::Availability,
};
use std::collections::{BTreeMap, BTreeSet};

/// Days one window holds at most: six weeks, a month as a grid of weeks.
pub const MAX_DAYS: i64 = 42;
/// Entries one answer holds at most. Past it, the answer stops at the end
/// of the last day it holds whole.
pub const MAX_ITEMS: usize = 2_000;
const DAY: u64 = 86_400;

/// The days a calendar covers, both ends included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub from: String,
    pub to: String,
}

impl Window {
    /// `from=YYYY-MM-DD&to=YYYY-MM-DD`, both required, at most
    /// [`MAX_DAYS`] days from the first to the last.
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 256 {
            return Err("Calendar query is too large".into());
        }
        let mut fields = BTreeMap::new();
        for pair in text.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').ok_or("Invalid calendar query")?;
            if !["from", "to"].contains(&name) {
                return Err(format!("Unknown calendar query field: {name}"));
            }
            if fields.insert(name, value).is_some() {
                return Err(format!("Duplicate calendar query field: {name}"));
            }
        }
        let (Some(from), Some(to)) = (fields.get("from"), fields.get("to")) else {
            return Err("A calendar needs from and to, as YYYY-MM-DD".into());
        };
        let days = date::day(to)? - date::day(from)? + 1;
        if !(1..=MAX_DAYS).contains(&days) {
            return Err(format!(
                "A calendar covers 1 to {MAX_DAYS} days, to on or after from"
            ));
        }
        Ok(Self {
            from: (*from).to_owned(),
            to: (*to).to_owned(),
        })
    }

    fn holds(&self, day: &str) -> bool {
        self.from.as_str() <= day && day <= self.to.as_str()
    }
}

/// What Mynou's job for a title tells of it: its state, whether a release
/// was taken, and whether a failure will be tried again.
#[derive(Clone, Copy)]
struct Held<'a> {
    state: &'a str,
    grabbed: bool,
    retried: bool,
}

impl<'a> Held<'a> {
    fn of_job(job: &'a Job) -> Self {
        Self {
            state: &job.state,
            grabbed: job.release.is_some() || job.download_id.is_some(),
            retried: job.state == "failed" && job.next_attempt_at > 0,
        }
    }

    fn of_row(row: &'a Row) -> Self {
        Self {
            state: &row.state,
            grabbed: row.release.is_some() || row.download_id.is_some(),
            retried: row.state == "failed" && row.next_attempt_at > 0,
        }
    }

    /// How far along it is: in the library, on its way, sought, failed;
    /// 0 for a request given up.
    fn rank(self) -> u8 {
        match self.state {
            "ready" => 4,
            "downloading" | "importing" | "scanning" | "staged" => 3,
            "queued" | "processing" if self.grabbed => 3,
            "queued" | "processing" | "wanted" => 2,
            "failed" if self.retried => 2,
            "failed" => 1,
            _ => 0,
        }
    }
}

/// Where a title stands, from its job and whether its day has come.
fn standing(held: Option<Held>, out: bool) -> &'static str {
    match held.map_or(0, Held::rank) {
        4 => "library",
        3 => "downloading",
        2 if out => "wanted",
        _ if out => "missing",
        _ => "upcoming",
    }
}

/// One episode of a tracked series, on its air date; `None` without one.
/// `job` is the job the store keeps for it, its library version first.
pub fn episode(
    record: &Record,
    episode: &Episode,
    job: Option<&Job>,
    today: &str,
) -> Option<Value> {
    let day = episode.air_date.as_deref()?;
    let request = &record.plan.request;
    let mut value = Value::object();
    value.insert("kind", "episode");
    value.insert("date", day);
    value.insert("title", report_text(&request.title, 4096));
    value.insert(
        "tmdb_id",
        request.tmdb_id.map_or(Value::Null, report_integer),
    );
    value.insert("series_id", record.id.clone());
    value.insert("season", episode.season);
    value.insert("episode", episode.episode);
    value.insert("episode_title", report_text(&episode.title, 2048));
    value.insert("state", standing(job.map(Held::of_job), day <= today));
    value.insert("monitored", record.episode_monitored(episode));
    value.insert(
        "job_id",
        job.map_or(Value::Null, |job| job.id.clone().into()),
    );
    Some(value)
}

/// One film, from every job Mynou keeps for it.
struct Film<'a> {
    /// The job whose state the film shows: the furthest along.
    shown: &'a Row,
    held: Held<'a>,
    /// Its dates, as TMDB told them last.
    dates: Option<&'a Availability>,
}

/// The day of a time in Unix seconds.
fn day_of(at: u64) -> Result<String> {
    date::from_day(i64::try_from(at / DAY).map_err(|_| "Date is outside the supported range")?)
}

/// The films whose day, or cinema release, falls within `window`, as
/// `(day, entry)`, and how many films have no known day. A film whose every
/// request was cancelled is left out.
pub fn films(rows: &[Row], window: &Window, now: u64) -> Result<(Vec<(String, Value)>, u64)> {
    let mut films: BTreeMap<&str, Film> = BTreeMap::new();
    for row in rows.iter().filter(|row| row.request.kind == "movie") {
        let held = Held::of_row(row);
        let film = films.entry(row.media.as_str()).or_insert(Film {
            shown: row,
            held,
            dates: None,
        });
        if held.rank() > film.held.rank() {
            (film.shown, film.held) = (row, held);
        }
        if let Some(dates) = row.availability.as_ref().filter(|dates| dates.at > 0)
            && film
                .dates
                .is_none_or(|known| known.checked_at < dates.checked_at)
        {
            film.dates = Some(dates);
        }
    }
    let mut entries = Vec::new();
    let mut undated = 0;
    for film in films.values().filter(|film| film.held.rank() > 0) {
        let Some(dates) = film.dates else {
            undated += 1;
            continue;
        };
        let release = day_of(dates.at)?;
        let cinema = dates.theatrical_at.map(day_of).transpose()?;
        let state = standing(Some(film.held), dates.at <= now);
        let entry = |event: &str, day: &str| {
            let request = &film.shown.request;
            let mut value = Value::object();
            value.insert("kind", "movie");
            value.insert("date", day);
            value.insert("event", event);
            value.insert("basis", dates.basis.clone());
            value.insert("title", report_text(&request.title, 4096));
            value.insert("year", request.year);
            value.insert(
                "tmdb_id",
                request.tmdb_id.map_or(Value::Null, report_integer),
            );
            value.insert("state", state);
            value.insert("job_id", film.shown.id.clone());
            value.insert("release_date", release.clone());
            value.insert(
                "cinema_date",
                cinema.clone().map_or(Value::Null, Value::from),
            );
            (day.to_owned(), value)
        };
        if window.holds(&release) {
            entries.push(entry("release", &release));
        }
        if let Some(cinema) = cinema
            .as_deref()
            .filter(|day| *day != release && window.holds(day))
        {
            entries.push(entry("cinema", cinema));
        }
    }
    Ok((entries, undated))
}

/// The series of the library, by TMDB identity or else by name and year:
/// those of every episode it holds.
pub fn library_series(rows: &[Row]) -> BTreeSet<String> {
    rows.iter()
        .filter(|row| row.request.kind == "episode" && row.state == "ready")
        .map(|row| series_key(row.request.tmdb_id, &row.request.title, row.request.year))
        .collect()
}

/// How a series is told apart from another for the counts of the answer.
pub fn series_key(tmdb_id: Option<u64>, title: &str, year: u32) -> String {
    match tmdb_id {
        Some(id) => format!("tmdb:{id}"),
        None => {
            let words: Vec<_> = title.split_whitespace().collect();
            format!("title:{}:{year}", words.join(" ").to_lowercase())
        }
    }
}

/// What the library holds that the calendar cannot place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Undated {
    /// Films whose dates Mynou never read.
    pub films: u64,
    /// Series of the library Mynou does not track: it knows no episode date.
    pub series: u64,
    /// Episodes of the tracked series the catalog gives no air date.
    pub episodes: u64,
}

/// The answer of a window: its entries by day, the films of a day first,
/// then by title and number. `cut` is the first day whose episodes were
/// not all read: the answer stops before it, as it stops before the day
/// that would take it past [`MAX_ITEMS`].
pub fn answer(
    window: &Window,
    mut items: Vec<(String, Value)>,
    cut: Option<String>,
    undated: Undated,
) -> Result<Value> {
    let key = |value: &Value| {
        let text = |name| value.get(name).and_then(Value::as_str).unwrap_or_default();
        let number = |name| value.get(name).and_then(Value::as_u64).unwrap_or_default();
        (
            text("kind") != "movie",
            text("title").to_lowercase(),
            number("season"),
            number("episode"),
            text("event") != "release",
        )
    };
    items.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| key(x).cmp(&key(y))));
    let mut stop = cut;
    if let Some((day, _)) = items.get(MAX_ITEMS)
        && stop.as_ref().is_none_or(|stop| day < stop)
    {
        stop = Some(day.clone());
    }
    if let Some(stop) = &stop {
        items.retain(|(day, _)| day < stop);
    }
    let until = match &stop {
        Some(stop) => date::add(stop, -1)?,
        None => window.to.clone(),
    };
    let mut value = Value::object();
    value.insert("from", window.from.clone());
    value.insert("to", window.to.clone());
    value.insert("today", date::today());
    value.insert(
        "items",
        Value::Array(items.into_iter().map(|(_, item)| item).collect()),
    );
    value.insert("truncated", stop.is_some());
    value.insert("until", until);
    let mut counts = Value::object();
    for (name, count) in [
        ("films", undated.films),
        ("series", undated.series),
        ("episodes", undated.episodes),
    ] {
        counts.insert(name, report_integer(count));
    }
    value.insert("undated", counts);
    Ok(value)
}

#[cfg(test)]
#[path = "calendar_tests.rs"]
mod tests;
