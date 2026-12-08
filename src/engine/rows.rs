//! The transfer table, with what the requests a transfer serves say of it:
//! the title it was downloaded for, whether that is a film or a series, and
//! whether they were all cancelled while it goes on for its swarm.
use super::{Engine, KEPT_SEEDING, lock, orphaned, try_lock};
use crate::{
    Result, disk,
    json::Value,
    storage::{self, Root},
    store::Request,
    torrent::rows::{self, RowQuery},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// How long the label of a transfer is kept before its requests are read
/// again: a request that takes over a transfer shows within this time.
const LABEL_TTL: Duration = Duration::from_secs(60);
/// Transfers labelled in one reply, so that none waits long for the store.
const LABEL_BATCH: usize = 200;

/// What the requests of each transfer say of it, read lately.
#[derive(Default)]
pub(crate) struct Labels {
    by_id: BTreeMap<String, Label>,
}

struct Label {
    title: Option<String>,
    category: Option<&'static str>,
    /// Every request that named the transfer was cancelled.
    orphaned: bool,
    at: Instant,
}

impl Label {
    /// The title and category of the first requests a transfer serves.
    fn of(requests: &[&Request], at: Instant) -> Self {
        let Some(request) = requests.first() else {
            return Self {
                title: None,
                category: None,
                orphaned: false,
                at,
            };
        };
        let title = request.title.trim();
        let episode = request.kind == "episode";
        let title = if episode && requests.len() > 1 {
            // A season pack serves several episodes of one season.
            format!("{title} S{:02}", request.season)
        } else if episode {
            format!("{title} S{:02} E{:02}", request.season, request.episode)
        } else if request.year > 0 {
            format!("{title} ({})", request.year)
        } else {
            title.to_owned()
        };
        let category = match request.kind.as_str() {
            "movie" => "movie",
            "episode" | "series" | "season" => "series",
            _ => "other",
        };
        Self {
            title: (!request.title.trim().is_empty()).then_some(title),
            category: Some(category),
            orphaned: false,
            at,
        }
    }
}

impl Engine {
    /// Every transfer as a row, labelled with the requests it serves. It
    /// gives up after `storage::API_WAIT` behind a lock that another call
    /// holds, as one that waits on a disk that does not answer.
    pub(crate) fn transfer_table(&self) -> Result<rows::Table> {
        let mut table = self.native_client()?.rows(storage::deadline())?;
        self.label_rows(&mut table.rows)?;
        Ok(table)
    }

    /// The reply of `GET /api/transfers/rows`. The free space is read lately
    /// or on a thread of its own, so a disk that does not answer holds no
    /// reply: the space is then unknown.
    pub(crate) fn transfer_rows(&self, query: &RowQuery) -> Result<Value> {
        let table = self.transfer_table()?;
        let folder = &self.config().downloads.data_dir;
        let free = disk::free_bytes_within(folder, Root::Downloads, disk::FREE_FRESH);
        Ok(rows::respond(table, query, free))
    }

    /// A transfer's details with the transfers that seed the same data:
    /// `shared_with` lists the others and `shared_role` says what this one
    /// is among them. Both are null when the table could not be read in
    /// time, so the details never wait on it longer than on their own locks.
    pub(crate) fn with_shares(&self, mut value: Value, id: &str, deadline: Instant) -> Value {
        let shares = self
            .native_client()
            .and_then(|client| client.shares(id, deadline));
        let (role, others) = shares.unwrap_or((Value::Null, Value::Null));
        value.insert("shared_role", role);
        value.insert("shared_with", others);
        value
    }

    /// Labels each row. Requests are read only for transfers not labelled
    /// lately, never waiting for a store that a long operation holds: a row
    /// stays unlabelled until a later reply. A cross-seed reuses the files
    /// of another transfer, so it shows the requests of that one.
    fn label_rows(&self, rows: &mut [rows::Row]) -> Result<()> {
        let now = Instant::now();
        let mut labels = lock(&self.transfer_labels)?;
        let stale: Vec<String> = rows
            .iter()
            .filter(|row| {
                let label = labels.by_id.get(&row.id);
                label.is_none_or(|label| now.duration_since(label.at) >= LABEL_TTL)
            })
            .take(LABEL_BATCH)
            .map(|row| row.id.clone())
            .collect();
        if !stale.is_empty()
            && let Some(mut store) = try_lock(&self.store)?
        {
            for id in stale {
                let Ok((jobs, _)) = store.transfer_jobs_page(&id, None, 4) else {
                    continue;
                };
                let requests: Vec<&Request> = jobs
                    .iter()
                    .filter(|job| job.download_id.as_deref() == Some(id.as_str()))
                    .map(|job| &job.request)
                    .collect();
                let mut label = Label::of(&requests, now);
                label.orphaned = orphaned(&mut store, &id).unwrap_or(false);
                labels.by_id.insert(id, label);
            }
        }
        let listed: BTreeSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        labels.by_id.retain(|id, _| listed.contains(id.as_str()));
        for row in rows.iter_mut() {
            let own = labels.by_id.get(&row.id);
            // A transfer whose requests were all cancelled runs only when it
            // owes its private swarm: the row says why it still does.
            if own.is_some_and(|label| label.orphaned)
                && row.owes_seeding
                && !row.paused
                && !matches!(row.status, "failed" | "seed_limited")
            {
                row.message = KEPT_SEEDING.into();
            }
            let label = match (own, &row.source_id) {
                (Some(label), _) if label.title.is_some() => Some(label),
                (_, Some(source)) => labels.by_id.get(source).or(own),
                _ => own,
            };
            if let Some(label) = label {
                row.title.clone_from(&label.title);
                row.category = label.category;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(kind: &str, title: &str, year: u32, season: u32, episode: u32) -> Request {
        Request {
            kind: kind.into(),
            title: title.into(),
            year,
            season,
            episode,
            source_path: None,
            source_url: None,
            tmdb_id: None,
            runtime_minutes: None,
            source_numbering: None,
            original_language: None,
        }
    }

    #[test]
    fn a_transfer_is_labelled_by_the_requests_it_serves() {
        let at = Instant::now();
        let film = request("movie", "Synthetic Film", 2001, 0, 0);
        let movie = Label::of(&[&film], at);
        assert_eq!(movie.title.as_deref(), Some("Synthetic Film (2001)"));
        assert_eq!(movie.category, Some("movie"));
        let first = request("episode", "Synthetic Show", 0, 3, 1);
        let second = request("episode", "Synthetic Show", 0, 3, 2);
        let episode = Label::of(&[&first], at);
        assert_eq!(episode.title.as_deref(), Some("Synthetic Show S03 E01"));
        assert_eq!(episode.category, Some("series"));
        let pack = Label::of(&[&first, &second], at);
        assert_eq!(pack.title.as_deref(), Some("Synthetic Show S03"));
        let none = Label::of(&[], at);
        assert_eq!((none.title, none.category), (None, None));
        let untitled = request("movie", " ", 0, 0, 0);
        let blank = Label::of(&[&untitled], at);
        assert_eq!((blank.title, blank.category), (None, Some("movie")));
    }
}
