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
use super::automatic::{alternate_numbering, map_files, season_request, season_size};
use super::upgrade::{MAX_INSPECTIONS, METADATA_WAIT, Offer};
use crate::{
    Result,
    config::{Config, Source},
    crypto::sha256,
    date,
    engine::{Engine, lock},
    integrations::{self, FeedEntry},
    json,
    series::Record,
    store::{self, Job, PackFile, RecordedRelease},
    torrent::inspect_metadata,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

/// The time one season's pack search may take.
const SEARCH: Duration = Duration::from_secs(90);
/// When a request looks again at a season whose packs are being searched.
pub(crate) const BUSY_SECS: u64 = 5;
/// A retry searches the packs of its season again, unless it did so within
/// this time: retrying each episode of a season asks the indexers once.
const RETRY_SECS: u64 = 600;
/// Seasons remembered, the oldest forgotten first.
const MAX_SEASONS: usize = 256;

type Key = [u8; 32];

/// A pack read and mapped: the file of each episode it holds, with its size.
struct Pack {
    offer: Offer,
    torrent_id: String,
    files: BTreeMap<u32, (String, u64)>,
}

impl Pack {
    fn holds(&self, episodes: &BTreeSet<u32>) -> usize {
        episodes
            .iter()
            .filter(|episode| self.files.contains_key(episode))
            .count()
    }
}

/// What the last pack search of a season found for a profile.
struct Search {
    at: u64,
    /// The search still runs.
    running: bool,
    /// The episodes it looked for.
    episodes: BTreeSet<u32>,
    pack: Option<Arc<Pack>>,
}

/// The last pack search of each season, by series, season and profile. Kept
/// while the service runs.
#[derive(Default)]
pub(crate) struct SeasonPacks(BTreeMap<Key, Search>);

/// What is known of the packs of an episode's season.
enum Known {
    /// Nothing recent, or not about this episode: a search starts.
    Nothing,
    Running,
    Pack(Arc<Pack>),
    /// No pack serves the episode.
    Missing,
}

impl SeasonPacks {
    /// What a search at most `keep` seconds old says about `episode`, for a
    /// request that passes over the releases `refused`.
    fn recall(&self, key: &Key, episode: u32, refused: &[String], now: u64, keep: u64) -> Known {
        let Some(search) = self.0.get(key) else {
            return Known::Nothing;
        };
        if search.running {
            return Known::Running;
        }
        if now.abs_diff(search.at) >= keep {
            return Known::Nothing;
        }
        match &search.pack {
            Some(pack) if pack.files.contains_key(&episode) => {
                if integrations::refused(refused, &pack.offer.title) {
                    Known::Nothing
                } else {
                    Known::Pack(pack.clone())
                }
            }
            _ if search.episodes.contains(&episode) => Known::Missing,
            _ => Known::Nothing,
        }
    }

    fn insert(&mut self, key: Key, search: Search) {
        if self.0.len() >= MAX_SEASONS && !self.0.contains_key(&key) {
            let idle = self.0.iter().filter(|(_, search)| !search.running);
            if let Some((&oldest, _)) = idle.min_by_key(|(_, search)| search.at) {
                self.0.remove(&oldest);
            }
        }
        self.0.insert(key, search);
    }

    /// Forgets a finished search at least `age` seconds old.
    fn forget(&mut self, key: &Key, now: u64, age: u64) {
        if self
            .0
            .get(key)
            .is_some_and(|search| !search.running && now.abs_diff(search.at) >= age)
        {
            self.0.remove(key);
        }
    }
}

/// Marks a season as being searched until its result is kept; a search that
/// fails leaves nothing behind.
struct Running<'a> {
    packs: &'a Mutex<SeasonPacks>,
    key: Key,
}

impl<'a> Running<'a> {
    /// Nothing is marked when another worker searches the season already.
    fn start(packs: &'a Mutex<SeasonPacks>, key: Key) -> Result<Option<Self>> {
        let mut held = lock(packs)?;
        if held.0.get(&key).is_some_and(|search| search.running) {
            return Ok(None);
        }
        held.insert(
            key,
            Search {
                at: store::now(),
                running: true,
                episodes: BTreeSet::new(),
                pack: None,
            },
        );
        drop(held);
        Ok(Some(Self { packs, key }))
    }

    fn finish(self, episodes: BTreeSet<u32>, pack: Option<Arc<Pack>>) -> Result<()> {
        lock(self.packs)?.insert(
            self.key,
            Search {
                at: store::now(),
                running: false,
                episodes,
                pack,
            },
        );
        Ok(())
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if let Ok(mut packs) = self.packs.lock()
            && packs.0.get(&self.key).is_some_and(|search| search.running)
        {
            packs.0.remove(&self.key);
        }
    }
}

/// What trying a season pack did for an episode about to be searched.
pub(crate) enum PackFirst {
    /// The request took its file of a pack.
    Taken,
    /// The packs of its season are being searched for another episode.
    Busy,
    /// No pack: the episode is searched on its own.
    Episode,
}

/// What a feed's new entries mean for an episode that waits for a release.
pub(crate) enum PackInFeed {
    /// The episode's own search comes first: it tries a season pack.
    Search,
    /// The feed holds a pack of the season: the episode is searched now.
    Offered,
    /// No pack: the feed may serve the episode itself.
    Episode,
}

/// The season, series and profile a pack search is about.
fn key(config: &Config, request: &store::Request) -> Result<Key> {
    let (name, profile) = config.selection.profile("episode")?;
    let mut season = request.clone();
    season.kind = "series".into();
    season.episode = 0;
    season.source_path = None;
    season.source_url = None;
    let text = format!(
        "{}\0{name}\0{}",
        season.media_key(),
        json::stringify(&profile.to_json())
    );
    Ok(sha256(text.as_bytes()))
}

impl Engine {
    /// Tries a season pack for `job`, an episode about to be searched, whose
    /// settings are `config`. A pack search that fails is no failure of the
    /// request: the episode is then searched on its own.
    pub(crate) fn pack_first(&self, config: &Config, job: &mut Job) -> Result<PackFirst> {
        if !config.series_packs_enabled || !crate::wanted::awaits_release(job) {
            return Ok(PackFirst::Episode);
        }
        match self.take_season_pack(config, job) {
            Err(error) if !self.stopped.load(Ordering::Acquire) => {
                // The episode's own search tells when no indexer answers.
                if crate::wanted::unfulfilled(&error).is_none() {
                    crate::warn!(
                        "{} season {}: the search of a season pack failed, the episode is searched on its own: {error}",
                        job.request.title,
                        job.request.season
                    );
                }
                Ok(PackFirst::Episode)
            }
            other => other,
        }
    }

    fn take_season_pack(&self, config: &Config, job: &mut Job) -> Result<PackFirst> {
        let key = key(config, &job.request)?;
        let episode = job.request.episode;
        // Shorter than the wait between two searches of a wanted episode:
        // each of its searches looks for a pack that appeared meanwhile.
        let keep = config.wanted.interval_secs / 2;
        let known = lock(&self.season_packs)?.recall(
            &key,
            episode,
            &job.rejected_releases,
            store::now(),
            keep,
        );
        let pack = match known {
            Known::Running => return Ok(PackFirst::Busy),
            Known::Missing => return Ok(PackFirst::Episode),
            Known::Pack(pack) => Some(pack),
            Known::Nothing => None,
        };
        let Some(record) = self.finished_season(job, true)? else {
            return Ok(PackFirst::Episode);
        };
        let others = self.waiting_episodes(&record, job, &key)?;
        let pack = match pack {
            Some(pack) => pack,
            None => {
                let Some(running) = Running::start(&self.season_packs, key)? else {
                    return Ok(PackFirst::Busy);
                };
                let mut wanted: BTreeSet<_> =
                    others.iter().map(|other| other.request.episode).collect();
                wanted.insert(episode);
                let found = self.find_season_pack(config, &record, job, &wanted)?;
                let found = found.map(Arc::new);
                running.finish(wanted, found.clone())?;
                let Some(pack) = found else {
                    return Ok(PackFirst::Episode);
                };
                pack
            }
        };
        let _publication = self.torrent_publication()?;
        let lease = job.lease_id.clone();
        let taken = self.take_file(&record, &pack, job, lease.as_deref())?;
        let mut count = u32::from(taken.is_some());
        for other in &others {
            // One that cannot take its file now is searched in its own turn.
            match self.take_file(&record, &pack, other, None) {
                Ok(taken) => count += u32::from(taken.is_some()),
                Err(error) => crate::debug!("Season pack not taken by job {}: {error}", other.id),
            }
        }
        if count > 0 {
            crate::info!(
                "{} season {}: season pack {} for {count} episode(s)",
                job.request.title,
                job.request.season,
                pack.offer.title
            );
        }
        // The pack may lack this very episode.
        let Some(taken) = taken else {
            return Ok(PackFirst::Episode);
        };
        job.acquisition_url = taken.acquisition_url;
        job.pack_file = taken.pack_file;
        job.pack_origin = taken.pack_origin;
        job.release = taken.release;
        Ok(PackFirst::Taken)
    }

    /// The series of `job` when the season of its episode has finished
    /// airing and sources number it as the catalog does. A series Mynou does
    /// not know is read from the catalog, with `ask`.
    fn finished_season(&self, job: &Job, ask: bool) -> Result<Option<Record>> {
        let number = job.request.season;
        let media = job.request.media_key();
        let known = lock(&self.series_store)?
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
        let record = match known {
            Some(record) => record,
            None if ask && self.config().catalog.enabled && job.request.tmdb_id.is_some() => {
                let mut identity = job.request.clone();
                identity.kind = "series".into();
                identity.episode = 0;
                identity.runtime_minutes = None;
                identity.source_numbering = None;
                let deadline = Instant::now() + Duration::from_secs(20);
                let plan = integrations::series_plan_before(
                    &self.config(),
                    &identity,
                    number == 0,
                    deadline,
                )?;
                Record::unfollowed(plan)
            }
            None => return Ok(None),
        };
        let today = date::today();
        let mut episodes = record
            .plan
            .episodes
            .iter()
            .filter(|ep| ep.season == number)
            .peekable();
        let finished = episodes.peek().is_some()
            && episodes.all(|ep| {
                ep.air_date
                    .as_deref()
                    .is_some_and(|day| day <= today.as_str())
            });
        Ok((finished && !alternate_numbering(&record, number)).then_some(record))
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
                    && crate::wanted::awaits_release(&other)
                    && excluded.job(&other).is_none()
                {
                    found.push(other);
                }
            }
        }
        let mut waiting = Vec::with_capacity(found.len());
        for other in found {
            if self::key(&self.configuration_for(&other)?, &other.request)? == *key {
                waiting.push(other);
            }
        }
        Ok(waiting)
    }

    /// Searches the indexers for the best pack of `job`'s season: the first
    /// one that holds every `wanted` episode, else the one that holds the
    /// most of them.
    fn find_season_pack(
        &self,
        config: &Config,
        record: &Record,
        job: &Job,
        wanted: &BTreeSet<u32>,
    ) -> Result<Option<Pack>> {
        let number = job.request.season;
        let deadline = Instant::now() + SEARCH;
        let (_, found, _) = integrations::search_pack_candidates(
            config,
            &season_request(record, number),
            Some(season_size(record, number)),
            deadline,
        )?;
        let mut offers: Vec<Offer> = found.into_iter().map(Offer::from).collect();
        offers.retain(|offer| !integrations::refused(&job.rejected_releases, &offer.title));
        // A pack other episodes of the season came from serves this one too.
        let used = self.packs_of(record, number)?;
        offers.sort_by_key(|offer| !used.contains(&offer.title));
        let mut best: Option<Pack> = None;
        for offer in offers.into_iter().take(MAX_INSPECTIONS) {
            if self.stopped.load(Ordering::Acquire) {
                return Err("Pack search stopped".into());
            }
            if Instant::now() >= deadline {
                break;
            }
            let title = offer.title.clone();
            let pack = match self.read_pack(record, number, offer, deadline) {
                Ok(pack) => pack,
                // A pack no network could read says nothing of the season.
                Err(error) if self.network_waiting() => return Err(error),
                Err(error) => {
                    crate::debug!("Season pack {title} is not used: {error}");
                    continue;
                }
            };
            let held = pack.holds(wanted);
            if held > best.as_ref().map_or(0, |best| best.holds(wanted)) {
                best = Some(pack);
                if held == wanted.len() {
                    break;
                }
            }
        }
        Ok(best)
    }

    /// The titles of the packs the episodes of a season came from.
    fn packs_of(&self, record: &Record, number: u32) -> Result<BTreeSet<String>> {
        let mut jobs = lock(&self.store)?;
        let mut titles = BTreeSet::new();
        for ep in record.plan.episodes.iter().filter(|ep| ep.season == number) {
            let media = record.episode_request(ep).media_key();
            if let Some(job) = jobs.current_media_job(&media)?
                && job.state != "cancelled"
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
        record: &Record,
        number: u32,
        offer: Offer,
        deadline: Instant,
    ) -> Result<Pack> {
        self.torrent_publication()?;
        let deadline = deadline.min(Instant::now() + METADATA_WAIT);
        let metadata = inspect_metadata(&*self.torrent_network, &offer.url, deadline)?;
        let season: BTreeSet<_> = record
            .plan
            .episodes
            .iter()
            .filter(|ep| ep.season == number)
            .map(|ep| (ep.season, ep.episode))
            .collect();
        let files = map_files(record, &season, &metadata, number)?
            .into_iter()
            .map(|file| {
                let length = metadata
                    .files
                    .iter()
                    .find(|known| known.path == file.file_path)
                    .map_or(0, |known| known.length);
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
        let Some((file, length)) = pack.files.get(&job.request.episode) else {
            return Ok(None);
        };
        if integrations::refused(&job.rejected_releases, &pack.offer.title) {
            return Ok(None);
        }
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
    /// episode again.
    pub(crate) fn forget_season_pack(&self, job: &Job) -> Result<()> {
        if job.request.kind == "episode" && self.config().series_packs_enabled {
            let key = key(&self.configuration_for(job)?, &job.request)?;
            lock(&self.season_packs)?.forget(&key, store::now(), RETRY_SECS);
        }
        Ok(())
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
        if !config.series_packs_enabled || !crate::wanted::awaits_release(job) {
            return Ok(PackInFeed::Episode);
        }
        let Some(record) = self.finished_season(job, false)? else {
            return Ok(PackInFeed::Episode);
        };
        // A request left to IRC announcements is never searched.
        if crate::irc::routing::selection_from_irc(
            &self.config(),
            job,
            &*lock(&self.requester_store)?,
            self.title_binding(&job.request)?.as_deref(),
        )? {
            return Ok(PackInFeed::Episode);
        }
        // Its own search is still to come, and tries packs first.
        if job.state != "wanted" {
            return Ok(PackInFeed::Search);
        }
        let number = job.request.season;
        let request = season_request(&record, number);
        let episodes = season_size(&record, number);
        let offered = entries.iter().any(|entry| {
            super::season_title_matches(&request, &entry.release.title)
                && !integrations::refused(&job.rejected_releases, &entry.release.title)
                && integrations::assess_feed_pack(config, &request, entry, source, episodes)
                    .is_some()
        });
        if !offered {
            return Ok(PackInFeed::Episode);
        }
        // The last search of the season did not know this pack.
        lock(&self.season_packs)?.forget(&key(config, &job.request)?, store::now(), 0);
        Ok(PackInFeed::Offered)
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
    fn search(at: u64, episodes: &[u32], pack: Option<Arc<Pack>>) -> Search {
        Search {
            at,
            running: false,
            episodes: episodes.iter().copied().collect(),
            pack,
        }
    }

    #[test]
    fn a_season_search_answers_for_its_episodes_until_it_is_old_or_its_pack_refused() {
        let mut packs = SeasonPacks::default();
        let season = [1; 32];
        let recall = |packs: &SeasonPacks, episode, refused: &[String], now| match packs
            .recall(&season, episode, refused, now, 100)
        {
            Known::Nothing => "nothing",
            Known::Running => "running",
            Known::Pack(_) => "pack",
            Known::Missing => "missing",
        };
        assert_eq!(recall(&packs, 1, &[], 0), "nothing");
        packs.insert(
            season,
            search(50, &[1, 2, 3], Some(pack("Pack", &[1, 2, 4]))),
        );
        assert_eq!(recall(&packs, 1, &[], 149), "pack");
        assert_eq!(recall(&packs, 1, &[], 150), "nothing");
        // It was looked for, and the pack lacks it.
        assert_eq!(recall(&packs, 3, &[], 60), "missing");
        // The pack holds an episode nobody asked for then.
        assert_eq!(recall(&packs, 4, &[], 60), "pack");
        assert_eq!(recall(&packs, 5, &[], 60), "nothing");
        // A request that refused the pack looks for another one.
        assert_eq!(recall(&packs, 1, &["Pack".into()], 60), "nothing");
        packs.insert(season, search(50, &[1], None));
        assert_eq!(recall(&packs, 1, &[], 60), "missing");
        assert_eq!(recall(&packs, 2, &[], 60), "nothing");
        // A clock set back does not keep an answer for ever.
        packs.insert(season, search(500, &[1], None));
        assert_eq!(recall(&packs, 1, &[], 60), "nothing");
        packs.insert(season, search(50, &[1], None));
        packs.forget(&season, 60, 20);
        assert_eq!(recall(&packs, 1, &[], 60), "missing");
        packs.forget(&season, 70, 20);
        assert_eq!(recall(&packs, 1, &[], 70), "nothing");
    }

    #[test]
    fn one_search_of_a_season_runs_at_a_time_and_a_failed_one_leaves_nothing() {
        let packs = Mutex::new(SeasonPacks::default());
        let season = [1; 32];
        let running = Running::start(&packs, season).unwrap().unwrap();
        assert!(Running::start(&packs, season).unwrap().is_none());
        assert!(Running::start(&packs, [2; 32]).unwrap().is_some());
        // A retry does not stop it.
        lock(&packs).unwrap().forget(&season, u64::MAX, 0);
        assert!(Running::start(&packs, season).unwrap().is_none());
        drop(running);
        assert!(lock(&packs).unwrap().0.is_empty());
        let running = Running::start(&packs, season).unwrap().unwrap();
        running.finish(BTreeSet::from([1]), None).unwrap();
        assert!(!lock(&packs).unwrap().0[&season].running);
    }

    #[test]
    fn remembered_seasons_are_bounded_and_a_running_search_is_never_dropped() {
        let mut packs = SeasonPacks::default();
        let key = |n: usize| {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&n.to_be_bytes());
            key
        };
        let mut running = search(0, &[], None);
        running.running = true;
        packs.insert(key(0), running);
        for n in 1..=MAX_SEASONS {
            packs.insert(key(n), search(n as u64, &[], None));
        }
        assert_eq!(packs.0.len(), MAX_SEASONS);
        assert!(packs.0.contains_key(&key(0)));
        assert!(!packs.0.contains_key(&key(1)));
        assert!(packs.0.contains_key(&key(MAX_SEASONS)));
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
