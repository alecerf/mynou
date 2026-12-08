//! The activity page's lists and timelines. The lists are read from every job
//! at most every few seconds while the page is open, then filtered in memory;
//! a timeline reads the jobs of one title and their stories.
use super::{Engine, lock};
use crate::{
    Result,
    activity::{self, Digest, Names, Query, Row, Subject, Told, Upcoming},
    json::Value,
    series::CalendarQuery,
    store::{Job, RecordedRelease},
};
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    sync::MutexGuard,
    time::{Duration, Instant},
};

/// The lists are read again after this long when the store changed.
const FRESH: Duration = Duration::from_secs(10);
/// And at least this often, as time moves titles from one list to another.
const STALE: Duration = Duration::from_secs(300);
/// Pages of 200 jobs read in one pass; a larger store is reported as partial.
const MAX_PAGES: usize = 1_000;
/// Versions of one film or episode a timeline tells.
const MEDIA_JOBS: usize = 64;
/// Episodes a series timeline tells, the latest first.
const SERIES_JOBS: usize = 60;
/// Releases `GET /api/upcoming` lists at most, and calendar pages of 200
/// episodes it reads at most to find them.
const UPCOMING_ITEMS: usize = 200;
const UPCOMING_PAGES: usize = 5;

#[derive(Default)]
pub(crate) struct Cache {
    digest: Digest,
    read_at: Option<Instant>,
    sequence: u64,
    /// When each imported job arrived, which never changes once known.
    arrivals: BTreeMap<String, u64>,
}

impl Engine {
    /// `GET /api/activity`.
    pub fn activity(&self, query: &Query) -> Result<Value> {
        let names = self.activity_names()?;
        let cache = self.activity_rows()?;
        Ok(activity::respond(&cache.digest, query, &names))
    }

    /// `GET /api/upcoming`: the wanted films that come out and the followed
    /// episodes that air within a window of days, by day. Episodes come from
    /// the series calendar index, films from the lists' digest, so a read
    /// costs a few index pages.
    pub fn upcoming(&self, window: &Upcoming) -> Result<Value> {
        let mut items: Vec<(String, Value)> = Vec::new();
        let mut truncated = false;
        let mut calendar = CalendarQuery::new(Some(&window.from), Some(&window.to))?;
        calendar.limit = 200;
        for page in 0.. {
            if page == UPCOMING_PAGES {
                truncated = true;
                break;
            }
            let read = self.episode_calendar(&calendar)?;
            for episode in read
                .get("episodes")
                .and_then(Value::as_array)
                .unwrap_or_default()
            {
                let Some(date) = episode.get("air_date").and_then(Value::as_str) else {
                    continue;
                };
                if episode.get("monitored").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                let mut value = episode.clone();
                value.insert("kind", "episode");
                value.insert("date", date);
                items.push((date.to_owned(), value));
            }
            match read.get("next").and_then(Value::as_str) {
                Some(next) => calendar.after = Some(next.to_owned()),
                None => break,
            }
        }
        let (films, later) = activity::upcoming_films(&self.activity_rows()?.digest.rows, window)?;
        items.extend(films);
        // Films first on their day, then episodes by series and number.
        let key = |value: &Value| {
            let text = |name| value.get(name).and_then(Value::as_str).unwrap_or_default();
            let number = |name| value.get(name).and_then(Value::as_u64).unwrap_or_default();
            (
                text("kind") != "movie",
                text("title").to_lowercase(),
                number("season"),
                number("episode"),
            )
        };
        items.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| key(x).cmp(&key(y))));
        if items.len() > UPCOMING_ITEMS {
            items.truncate(UPCOMING_ITEMS);
            truncated = true;
        }
        let mut value = Value::object();
        value.insert("from", window.from.clone());
        value.insert("to", window.to.clone());
        value.insert(
            "items",
            Value::Array(items.into_iter().map(|(_, item)| item).collect()),
        );
        value.insert("truncated", truncated);
        value.insert("films_later", crate::integrations::report_integer(later));
        Ok(value)
    }

    /// `GET /api/activity/timeline`: the story of each version of a film or
    /// an episode, or of the latest episodes of a series.
    pub fn activity_timeline(&self, subject: &Subject) -> Result<Value> {
        let (jobs, truncated) = match subject {
            Subject::Job(id) => {
                let job = lock(&self.store)?.get(id)?.ok_or("Unknown job")?;
                self.media_jobs(&job.request.media_key())?
            }
            Subject::Media { .. } => match subject.media_key() {
                Some(media) => self.media_jobs(&media)?,
                None => self.series_jobs(subject)?,
            },
        };
        let names = self.activity_names()?;
        let mut told = Vec::with_capacity(jobs.len());
        for job in jobs {
            let mut store = lock(&self.store)?;
            let (story, derived) = match store.story(&job.id)? {
                Some(story) => (story, false),
                None => (activity::derived_story(&job, &store.events(&job.id)?), true),
            };
            drop(store);
            told.push(Told {
                job,
                story,
                derived,
            });
        }
        Ok(activity::timeline(told, &names, truncated))
    }

    fn media_jobs(&self, media: &str) -> Result<(Vec<Job>, bool)> {
        let (jobs, next) = lock(&self.store)?.media_page(media, None, MEDIA_JOBS)?;
        Ok((jobs, next.is_some()))
    }

    fn series_jobs(&self, subject: &Subject) -> Result<(Vec<Job>, bool)> {
        let Subject::Media { tmdb_id, .. } = subject else {
            return Ok((Vec::new(), false));
        };
        let mut ids = Vec::new();
        for row in &self.activity_rows()?.digest.rows {
            if row.request.kind == "episode" && row.request.tmdb_id == Some(*tmdb_id) {
                ids.push((Reverse(row.updated_at), row.id.clone()));
            }
        }
        ids.sort();
        let truncated = ids.len() > SERIES_JOBS;
        let mut jobs = Vec::new();
        for (_, id) in ids.into_iter().take(SERIES_JOBS) {
            if let Some(job) = lock(&self.store)?.get(&id)? {
                jobs.push(job);
            }
        }
        Ok((jobs, truncated))
    }

    /// Requester accounts and indexers by name.
    fn activity_names(&self) -> Result<Names> {
        let mut names = Names::default();
        {
            let ledger = lock(&self.requester_store)?;
            for id in ledger.state.accounts.keys() {
                names.requesters.insert(id.clone(), (id.clone(), false));
            }
            for (id, account) in &ledger.plex.accounts {
                let name = match account.name() {
                    "" => id.clone(),
                    name => name.to_owned(),
                };
                names.requesters.insert(id.clone(), (name, account.owner));
            }
        }
        for source in &self.config().sources {
            let id = crate::indexers::feed::source_id(source);
            names.indexers.insert(id, source.name.clone());
        }
        Ok(names)
    }

    /// The rows of every job, read again when they are old and the store
    /// changed since.
    fn activity_rows(&self) -> Result<MutexGuard<'_, Cache>> {
        let mut cache = lock(&self.activity)?;
        let age = cache.read_at.map(|at| at.elapsed());
        if age.is_some_and(|age| age < FRESH) {
            return Ok(cache);
        }
        let sequence = lock(&self.store)?.sequence()?;
        if age.is_none_or(|age| age >= STALE) || sequence != cache.sequence {
            self.read_activity(&mut cache)?;
            cache.sequence = sequence;
            cache.read_at = Some(Instant::now());
        }
        Ok(cache)
    }

    fn read_activity(&self, cache: &mut Cache) -> Result<()> {
        let now = crate::store::now();
        let mut rows = Vec::new();
        let mut after: Option<String> = None;
        let mut partial = false;
        for page in 0.. {
            if page == MAX_PAGES {
                partial = true;
                break;
            }
            let jobs = lock(&self.store)?.page(after.as_deref(), 200)?;
            rows.extend(jobs.jobs.iter().map(|job| Row::new(job, now)));
            match jobs.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        // What each upgrade replaces.
        let releases: BTreeMap<&str, &RecordedRelease> = rows
            .iter()
            .filter_map(|row| Some((row.id.as_str(), row.release.as_ref()?)))
            .collect();
        let previous: Vec<_> = rows
            .iter()
            .map(|row| Some((*releases.get(row.parent.as_deref()?)?).clone()))
            .collect();
        for (row, previous) in rows.iter_mut().zip(previous) {
            row.previous = previous;
        }
        // An import is the last change of its job but for later checks, so
        // only titles changed in the window can have arrived in it.
        let window = now.saturating_sub(activity::ARRIVED_SECS);
        for row in &mut rows {
            if row.view != "arrived" {
                continue;
            }
            if row.origin.kind != "import" && row.updated_at >= window {
                row.arrived_at = self.arrival(&mut cache.arrivals, row)?;
            }
            if row.arrived_at < window {
                row.view = "";
                row.arrived_at = 0;
            }
        }
        cache.digest = Digest {
            rows,
            computed_at: now,
            partial,
        };
        Ok(())
    }

    /// When an imported job arrived: the import its story tells, or for an
    /// older job its first retained `ready` event.
    fn arrival(&self, arrivals: &mut BTreeMap<String, u64>, row: &Row) -> Result<u64> {
        if let Some(at) = arrivals.get(&row.id) {
            return Ok(*at);
        }
        let mut store = lock(&self.store)?;
        let story = store.story(&row.id)?.unwrap_or_default();
        let imported = story.iter().rev().find(|step| step.step == "imported");
        let at = match imported {
            Some(step) => step.at,
            None => {
                let events = store.events(&row.id)?;
                let ready = events.iter().filter(|event| event.state == "ready");
                ready.map(|e| e.at).min().unwrap_or(row.updated_at)
            }
        };
        drop(store);
        arrivals.insert(row.id.clone(), at);
        Ok(at)
    }
}
