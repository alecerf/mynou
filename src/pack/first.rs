//! Season packs first. With `series_packs` on, the search of an episode that
//! waits for a release tries a pack of its season before a release of its
//! own, whoever asked for the episode: a watchlist, the owner, a followed
//! series or a retry. A pack is for a season that has finished airing: while
//! a season airs, its episodes come one by one, as in Sonarr.
//!
//! The pack found serves every episode of the season that still waits under
//! the same profile. Each request stays what it was and takes only its file;
//! one whose file or pack fails is free to search again. What a search found
//! is kept for a while, so the other episodes of the season do not repeat it.
//!
//! "No pack" is believed only when every indexer and every link answered.
//! Otherwise the season waits a minute and is searched once more before its
//! episodes are searched on their own.
//!
//! What a feed offers meanwhile is set aside, not lost: an indexer's search
//! may not list yet what its feed just published.
use super::Unread;
use super::automatic::{alternate_numbering, map_files, season_request, season_size};
use super::upgrade::{MAX_INSPECTIONS, Offer};
use crate::{
    Result,
    config::{Config, Source},
    crypto::sha256,
    date,
    engine::{Engine, lock},
    integrations::{self, FeedEntry, SelectedRelease, WatchCandidate},
    json,
    selection::Assessment,
    series::Record,
    store::{self, Job, PackFile, RecordedRelease},
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

/// The time one season's pack search may take.
const SEARCH: Duration = Duration::from_secs(90);
/// When a request looks again at a season whose packs are being searched.
const BUSY_SECS: u64 = 5;
/// When a season is searched once more because a source did not answer.
const AGAIN_SECS: u64 = 60;
/// A retry searches the packs of its season again, unless it did so within
/// this time: retrying each episode of a season asks the indexers once. An
/// answer some source is missing from is not kept longer either.
const RETRY_SECS: u64 = 600;
/// The file list of a pack is downloaded again after this long.
const READ_SECS: u64 = 86_400;
/// How long what a feed offered is set aside for the search it started.
const OFFER_SECS: u64 = 21_600;
/// Seasons remembered, the oldest forgotten first. As many episodes have a
/// release of a feed set aside.
const MAX_SEASONS: usize = 256;

type Key = [u8; 32];

/// A pack read and mapped: the file of each episode it holds, with its size.
struct Pack {
    offer: Offer,
    torrent_id: String,
    files: BTreeMap<u32, (String, u64)>,
}

impl Pack {
    /// Whether it holds the episode of a request that passes over the
    /// releases `refused`.
    fn serves(&self, episode: u32, refused: &[String]) -> bool {
        self.files.contains_key(&episode) && !integrations::refused(refused, &self.offer.title)
    }
    fn served(&self, wanted: &Wanted) -> usize {
        wanted
            .iter()
            .filter(|(episode, refused)| self.serves(**episode, refused))
            .count()
    }
}

/// The episodes that wait, each with the releases its request refused.
type Wanted = BTreeMap<u32, Vec<String>>;

/// What came of reading the file list of a pack.
#[derive(Clone)]
enum List {
    Fits(Arc<Pack>),
    /// The link is refused, or its files are not the season's.
    Unfit,
    /// Nothing to read yet: each search tries again, and only the first one
    /// that fails is unsure for it.
    Failed,
}

/// The file lists read, by the digest of the pack's link.
#[derive(Clone)]
struct Read {
    at: u64,
    list: List,
}
type Reads = BTreeMap<[u8; 32], Read>;

/// How a pack search of a season ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// Every pack on offer was read.
    Complete,
    /// At a pack that serves every episode that waited: others may exist.
    Enough,
    /// An indexer or a link did not answer.
    Unsure,
    /// The search after an unsure one was unsure too.
    StillUnsure,
}

/// What a pack search of a season found.
struct Found {
    /// The season; `None` when it has no pack to look for.
    record: Option<Arc<Record>>,
    /// The packs read, the one that serves the most episodes first.
    packs: Vec<Arc<Pack>>,
    read: Reads,
    end: End,
}

impl Found {
    fn nothing(end: End) -> Self {
        Self {
            record: None,
            packs: Vec::new(),
            read: Reads::new(),
            end,
        }
    }
}

/// The last pack search of a season for a profile.
struct Search {
    at: u64,
    /// The search still runs.
    running: bool,
    /// A retry or a feed wants a new search.
    stale: bool,
    found: Found,
}

/// A pack a feed offered for a season, and how the profile judged it.
#[derive(Clone)]
struct Offered {
    at: u64,
    key: Key,
    offer: Offer,
    assessment: Assessment,
}

/// A release a feed offered for an episode whose packs come first.
struct Aside {
    at: u64,
    key: Key,
    release: WatchCandidate,
}

/// The last pack search of each season, by series, season and profile, and
/// what feeds offered since. Kept while the service runs.
#[derive(Default)]
pub(crate) struct SeasonPacks {
    searches: BTreeMap<Key, Search>,
    /// The packs feeds offered, oldest first.
    packs: Vec<Offered>,
    /// The best release feeds offered for each request, by its ID.
    releases: BTreeMap<String, Aside>,
}

/// What is known of the packs of an episode's season.
#[derive(Debug, PartialEq, Eq)]
enum Known {
    /// Nothing recent, or not about this episode: a search starts.
    Nothing,
    Running,
    /// The season is searched once more in this many seconds.
    Later(u64),
    Pack,
    /// No pack serves the episode.
    Missing,
}

impl SeasonPacks {
    /// What a search at most `keep` seconds old says about `episode`, for a
    /// request that passes over the releases `refused`.
    fn recall(&self, key: &Key, episode: u32, refused: &[String], now: u64, keep: u64) -> Known {
        let Some(search) = self.searches.get(key) else {
            return Known::Nothing;
        };
        if search.running {
            return Known::Running;
        }
        let found = &search.found;
        let keep = match found.end {
            End::Complete | End::Enough => keep,
            End::Unsure | End::StillUnsure => keep.min(RETRY_SECS),
        };
        let age = now.abs_diff(search.at);
        if search.stale || age >= keep {
            return Known::Nothing;
        }
        if found.packs.iter().any(|pack| pack.serves(episode, refused)) {
            return Known::Pack;
        }
        match found.end {
            End::Complete | End::StillUnsure => Known::Missing,
            End::Unsure if age < AGAIN_SECS => Known::Later(AGAIN_SECS - age),
            End::Unsure | End::Enough => Known::Nothing,
        }
    }

    fn insert(&mut self, key: Key, search: Search) -> Option<Search> {
        if self.searches.len() >= MAX_SEASONS && !self.searches.contains_key(&key) {
            let idle = self.searches.iter().filter(|(_, search)| !search.running);
            if let Some((&oldest, _)) = idle.min_by_key(|(_, search)| search.at) {
                self.searches.remove(&oldest);
            }
        }
        self.searches.insert(key, search)
    }

    /// Sets a pack a feed offers aside for its season.
    fn offer_pack(&mut self, pack: Offered) {
        self.packs.retain(|known| {
            pack.at.abs_diff(known.at) < OFFER_SECS
                && (known.key != pack.key || known.offer.url != pack.offer.url)
        });
        if self.packs.len() >= MAX_SEASONS {
            self.packs.remove(0);
        }
        self.packs.push(pack);
    }

    /// The packs feeds offered for a season, the latest first.
    fn offered(&self, key: &Key, now: u64) -> Vec<Offered> {
        let packs = self.packs.iter().rev();
        packs
            .filter(|known| known.key == *key && now.abs_diff(known.at) < OFFER_SECS)
            .take(MAX_INSPECTIONS)
            .cloned()
            .collect()
    }

    /// Sets aside the best release feeds offer for the request `id`, among
    /// those it may still take: `usable` tells.
    fn offer_release(&mut self, id: &str, aside: Aside, usable: impl Fn(&WatchCandidate) -> bool) {
        let now = aside.at;
        self.releases
            .retain(|_, known| now.abs_diff(known.at) < OFFER_SECS);
        if let Some(known) = self.releases.get(id)
            && known.key == aside.key
            && usable(&known.release)
            && !aside.release.beats(&known.release)
        {
            return;
        }
        if self.releases.len() >= MAX_SEASONS && !self.releases.contains_key(id) {
            let oldest = self.releases.iter().min_by_key(|(_, known)| known.at);
            if let Some(oldest) = oldest.map(|(id, _)| id.clone()) {
                self.releases.remove(&oldest);
            }
        }
        self.releases.insert(id.into(), aside);
    }

    /// The release set aside for the request `id`, if its series and its
    /// profile are still the same.
    fn aside(&self, id: &str, key: &Key, now: u64) -> Option<WatchCandidate> {
        let aside = self.releases.get(id)?;
        (aside.key == *key && now.abs_diff(aside.at) < OFFER_SECS).then(|| aside.release.clone())
    }

    /// Has a season searched again when its last search is at least `age`
    /// seconds old. The packs read stay known, but not those that did not fit:
    /// their link may be granted now.
    fn forget(&mut self, key: &Key, now: u64, age: u64) {
        if let Some(search) = self.searches.get_mut(key)
            && now.abs_diff(search.at) >= age
        {
            search.stale = true;
            search
                .found
                .read
                .retain(|_, read| matches!(read.list, List::Fits(_)));
        }
    }
}

/// Marks a season as being searched until its result is kept; a search that
/// stops half-way says nothing.
struct Running<'a> {
    packs: &'a Mutex<SeasonPacks>,
    key: Key,
    previous: Option<Search>,
}

impl<'a> Running<'a> {
    /// Nothing is marked when another worker searches the season already.
    fn start(packs: &'a Mutex<SeasonPacks>, key: Key) -> Result<Option<Self>> {
        let mut held = lock(packs)?;
        if held.searches.get(&key).is_some_and(|search| search.running) {
            return Ok(None);
        }
        let search = Search {
            at: store::now(),
            running: true,
            stale: false,
            found: Found::nothing(End::Unsure),
        };
        let previous = held.insert(key, search);
        drop(held);
        Ok(Some(Self {
            packs,
            key,
            previous,
        }))
    }

    /// The file lists read by earlier searches.
    fn read(&self) -> Reads {
        let now = store::now();
        self.previous.as_ref().map_or_else(Reads::new, |search| {
            let recent = |read: &Read| now.abs_diff(read.at) < READ_SECS;
            let read = search.found.read.iter();
            read.filter(|(_, read)| recent(read))
                .map(|(link, read)| (*link, read.clone()))
                .collect()
        })
    }

    /// Keeps the result. Whether a new search is wanted already: a feed
    /// offered a pack while this one ran.
    fn finish(self, mut found: Found) -> Result<bool> {
        let at = store::now();
        let repeated = self.previous.as_ref().is_some_and(|search| {
            search.found.end == End::Unsure && !search.stale && at.abs_diff(search.at) < RETRY_SECS
        });
        if found.end == End::Unsure && repeated {
            found.end = End::StillUnsure;
        }
        let mut held = lock(self.packs)?;
        let running = held.searches.get(&self.key);
        let stale = running.is_some_and(|search| search.stale);
        let search = Search {
            at,
            running: false,
            stale,
            found,
        };
        held.insert(self.key, search);
        Ok(stale)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if let Ok(mut packs) = self.packs.lock()
            && let Some(search) = packs.searches.get(&self.key)
            && search.running
        {
            packs.searches.remove(&self.key);
            if let Some(mut previous) = self.previous.take() {
                previous.stale = true;
                packs.searches.insert(self.key, previous);
            }
        }
    }
}

/// What trying a season pack did for an episode about to be searched.
pub(crate) enum PackFirst {
    /// The request took its file of a pack.
    Taken,
    /// The packs of its season are being searched, or will be again: the
    /// request looks again in this many seconds.
    Later(u64),
    /// No pack: the episode is searched on its own. `after_packs` when its
    /// season was searched for packs, perhaps just now.
    Episode { after_packs: bool },
}

/// What a feed's new entries mean for an episode that waits for a release.
pub(crate) enum PackInFeed {
    /// The episode's own search comes first: it tries a season pack.
    Search,
    /// The feed holds a pack of the season: the episode is searched now.
    Offered,
    /// No pack was looked for lately: should the feed hold a release of the
    /// episode itself, the episode is searched now, its packs first.
    Unsearched,
    /// No pack: the feed may serve the episode itself.
    Episode,
}

/// The season of an episode, as far as its packs go.
enum Season {
    /// It has finished airing, and sources number it as the catalog does.
    Finished(Box<Record>),
    /// No pack to look for, as the catalog just told.
    Told,
    /// No pack to look for, as far as Mynou knows without asking.
    Other,
    /// Only the catalog can tell.
    Unknown,
}

/// The season, series and profile a pack search is about.
fn key(config: &Config, request: &store::Request) -> Result<Key> {
    let (name, profile) = config.selection.profile("episode")?;
    let text = format!(
        "{}\0{name}\0{}",
        series_request(request).media_key(),
        json::stringify(&profile.to_json())
    );
    Ok(sha256(text.as_bytes()))
}

/// Whether new releases may still come from this indexer.
fn acquires(config: &Config, source_id: Option<&str>) -> bool {
    config.sources.iter().any(|source| {
        source.options.acquires() && source_id == Some(&*crate::indexers::feed::source_id(source))
    })
}

/// Whether `job` may still take a release a feed offered earlier.
fn usable(config: &Config, job: &Job, release: &WatchCandidate) -> bool {
    acquires(config, release.source_id.as_deref())
        && !integrations::refused(&job.rejected_releases, &release.title)
}

/// The series of an episode request, with its season.
fn series_request(request: &store::Request) -> store::Request {
    let mut series = request.clone();
    series.kind = "series".into();
    series.episode = 0;
    series.source_path = None;
    series.source_url = None;
    series.runtime_minutes = None;
    series.source_numbering = None;
    series
}

impl Engine {
    /// Tries a season pack for `job`, an episode about to be searched, whose
    /// settings are `config`. A pack search that fails is no failure of the
    /// request: the episode is then searched on its own.
    pub(crate) fn pack_first(&self, config: &Config, job: &mut Job) -> Result<PackFirst> {
        if !config.series_packs_enabled || !crate::wanted::takes_pack(job) {
            return Ok(PackFirst::Episode { after_packs: false });
        }
        match self.take_season_pack(config, job) {
            Err(error) if !self.stopped.load(Ordering::Acquire) => {
                crate::debug!(
                    "{} season {}: no season pack was tried: {error}",
                    job.request.title,
                    job.request.season
                );
                Ok(PackFirst::Episode { after_packs: false })
            }
            other => other,
        }
    }

    fn take_season_pack(&self, config: &Config, job: &mut Job) -> Result<PackFirst> {
        let key = key(config, &job.request)?;
        // Shorter than the wait between two searches of a wanted episode:
        // each of its searches looks for a pack that appeared meanwhile.
        let keep = config.wanted.interval_secs / 2;
        let recall = || -> Result<Known> {
            Ok(lock(&self.season_packs)?.recall(
                &key,
                job.request.episode,
                &job.rejected_releases,
                store::now(),
                keep,
            ))
        };
        let mut known = recall()?;
        let searched = known == Known::Nothing;
        let mut outdated = false;
        if searched {
            let Some(running) = Running::start(&self.season_packs, key)? else {
                return Ok(PackFirst::Later(BUSY_SECS));
            };
            let found = match self.search_season(config, job, &key, running.read()) {
                Ok(Some(found)) => found,
                Ok(None) => return Ok(PackFirst::Episode { after_packs: false }),
                Err(error) if error == integrations::NO_INDEXER => {
                    return Ok(PackFirst::Episode { after_packs: false });
                }
                // No network says nothing of the season.
                Err(error) if self.stopped.load(Ordering::Acquire) || self.network_waiting() => {
                    return Err(error);
                }
                Err(error) => {
                    // The episode's own search tells when no indexer answers.
                    if crate::wanted::unfulfilled(&error).is_none() {
                        crate::warn!(
                            "{} season {}: the search of a season pack failed: {error}",
                            job.request.title,
                            job.request.season
                        );
                    }
                    Found {
                        read: running.read(),
                        ..Found::nothing(End::Unsure)
                    }
                }
            };
            outdated = running.finish(found)?;
            known = recall()?;
        }
        // What a search finds goes to every episode that waits, the one that
        // started it or not; later, it goes to those asked for since.
        if (searched || known == Known::Pack) && self.give_files(config, job, &key)? {
            return Ok(PackFirst::Taken);
        }
        Ok(match known {
            _ if outdated => PackFirst::Later(BUSY_SECS),
            Known::Running => PackFirst::Later(BUSY_SECS),
            Known::Later(seconds) => PackFirst::Later(seconds),
            _ => PackFirst::Episode { after_packs: true },
        })
    }

    /// Gives `job` and the other episodes of its season that wait their files
    /// of the packs found. Whether `job` took one.
    fn give_files(&self, config: &Config, job: &mut Job, key: &Key) -> Result<bool> {
        let (record, packs) = {
            let known = lock(&self.season_packs)?;
            let Some(search) = known.searches.get(key).filter(|search| !search.running) else {
                return Ok(false);
            };
            let Some(record) = search.found.record.clone() else {
                return Ok(false);
            };
            (record, search.found.packs.clone())
        };
        if packs.is_empty() {
            return Ok(false);
        }
        let others = self.waiting_episodes(&record, job, key)?;
        let _publication = self.torrent_publication()?;
        let mut given = BTreeMap::<&str, u32>::new();
        let mut give = |job: &Job, lease: Option<&str>| -> Result<Option<Job>> {
            for pack in &packs {
                if let Some(taken) = self.take_file(&record, pack, job, lease)? {
                    *given.entry(pack.offer.title.as_str()).or_default() += 1;
                    return Ok(Some(taken));
                }
            }
            Ok(None)
        };
        let lease = job.lease_id.clone();
        let taken = give(job, lease.as_deref())?;
        for other in &others {
            // One that cannot take its file now is searched in its own turn.
            if let Err(error) = give(other, None) {
                crate::debug!("Season pack not taken by job {}: {error}", other.id);
            }
        }
        for (title, count) in given {
            crate::info!(
                "{} season {}: season pack {title} for {count} episode(s), profile {}",
                job.request.title,
                job.request.season,
                config.selection.episode_profile
            );
        }
        let Some(taken) = taken else {
            return Ok(false);
        };
        job.acquisition_url = taken.acquisition_url;
        job.pack_file = taken.pack_file;
        job.pack_origin = taken.pack_origin;
        job.release = taken.release;
        Ok(true)
    }

    /// The season of `job`, from the series Mynou keeps or, with `ask`, from
    /// the catalog: for a series it does not keep, and for one it keeps but
    /// does not follow, whose plan may be old.
    fn pack_season_of(&self, job: &Job, ask: bool) -> Result<Season> {
        let number = job.request.season;
        let media = job.request.media_key();
        let kept = lock(&self.series_store)?
            .retained(job.request.tmdb_id)?
            .into_iter()
            .find(|record| {
                // A record of one episode says nothing of its season.
                record.plan.request.episode == 0
                    && record
                        .plan
                        .episodes
                        .iter()
                        .any(|ep| record.episode_request(ep).media_key() == media)
            });
        let today = date::today();
        let finished = |record: &Record| {
            let mut episodes = record
                .plan
                .episodes
                .iter()
                .filter(|ep| ep.season == number)
                .peekable();
            episodes.peek().is_some()
                && episodes.all(|ep| {
                    ep.air_date
                        .as_deref()
                        .is_some_and(|day| day <= today.as_str())
                })
        };
        if let Some(record) = &kept
            && (record.monitored || finished(record) || alternate_numbering(record, number))
        {
            let fit = finished(record) && !alternate_numbering(record, number);
            return Ok(kept
                .filter(|_| fit)
                .map_or(Season::Other, |record| Season::Finished(Box::new(record))));
        }
        let settings = self.config();
        if !settings.catalog.enabled || job.request.tmdb_id.is_none() {
            return Ok(Season::Other);
        }
        if !ask {
            return Ok(Season::Unknown);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let series = series_request(&job.request);
        let plan = integrations::series_plan_before(&settings, &series, number == 0, deadline)?;
        let record = match kept {
            Some(record) => Record { plan, ..record },
            None => Record::unfollowed(plan),
        };
        Ok(
            if finished(&record) && !alternate_numbering(&record, number) {
                Season::Finished(Box::new(record))
            } else {
                Season::Told
            },
        )
    }

    /// Whether `job` is left to IRC announcements: it is never searched.
    fn left_to_irc(&self, job: &Job) -> Result<bool> {
        crate::irc::routing::selection_from_irc(
            &self.config(),
            job,
            &*lock(&self.requester_store)?,
            self.title_binding(&job.request)?.as_deref(),
        )
    }

    /// The other episodes of `job`'s season that wait for a release and
    /// would take the same packs.
    fn waiting_episodes(&self, record: &Record, job: &Job, key: &Key) -> Result<Vec<Job>> {
        let excluded = self.exclusion_set()?;
        let mut found = Vec::new();
        {
            let mut jobs = lock(&self.store)?;
            for ep in
                record.plan.episodes.iter().filter(|ep| {
                    ep.season == job.request.season && ep.episode != job.request.episode
                })
            {
                let media = record.episode_request(ep).media_key();
                if let Some(other) = jobs.current_media_job(&media)?
                    && crate::wanted::takes_pack(&other)
                    && excluded.job(&other).is_none()
                {
                    found.push(other);
                }
            }
        }
        let mut waiting = Vec::with_capacity(found.len());
        for other in found {
            if self::key(&self.configuration_for(&other)?, &other.request)? == *key
                && !self.left_to_irc(&other)?
            {
                waiting.push(other);
            }
        }
        Ok(waiting)
    }

    /// Searches the indexers for the packs of `job`'s season, up to one that
    /// serves every episode that waits. `read` holds the packs already read.
    /// `None` when the season, as Mynou knows it, has no pack to look for.
    fn search_season(
        &self,
        config: &Config,
        job: &Job,
        key: &Key,
        read: Reads,
    ) -> Result<Option<Found>> {
        let number = job.request.season;
        let record = match self.pack_season_of(job, true)? {
            Season::Finished(record) => record,
            Season::Told => return Ok(Some(Found::nothing(End::Complete))),
            Season::Other | Season::Unknown => return Ok(None),
        };
        let mut wanted: Wanted = self
            .waiting_episodes(&record, job, key)?
            .into_iter()
            .map(|other| (other.request.episode, other.rejected_releases))
            .collect();
        wanted.insert(job.request.episode, job.rejected_releases.clone());
        let deadline = Instant::now() + SEARCH;
        let aside = lock(&self.season_packs)?.offered(key, store::now());
        let (offers, answered) = match integrations::search_season_packs(
            config,
            &season_request(&record, number),
            season_size(&record, number),
            deadline,
            &self.stopped,
        ) {
            Ok(found) => found,
            Err(_) if !aside.is_empty() && !self.network_waiting() => (Vec::new(), false),
            Err(error) => return Err(error),
        };
        let mut offers: Vec<_> = offers
            .into_iter()
            .map(|found| (found.assessment.clone(), Offer::from(found)))
            .collect();
        // What feeds offered and the search does not list yet: before the
        // packs it improves on, and among those that are read. The latest
        // goes in last, ahead of the others.
        let profile = config.selection.profile("episode")?.1;
        for Offered {
            offer, assessment, ..
        } in aside.into_iter().rev()
        {
            if acquires(config, offer.source_id.as_deref())
                && offers.iter().all(|(_, known)| known.url != offer.url)
            {
                let better = offers.iter().position(|(known, pack)| {
                    profile.is_upgrade(&assessment, known, &offer.title, &pack.title)
                });
                let last = offers.len().min(MAX_INSPECTIONS - 1);
                let at = better.map_or(last, |better| better.min(last));
                offers.insert(at, (assessment, offer));
            }
        }
        let mut offers: Vec<Offer> = offers.into_iter().map(|(_, offer)| offer).collect();
        offers.retain(|offer| {
            wanted
                .values()
                .any(|refused| !integrations::refused(refused, &offer.title))
        });
        // A pack other episodes of the season came from serves this one too.
        let used = self.packs_of(&record, number)?;
        offers.sort_by_key(|offer| !used.contains(&offer.title));
        let mut found = Found::nothing(if answered { End::Complete } else { End::Unsure });
        let mut inspected = 0;
        for offer in offers {
            if self.stopped.load(Ordering::Acquire) {
                return Err("Pack search stopped".into());
            }
            let link = sha256(offer.url.as_bytes());
            let earlier = read.get(&link);
            let known = match earlier {
                Some(known) if !matches!(known.list, List::Failed) => known.clone(),
                _ if inspected == MAX_INSPECTIONS => break,
                _ if Instant::now() >= deadline => {
                    found.end = End::Unsure;
                    break;
                }
                _ => {
                    inspected += 1;
                    let title = offer.title.clone();
                    let list = match self.read_pack(config, &record, number, offer, deadline) {
                        Ok(pack) => List::Fits(Arc::new(pack)),
                        Err(Unread { error, again }) => {
                            crate::debug!("Season pack {title} is not used: {error}");
                            // A pack no network could read says nothing of the season.
                            if again && self.network_waiting() {
                                return Err(error);
                            }
                            // One that failed before may never be there.
                            if again && earlier.is_none() {
                                found.end = End::Unsure;
                            }
                            if again { List::Failed } else { List::Unfit }
                        }
                    };
                    Read {
                        at: store::now(),
                        list,
                    }
                }
            };
            let pack = match &known.list {
                List::Fits(pack) => Some(pack.clone()),
                List::Unfit | List::Failed => None,
            };
            found.read.insert(link, known);
            let Some(pack) = pack else { continue };
            let served = pack.served(&wanted);
            found.packs.push(pack);
            if served == wanted.len() {
                found.end = End::Enough;
                break;
            }
        }
        // Stable: the best ranked of the packs that serve as many comes first.
        found
            .packs
            .sort_by_key(|pack| Reverse(pack.served(&wanted)));
        // What was read before and not looked at now stays known.
        for (link, known) in read {
            if found.read.len() < 2 * MAX_INSPECTIONS {
                found.read.entry(link).or_insert(known);
            }
        }
        found.record = Some(Arc::from(record));
        Ok(Some(found))
    }

    /// The titles of the packs the episodes of a season came from.
    fn packs_of(&self, record: &Record, number: u32) -> Result<BTreeSet<String>> {
        let mut jobs = lock(&self.store)?;
        let mut titles = BTreeSet::new();
        for ep in record.plan.episodes.iter().filter(|ep| ep.season == number) {
            let media = record.episode_request(ep).media_key();
            if let Some(job) = jobs.current_media_job(&media)?
                && !matches!(job.state.as_str(), "cancelled" | "failed")
                && let Some(origin) = job.pack_origin
            {
                titles.insert(origin.release.title);
            }
        }
        Ok(titles)
    }

    /// Reads the file list of a pack and finds the file of each episode.
    fn read_pack(
        &self,
        config: &Config,
        record: &Record,
        number: u32,
        offer: Offer,
        deadline: Instant,
    ) -> std::result::Result<Pack, Unread> {
        let source = offer.source_id.as_deref();
        let metadata = self.read_release(config, source, &offer.url, deadline)?;
        let season: BTreeSet<_> = record
            .plan
            .episodes
            .iter()
            .filter(|ep| ep.season == number)
            .map(|ep| (ep.season, ep.episode))
            .collect();
        let files = map_files(record, &season, &metadata, number)
            .map_err(Unread::never)?
            .into_iter()
            .map(|file| {
                let length = metadata.length(&file.file_path).unwrap_or(0);
                (file.episode, (file.file_path, length))
            })
            .collect();
        Ok(Pack {
            offer,
            torrent_id: metadata.id,
            files,
        })
    }

    /// Gives `job` its file of the pack, if the pack holds it and the request
    /// did not refuse it.
    fn take_file(
        &self,
        record: &Record,
        pack: &Pack,
        job: &Job,
        lease: Option<&str>,
    ) -> Result<Option<Job>> {
        if !pack.serves(job.request.episode, &job.rejected_releases) {
            return Ok(None);
        }
        let Some((file, length)) = pack.files.get(&job.request.episode) else {
            return Ok(None);
        };
        let origin = pack.offer.origin(
            record,
            job.request.season,
            &pack.torrent_id,
            ("request", vec![job.id.clone().into()]),
        );
        let release = RecordedRelease {
            size_bytes: Some(*length),
            ..origin.release.clone()
        };
        lock(&self.store)?.take_pack_file(
            &job.id,
            lease,
            PackFile {
                url: pack.offer.url.clone(),
                file: file.clone(),
                origin: Some(origin),
                release: Some(release),
            },
        )
    }

    /// A retry searches the packs of its season again, as it searches the
    /// episode again. Takes no lock the caller may hold but the settings'.
    pub(crate) fn forget_season_pack(&self, job: &Job) -> Result<()> {
        if job.request.kind == "episode" && self.config().series_packs_enabled {
            let key = key(&self.configuration_for(job)?, &job.request)?;
            lock(&self.season_packs)?.forget(&key, store::now(), RETRY_SECS);
        }
        Ok(())
    }

    /// Sets aside the release a feed offers for `job` while the packs of its
    /// season come first: a search may not list it yet.
    pub(crate) fn set_release_aside(
        &self,
        config: &Config,
        job: &Job,
        release: WatchCandidate,
    ) -> Result<()> {
        let at = store::now();
        let key = key(config, &job.request)?;
        let aside = Aside { at, key, release };
        lock(&self.season_packs)?.offer_release(&job.id, aside, |known| usable(config, job, known));
        Ok(())
    }

    /// The release set aside for `job`, whose own search `found` a release or
    /// none: it is taken when it is better.
    pub(crate) fn release_aside(
        &self,
        config: &Config,
        job: &Job,
        found: Option<&SelectedRelease>,
    ) -> Result<Option<WatchCandidate>> {
        if !config.series_packs_enabled || job.request.kind != "episode" {
            return Ok(None);
        }
        let key = key(config, &job.request)?;
        let aside = lock(&self.season_packs)?.aside(&job.id, &key, store::now());
        let profile = config.selection.profile("episode")?.1;
        Ok(aside.filter(|aside| {
            usable(config, job, aside)
                && found.is_none_or(|found| {
                    let (new, old) = (&aside.assessment, &found.assessment);
                    profile.is_upgrade(new, old, &aside.title, &found.title)
                })
        }))
    }

    /// What the new `entries` of a feed mean for `job`, an episode that
    /// waits for a release. Asks nothing of the network.
    pub(crate) fn pack_in_feed(
        &self,
        config: &Config,
        source: &Source,
        job: &Job,
        entries: &[&FeedEntry],
    ) -> Result<PackInFeed> {
        if !config.series_packs_enabled || !crate::wanted::takes_pack(job) {
            return Ok(PackInFeed::Episode);
        }
        let number = job.request.season;
        let (request, episodes) = match self.pack_season_of(job, false)? {
            Season::Finished(record) => (
                season_request(&record, number),
                Some(season_size(&record, number)),
            ),
            // Its search asks the catalog.
            Season::Unknown => (series_request(&job.request), None),
            Season::Told | Season::Other => return Ok(PackInFeed::Episode),
        };
        // A request left to IRC announcements is never searched.
        if self.left_to_irc(job)? {
            return Ok(PackInFeed::Episode);
        }
        let offers: Vec<_> = entries
            .iter()
            .filter(|entry| {
                super::season_title_matches(&request, &entry.release.title)
                    && !integrations::refused(&job.rejected_releases, &entry.release.title)
            })
            .filter_map(|entry| {
                integrations::assess_feed_pack(config, &request, entry, source, episodes)
            })
            .collect();
        let now = store::now();
        let key = key(config, &job.request)?;
        let mut packs = lock(&self.season_packs)?;
        let offered = !offers.is_empty();
        if offered {
            // The last search of the season did not know this pack.
            for pack in offers {
                packs.offer_pack(Offered {
                    at: now,
                    key,
                    assessment: pack.assessment.clone(),
                    offer: pack.into(),
                });
            }
            packs.forget(&key, now, 0);
        }
        // Its own search is about to come, and tries packs first.
        if job.state == "queued" && job.next_attempt_at <= now.saturating_add(AGAIN_SECS) {
            return Ok(PackInFeed::Search);
        }
        if offered {
            return Ok(PackInFeed::Offered);
        }
        // A season only the catalog can tell of may well be airing: what a
        // feed holds for its episodes does not wait for a search.
        let keep = config.wanted.interval_secs / 2;
        let known = packs.recall(&key, job.request.episode, &job.rejected_releases, now, keep);
        Ok(if episodes.is_some() && known == Known::Nothing {
            PackInFeed::Unsearched
        } else {
            PackInFeed::Episode
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Request;

    fn pack(title: &str, episodes: &[u32]) -> Arc<Pack> {
        Arc::new(Pack {
            offer: Offer {
                url: format!("http://127.0.0.1/{title}.torrent"),
                title: title.into(),
                profile: "any".into(),
                source_id: None,
                size_bytes: None,
            },
            torrent_id: "a".repeat(40),
            files: episodes
                .iter()
                .map(|n| (*n, (format!("S01E{n:02}.mkv"), 1)))
                .collect(),
        })
    }
    fn search(at: u64, end: End, packs: &[Arc<Pack>]) -> Search {
        Search {
            at,
            running: false,
            stale: false,
            found: Found {
                packs: packs.to_vec(),
                ..Found::nothing(end)
            },
        }
    }
    const SEASON: Key = [1; 32];
    fn recall(packs: &SeasonPacks, episode: u32, refused: &[String], now: u64) -> Known {
        packs.recall(&SEASON, episode, refused, now, 10_000)
    }

    #[test]
    fn a_season_search_answers_for_its_episodes_until_it_is_old_or_its_pack_refused() {
        let mut packs = SeasonPacks::default();
        assert_eq!(recall(&packs, 1, &[], 0), Known::Nothing);
        let two = [pack("Pack", &[1, 2, 4]), pack("Other", &[1, 3])];
        packs.insert(SEASON, search(50, End::Complete, &two));
        assert_eq!(recall(&packs, 1, &[], 10_049), Known::Pack);
        assert_eq!(recall(&packs, 1, &[], 10_050), Known::Nothing);
        // The pack holds an episode nobody asked for then.
        assert_eq!(recall(&packs, 4, &[], 60), Known::Pack);
        assert_eq!(recall(&packs, 5, &[], 60), Known::Missing);
        // A request that refused one of them may take the other.
        let refused = ["Pack".to_owned()];
        assert_eq!(recall(&packs, 1, &refused, 60), Known::Pack);
        assert_eq!(recall(&packs, 2, &refused, 60), Known::Missing);
        // After a search that stopped at a good pack, others may exist.
        packs.insert(SEASON, search(50, End::Enough, &two[..1]));
        assert_eq!(recall(&packs, 3, &[], 60), Known::Nothing);
        assert_eq!(recall(&packs, 1, &refused, 60), Known::Nothing);
        // A clock set back does not keep an answer for ever.
        packs.insert(SEASON, search(50_000, End::Complete, &[]));
        assert_eq!(recall(&packs, 1, &[], 60), Known::Nothing);
        packs.insert(SEASON, search(50, End::Complete, &[]));
        packs.forget(&SEASON, 60, 20);
        assert_eq!(recall(&packs, 1, &[], 60), Known::Missing);
        packs.forget(&SEASON, 70, 20);
        assert_eq!(recall(&packs, 1, &[], 70), Known::Nothing);
    }

    #[test]
    fn a_search_some_source_is_missing_from_is_made_once_more_before_it_is_believed() {
        let mut packs = SeasonPacks::default();
        let found = [pack("Pack", &[1])];
        packs.insert(SEASON, search(100, End::Unsure, &found));
        assert_eq!(recall(&packs, 1, &[], 100), Known::Pack);
        assert_eq!(recall(&packs, 2, &[], 100), Known::Later(60));
        assert_eq!(recall(&packs, 2, &[], 159), Known::Later(1));
        assert_eq!(recall(&packs, 2, &[], 160), Known::Nothing);

        let packs = Mutex::new(SeasonPacks::default());
        let unsure = || {
            let running = Running::start(&packs, SEASON).unwrap().unwrap();
            running.finish(Found::nothing(End::Unsure)).unwrap();
            lock(&packs).unwrap().searches[&SEASON].found.end
        };
        assert!(unsure() == End::Unsure);
        assert!(unsure() == End::StillUnsure);
        let now = store::now();
        let held = || lock(&packs).unwrap();
        assert_eq!(recall(&held(), 2, &[], now), Known::Missing);
        // Not for as long as a sure answer.
        assert_eq!(recall(&held(), 2, &[], now + 700), Known::Nothing);
        assert!(unsure() == End::Unsure);
        // A retry starts over.
        held().forget(&SEASON, now, 0);
        assert!(unsure() == End::Unsure);
    }

    #[test]
    fn one_search_of_a_season_runs_at_a_time_and_a_stopped_one_says_nothing() {
        let packs = Mutex::new(SeasonPacks::default());
        let held = || lock(&packs).unwrap();
        let running = Running::start(&packs, SEASON).unwrap().unwrap();
        assert!(Running::start(&packs, SEASON).unwrap().is_none());
        assert!(Running::start(&packs, [2; 32]).unwrap().is_some());
        // A retry does not stop it.
        held().forget(&SEASON, u64::MAX, 0);
        assert!(Running::start(&packs, SEASON).unwrap().is_none());
        drop(running);
        assert!(held().searches.is_empty());

        // The file lists it read stay known for a day, unlike its answer.
        let mut found = Found::nothing(End::Complete);
        let now = store::now();
        for (link, at) in [(1, now), (2, now - READ_SECS)] {
            found.read.insert(
                [link; 32],
                Read {
                    at,
                    list: List::Unfit,
                },
            );
        }
        let running = Running::start(&packs, SEASON).unwrap().unwrap();
        running.finish(found).unwrap();
        assert_eq!(recall(&held(), 1, &[], now), Known::Missing);
        let running = Running::start(&packs, SEASON).unwrap().unwrap();
        assert_eq!(running.read().keys().collect::<Vec<_>>(), [&[1; 32]]);
        drop(running);
        assert_eq!(recall(&held(), 1, &[], now), Known::Nothing);
        let running = Running::start(&packs, SEASON).unwrap().unwrap();
        assert_eq!(running.read().len(), 1);
        drop(running);
        // A retry reads a pack that did not fit again.
        held().forget(&SEASON, now, 0);
        let running = Running::start(&packs, SEASON).unwrap().unwrap();
        assert!(running.read().is_empty());
    }

    #[test]
    fn a_pack_offered_while_its_season_is_searched_wants_a_new_search() {
        let packs = Mutex::new(SeasonPacks::default());
        let held = || lock(&packs).unwrap();
        let now = store::now();
        let running = Running::start(&packs, SEASON).unwrap().unwrap();
        held().forget(&SEASON, now, 0);
        assert!(running.finish(Found::nothing(End::Complete)).unwrap());
        assert_eq!(recall(&held(), 1, &[], now), Known::Nothing);
        let running = Running::start(&packs, SEASON).unwrap().unwrap();
        assert!(!running.finish(Found::nothing(End::Complete)).unwrap());
        assert_eq!(recall(&held(), 1, &[], now), Known::Missing);
    }

    #[test]
    fn the_packs_feeds_offer_are_set_aside_for_their_season_and_bounded() {
        let mut packs = SeasonPacks::default();
        let offer = |key: Key, at, title: &str| Offered {
            at,
            key,
            offer: pack(title, &[1]).offer.clone(),
            assessment: crate::selection::Profile::default().assess(title, title),
        };
        let titles = |packs: &SeasonPacks, key: &Key, now| -> Vec<String> {
            let offers = packs.offered(key, now).into_iter();
            offers.map(|known| known.offer.title).collect()
        };
        for (at, title) in [(100, "A"), (100, "B"), (200, "A")] {
            packs.offer_pack(offer(SEASON, at, title));
        }
        // The same pack for another profile leaves this one as it is.
        packs.offer_pack(offer([2; 32], 200, "A"));
        assert_eq!(titles(&packs, &[2; 32], 200), ["A"]);
        assert_eq!(titles(&packs, &SEASON, 200), ["A", "B"]);
        assert_eq!(titles(&packs, &SEASON, 100 + OFFER_SECS), ["A"]);
        for n in 0..MAX_SEASONS {
            packs.offer_pack(offer([3; 32], 300, &n.to_string()));
        }
        assert_eq!(packs.packs.len(), MAX_SEASONS);
        assert_eq!(titles(&packs, &[3; 32], 300).len(), MAX_INSPECTIONS);
        assert!(titles(&packs, &SEASON, 300).is_empty());
    }

    #[test]
    fn remembered_seasons_are_bounded_and_a_running_search_is_never_dropped() {
        let mut packs = SeasonPacks::default();
        let key = |n: usize| {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&n.to_be_bytes());
            key
        };
        let mut running = search(0, End::Unsure, &[]);
        running.running = true;
        packs.insert(key(0), running);
        for n in 1..=MAX_SEASONS {
            packs.insert(key(n), search(n as u64, End::Complete, &[]));
        }
        assert_eq!(packs.searches.len(), MAX_SEASONS);
        assert!(packs.searches.contains_key(&key(0)));
        assert!(!packs.searches.contains_key(&key(1)));
        assert!(packs.searches.contains_key(&key(MAX_SEASONS)));
    }

    #[test]
    fn a_season_is_told_apart_by_series_number_and_profile() {
        let defaults = crate::config::default_json();
        let config = crate::config::from_json(&defaults, std::path::Path::new(".")).unwrap();
        let request = |tmdb, season, episode| Request {
            kind: "episode".into(),
            title: "Fixture Series".into(),
            year: 2024,
            season,
            episode,
            source_path: None,
            source_url: None,
            runtime_minutes: None,
            source_numbering: None,
            original_language: None,
            tmdb_id: Some(tmdb),
        };
        let first = key(&config, &request(42, 1, 1)).unwrap();
        assert_eq!(key(&config, &request(42, 1, 2)).unwrap(), first);
        assert_ne!(key(&config, &request(42, 2, 1)).unwrap(), first);
        assert_ne!(key(&config, &request(43, 1, 1)).unwrap(), first);
        let mut stricter = config;
        let name = stricter.selection.episode_profile.clone();
        stricter
            .selection
            .profiles
            .get_mut(&name)
            .unwrap()
            .blocked_terms = vec!["fixture".into()];
        assert_ne!(key(&stricter, &request(42, 1, 1)).unwrap(), first);
    }
}
