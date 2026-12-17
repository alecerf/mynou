//! Season packs that upgrade library episodes. Such a pack takes the path of
//! an automatic pack: only the files of the episodes it replaces download,
//! bound to the inspected torrent, and each file replaces its episode as any
//! upgrade does, once it is imported and verified.
use super::automatic::{alternate_numbering, map_files, season_request, season_size};
use super::{PackEpisode, PackOrigin};
use crate::{
    Result,
    config::Source,
    crypto::sha256,
    engine::{Engine, lock},
    integrations::{self, FeedEntry, SelectedRelease, WatchCandidate},
    json::{self, Value},
    library::{adopted, assess_current, import_exists, upgrades},
    requesters::engine::interest,
    selection::{Assessment, Profile},
    series::Record,
    store::{self, Job, PackChild, RecordedRelease},
    torrent::inspect_metadata,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// Time to read the file list of a pack.
pub(super) const METADATA_WAIT: Duration = Duration::from_secs(10);
/// Packs whose file list is read for one season at most.
pub(super) const MAX_INSPECTIONS: usize = 8;
/// Feeds and monitoring read the file list of one pack once in this time.
const INSPECTION_RETRY_SECS: u64 = 6 * 3_600;
/// Packs remembered as read, the oldest forgotten first.
const MAX_INSPECTED: usize = 256;

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The packs feeds and monitoring read the file list of, by the digest of
/// their link: each is read once in a while however often it is offered.
/// Kept while the service runs.
#[derive(Default)]
pub(crate) struct Inspected(BTreeMap<[u8; 32], u64>);

impl Inspected {
    fn recent(&self, url: &str, now: u64) -> bool {
        self.0
            .get(&sha256(url.as_bytes()))
            .is_some_and(|at| now < at.saturating_add(INSPECTION_RETRY_SECS))
    }
    fn insert(&mut self, url: &str, now: u64) {
        let key = sha256(url.as_bytes());
        if self.0.len() >= MAX_INSPECTED && !self.0.contains_key(&key) {
            let oldest = self.0.iter().min_by_key(|(_, at)| **at);
            if let Some((&oldest, _)) = oldest {
                self.0.remove(&oldest);
            }
        }
        self.0.insert(key, now);
    }
}

/// A library episode a season pack may replace, and how its profile judges
/// the file it has now.
struct Target {
    number: (u32, u32),
    parent: Job,
    profile_name: String,
    profile: Profile,
    current: Assessment,
}

/// A season of a tracked series and the library episodes a pack may
/// replace: current, monitored, wanted, with a recorded release and their
/// file in place, not shared with another episode and not upgrading already.
struct Season {
    record: Record,
    number: u32,
    request: store::Request,
    episodes: u32,
    targets: Vec<Target>,
    /// The targets are damaged files the owner asked to replace: a pack of
    /// the same quality replaces them ([`Profile::keeps_quality`]).
    replacement: bool,
}

/// A damaged library episode a season pack may replace, and how its
/// profile judges the file: its replacement is never of a lower quality.
pub(crate) struct Damaged {
    pub(crate) parent: Job,
    pub(crate) current: Assessment,
}

/// A season pack a feed or a search offers.
#[derive(Clone)]
pub(super) struct Offer {
    pub(super) url: String,
    pub(super) title: String,
    pub(super) profile: String,
    pub(super) source_id: Option<String>,
    pub(super) size_bytes: Option<u64>,
}

impl Offer {
    /// The provenance of the files this pack gives to episodes of season
    /// `number` of `record`; `members` names what takes them.
    pub(super) fn origin(
        &self,
        record: &Record,
        number: u32,
        torrent_id: &str,
        members: (&str, Vec<Value>),
    ) -> PackOrigin {
        let mut scope = Value::object();
        scope.insert("series_id", record.id.clone());
        scope.insert("series_revision", record.revision.to_string());
        scope.insert("season", number);
        scope.insert("torrent_id", torrent_id.to_owned());
        scope.insert(members.0, Value::Array(members.1));
        let candidate = format!("{}\0{}", self.url, self.title);
        PackOrigin {
            series_id: record.id.clone(),
            series_revision: record.revision,
            season: number,
            scope_id: hex(&sha256(json::stringify(&scope).as_bytes())),
            candidate_id: hex(&sha256(candidate.as_bytes())),
            torrent_id: torrent_id.to_owned(),
            release: RecordedRelease {
                source_id: self.source_id.clone(),
                size_bytes: self.size_bytes,
                title: self.title.clone(),
                profile: self.profile.clone(),
            },
        }
    }
}

impl From<SelectedRelease> for Offer {
    fn from(release: SelectedRelease) -> Self {
        Self {
            url: release.url,
            title: release.title,
            profile: release.profile,
            source_id: release.source_id,
            size_bytes: release.size_bytes,
        }
    }
}

impl From<WatchCandidate> for Offer {
    fn from(candidate: WatchCandidate) -> Self {
        Self {
            url: candidate.url,
            title: candidate.title,
            profile: candidate.profile,
            source_id: candidate.source_id,
            size_bytes: candidate.size_bytes,
        }
    }
}

/// A pack read and mapped: for each target it holds, the target and its file.
struct Plan {
    offer: Offer,
    torrent_id: String,
    files: Vec<(usize, PackEpisode, u64)>,
}

/// What came of the packs offered for a season.
enum Choice {
    Plan(Plan),
    /// A pack has to be read and too little time is left.
    Later,
    /// No pack upgrades the season.
    Rejected,
}

/// What offering a feed's season packs to one library episode did.
pub(crate) enum FeedPack {
    /// No pack of the feed upgrades the episode's season.
    Skipped,
    /// Upgrades recorded for this many episodes of the season.
    Queued(u32),
    /// A pack has to be read: offer it again with the time of a new window.
    Later,
    /// The source is no longer watched under the same policy.
    Revoked,
}

impl Season {
    /// Whether the pack would replace every target, judged by its name with
    /// the target's profile, as single-episode upgrades are judged: a target
    /// the pack would not improve, or that refused it, rejects the pack for
    /// the whole season.
    fn improved(&self, offer: &Offer) -> bool {
        !self.targets.is_empty()
            && self.targets.iter().all(|target| {
                let parent = &target.parent;
                let candidate = target.profile.assess_with_runtime(
                    &offer.title,
                    &self.request.title,
                    offer.size_bytes,
                    Some(self.episodes),
                    self.request.runtime_minutes,
                    self.request.original_language.as_deref(),
                );
                let better = if self.replacement {
                    // Never the damaged file's own release, which a single
                    // search may still take when nothing else fits: the
                    // release of the file in place, never that of an earlier
                    // attempt to replace it, which the attempt keeps.
                    parent
                        .release
                        .as_ref()
                        .is_none_or(|release| release.title != offer.title)
                        && target.profile.keeps_quality(&candidate, &target.current)
                } else {
                    upgrades(
                        parent,
                        &target.profile,
                        &target.current,
                        &candidate,
                        &offer.title,
                    )
                };
                parent.acquisition_url.as_deref() != Some(offer.url.as_str())
                    && parent.request.source_url.as_deref() != Some(offer.url.as_str())
                    && !integrations::refused(&parent.rejected_releases, &offer.title)
                    && better
            })
    }

    /// Whether every target has reached the cutoff of its profile: then only
    /// a proper of its own release could replace it, which a pack seldom is.
    fn settled(&self) -> bool {
        self.targets
            .iter()
            .all(|target| target.profile.cutoff_reached(&target.current))
    }

    fn report(&self) -> Value {
        let mut value = Value::object();
        value.insert("series_id", self.record.id.clone());
        value.insert("season", self.number);
        value.insert("catalog_episodes", self.episodes);
        let episodes = self.targets.iter().map(|target| {
            let mut row = Value::object();
            row.insert("episode", target.number.1);
            row.insert("job_id", target.parent.id.clone());
            row.insert("adopted", adopted(&target.parent));
            row.insert("profile", target.profile_name.clone());
            row.insert("current_assessment", target.current.to_json());
            row
        });
        value.insert("library_episodes", Value::Array(episodes.collect()));
        value
    }
}

impl Engine {
    /// The library episodes of `season` of the series `record` a pack may
    /// replace; `None` when sources number the season otherwise, as file
    /// names then cannot tell the episodes apart. Reads no network.
    fn pack_season(&self, record: Record, number: u32) -> Result<Option<Season>> {
        if number > 9999 || alternate_numbering(&record, number) {
            return Ok(None);
        }
        let mut parents = Vec::new();
        // An excluded episode is not upgraded: its file stays as it is.
        let excluded = self.exclusion_set()?;
        {
            let requesters = lock(&self.requester_store)?;
            let mut jobs = lock(&self.store)?;
            for episode in record.plan.episodes.iter().filter(|ep| ep.season == number) {
                let media = record.episode_request(episode).media_key();
                let Some(job) = jobs.current_media_job(&media)? else {
                    continue;
                };
                if job.state == "ready"
                    && excluded.job(&job).is_none()
                    && job.request.kind == "episode"
                    && !job.imports.is_empty()
                    && job.release.is_some()
                    && job.monitored
                    && job.shared_file.is_none()
                    && jobs.is_library_tip(&job.id)?
                    && jobs.pending_for(&media)?.is_none()
                    && interest(&*requesters, &job, &self.config())?
                {
                    parents.push(((episode.season, episode.episode), job));
                }
            }
        }
        let mut targets = Vec::with_capacity(parents.len());
        for (episode, parent) in parents {
            if !import_exists(&parent) {
                continue;
            }
            let config = self.configuration_for(&parent)?;
            let (name, profile) = config.selection.profile("episode")?;
            let Some(current) = assess_current(profile, &parent) else {
                continue;
            };
            targets.push(Target {
                number: episode,
                parent,
                profile_name: name.into(),
                profile: profile.clone(),
                current,
            });
        }
        Ok(Some(Season {
            request: season_request(&record, number),
            episodes: season_size(&record, number),
            record,
            number,
            targets,
            replacement: false,
        }))
    }

    /// Whether the pack already gave a target a new version, whatever came
    /// of it: a pack is used once for an episode. A replacement the owner
    /// asks for again is the exception: an earlier attempt from the pack that
    /// failed for a reason other than its release, such as a busy library
    /// folder, does not use it up; it goes on from what it holds
    /// ([`Engine::resumable`]).
    fn pack_used(&self, season: &Season, offer: &Offer) -> Result<bool> {
        let mut earlier = Vec::new();
        {
            let mut jobs = lock(&self.store)?;
            for target in &season.targets {
                let mut request = target.parent.request.clone();
                request.source_path = None;
                request.source_url = Some(offer.url.clone());
                if let Some(job) = jobs.by_key(&request.canonical_key())? {
                    let own = job.upgrade_parent.as_ref() == Some(&target.parent.id);
                    earlier.push((job, own));
                }
            }
        }
        // Read without the journal lock: the download client is asked.
        Ok(earlier
            .iter()
            .any(|(job, own)| !(season.replacement && *own && self.resumable(job))))
    }

    /// Reads the file list of the pack and finds the file of each target it
    /// holds. Holds no lock during network I/O.
    fn map_pack(&self, season: &Season, offer: &Offer, deadline: Instant) -> Result<Plan> {
        self.torrent_publication()?;
        let deadline = deadline.min(Instant::now() + METADATA_WAIT);
        let metadata = inspect_metadata(&*self.torrent_network, &offer.url, deadline)?;
        let wanted: BTreeMap<_, _> = season
            .targets
            .iter()
            .enumerate()
            .map(|(index, target)| (target.number, index))
            .collect();
        let desired: BTreeSet<_> = wanted.keys().copied().collect();
        let mut files = Vec::new();
        for file in map_files(&season.record, &desired, &metadata, season.number)? {
            let length = metadata
                .files
                .iter()
                .find(|known| known.path == file.file_path)
                .map_or(0, |known| known.length);
            let Some(&index) = wanted.get(&(file.season, file.episode)) else {
                continue;
            };
            files.push((index, file, length));
        }
        if files.is_empty() {
            return Err("The pack holds none of the library episodes it would upgrade".into());
        }
        Ok(Plan {
            offer: offer.clone(),
            torrent_id: metadata.id,
            files,
        })
    }

    /// The best of `offers`, ranked best first, that upgrades the season.
    /// Feeds and monitoring `remember` the packs they read, and a `patient`
    /// feed reads a pack only with the time of a new window. Each decision
    /// is told in `decisions`.
    fn choose_pack(
        &self,
        season: &Season,
        offers: Vec<Offer>,
        deadline: Instant,
        (remember, patient): (bool, bool),
        decisions: &mut Vec<Value>,
    ) -> Result<Choice> {
        let mut inspected = 0;
        for offer in offers {
            let mut decision = Value::object();
            decision.insert("title", integrations::report_text(&offer.title, 2_048));
            let status = if !season.improved(&offer) {
                "not_an_upgrade"
            } else if self.pack_used(season, &offer)? {
                "already_used"
            } else if remember && lock(&self.packs_read)?.recent(&offer.url, store::now()) {
                "recently_inspected"
            } else if inspected == MAX_INSPECTIONS {
                "not_inspected"
            } else if patient && Instant::now() + METADATA_WAIT > deadline {
                return Ok(Choice::Later);
            } else {
                inspected += 1;
                let mapped = self.map_pack(season, &offer, deadline);
                if remember {
                    lock(&self.packs_read)?.insert(&offer.url, store::now());
                }
                match mapped {
                    Ok(plan) => {
                        decision.insert("decision", "mapped");
                        decisions.push(decision);
                        return Ok(Choice::Plan(plan));
                    }
                    Err(error) => {
                        decision.insert("reason", integrations::report_text(&error, 512));
                        "unmapped"
                    }
                }
            };
            decision.insert("decision", status);
            decisions.push(decision);
        }
        Ok(Choice::Rejected)
    }

    /// Records the upgrades of the plan: one per library episode the pack
    /// holds, each replacing its episode once its file is imported. A
    /// replacement's earlier attempt from the pack, which [`Self::pack_used`]
    /// lets through, is queued again.
    fn record_pack(&self, season: &Season, plan: &Plan) -> Result<Vec<Job>> {
        let parents: Vec<_> = plan
            .files
            .iter()
            .map(|(index, _, _)| Value::from(season.targets[*index].parent.id.clone()))
            .collect();
        let origin = plan.offer.origin(
            &season.record,
            season.number,
            &plan.torrent_id,
            ("parents", parents),
        );
        let children: Vec<_> = plan
            .files
            .iter()
            .map(|(index, file, length)| {
                let target = &season.targets[*index];
                let mut request = target.parent.request.clone();
                request.source_path = None;
                request.source_url = Some(plan.offer.url.clone());
                PackChild {
                    parent: target.parent.id.clone(),
                    request,
                    file: file.file_path.clone(),
                    release: RecordedRelease {
                        source_id: plan.offer.source_id.clone(),
                        size_bytes: Some(*length),
                        title: plan.offer.title.clone(),
                        profile: target.profile_name.clone(),
                    },
                }
            })
            .collect();
        let children = {
            let _publication = self.torrent_publication()?;
            lock(&self.store)?.submit_pack_upgrades(&origin, &children, season.replacement)?
        };
        if !season.replacement {
            return Ok(children);
        }
        // An earlier attempt from the pack goes on from what it holds: its
        // transfer, complete or not, rather than a new download.
        Ok(children
            .into_iter()
            .map(|child| {
                if self.resumable(&child) {
                    self.retry(&child.id).unwrap_or(child)
                } else {
                    child
                }
            })
            .collect())
    }

    /// Looks for a season pack that replaces the damaged library episodes
    /// `damaged`, all of one season of a tracked series, and records a
    /// replacement for each one the best fitting pack holds. Returns the new
    /// versions; the episodes the pack does not hold are left to a search of
    /// their own, and nothing is recorded when no pack fits.
    pub(crate) fn replacement_pack(
        &self,
        damaged: Vec<Damaged>,
        deadline: Instant,
    ) -> Result<Vec<Job>> {
        let Some(first) = damaged.first() else {
            return Ok(Vec::new());
        };
        let number = first.parent.request.season;
        let Some(record) = self.season_of(&first.parent)? else {
            return Ok(Vec::new());
        };
        if number > 9999 || alternate_numbering(&record, number) {
            return Ok(Vec::new());
        }
        let mut targets = Vec::with_capacity(damaged.len());
        for item in damaged {
            let media = item.parent.request.media_key();
            let Some(episode) =
                record.plan.episodes.iter().find(|ep| {
                    ep.season == number && record.episode_request(ep).media_key() == media
                })
            else {
                continue;
            };
            let config = self.configuration_for(&item.parent)?;
            let (name, profile) = config.selection.profile("episode")?;
            targets.push(Target {
                number: (episode.season, episode.episode),
                parent: item.parent,
                profile_name: name.into(),
                profile: profile.clone(),
                current: item.current,
            });
        }
        let season = Season {
            request: season_request(&record, number),
            episodes: season_size(&record, number),
            record,
            number,
            targets,
            replacement: true,
        };
        if season.targets.is_empty() {
            return Ok(Vec::new());
        }
        let config = self.configuration_for_request(&season.request)?;
        let (_, found, _) = integrations::search_pack_candidates(
            &config,
            &season.request,
            Some(season.episodes),
            deadline,
        )?;
        let offers = found.into_iter().map(Offer::from).collect();
        match self.choose_pack(&season, offers, deadline, (false, false), &mut Vec::new())? {
            Choice::Plan(plan) => self.record_pack(&season, &plan),
            Choice::Later | Choice::Rejected => Ok(Vec::new()),
        }
    }

    /// Searches the indexers for a season pack that upgrades the library
    /// episodes of `season` of the tracked series `id`, reads the file list
    /// of the best ones, and with `apply` records an upgrade for each library
    /// episode the chosen pack holds. Without `apply` nothing is recorded.
    pub fn season_pack_upgrade(&self, id: &str, season: u32, apply: bool) -> Result<Value> {
        if apply && self.read_only {
            return Err("Season pack upgrades require writable storage".into());
        }
        if !self.config().downloads_enabled {
            return Err("Season pack upgrades wait while downloads are off".into());
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        let record = {
            let mut series = lock(&self.series_store)?;
            series.get(id)?.ok_or("Unknown tracked series")?
        };
        if !record.plan.episodes.iter().any(|ep| ep.season == season) {
            return Err("Season is absent from the accepted catalog plan".into());
        }
        let season = self
            .pack_season(record, season)?
            .ok_or("Alternate source numbering requires explicit pack file mappings")?;
        let mut report = season.report();
        report.insert("apply", apply);
        let mut decisions = Vec::new();
        let choice = if season.targets.is_empty() {
            Choice::Rejected
        } else {
            let config = self.configuration_for_request(&season.request)?;
            let (_, found, _) = integrations::search_pack_candidates(
                &config,
                &season.request,
                Some(season.episodes),
                deadline,
            )?;
            let offers = found.into_iter().map(Offer::from).collect();
            self.choose_pack(&season, offers, deadline, (false, false), &mut decisions)?
        };
        report.insert("candidates", Value::Array(decisions));
        let mut rows = Vec::new();
        let mut queued = 0_u32;
        if let Choice::Plan(plan) = choice {
            let children = if apply {
                self.record_pack(&season, &plan)?
            } else {
                Vec::new()
            };
            queued = children.len() as u32;
            for (at, (index, file, _)) in plan.files.iter().enumerate() {
                let target = &season.targets[*index];
                let mut row = Value::object();
                row.insert("episode", target.number.1);
                row.insert("job_id", target.parent.id.clone());
                row.insert(
                    "file_path",
                    integrations::report_text(&file.file_path, 4_096),
                );
                if let Some(child) = children.get(at) {
                    row.insert("upgrade_job_id", child.id.clone());
                }
                rows.push(row);
            }
            report.insert(
                "pack_title",
                integrations::report_text(&plan.offer.title, 2_048),
            );
        }
        report.insert("upgrades", Value::Array(rows));
        report.insert("queued", queued);
        Ok(report)
    }

    /// The tracked series season of the library episode `job`.
    fn season_of(&self, job: &Job) -> Result<Option<Record>> {
        let media = job.request.media_key();
        let records = lock(&self.series_store)?.retained(job.request.tmdb_id)?;
        let holds = |record: &Record| {
            record
                .plan
                .episodes
                .iter()
                .any(|ep| record.episode_request(ep).media_key() == media)
        };
        Ok(records.into_iter().find(holds))
    }

    /// Monitoring's search for a season pack that upgrades the season of the
    /// library episode `job`: the upgrades it recorded. A season whose every
    /// episode has reached its cutoff is not searched.
    pub(crate) fn monitor_season_pack(&self, job: &Job, deadline: Instant) -> Result<u32> {
        let Some(record) = self.season_of(job)? else {
            return Ok(0);
        };
        let Some(season) = self.pack_season(record, job.request.season)? else {
            return Ok(0);
        };
        if season.targets.is_empty() || season.settled() {
            return Ok(0);
        }
        let config = self.configuration_for_request(&season.request)?;
        let (_, found, _) = integrations::search_pack_candidates(
            &config,
            &season.request,
            Some(season.episodes),
            deadline,
        )?;
        let offers = found.into_iter().map(Offer::from).collect();
        match self.choose_pack(&season, offers, deadline, (true, false), &mut Vec::new())? {
            Choice::Plan(plan) => Ok(self.record_pack(&season, &plan)?.len() as u32),
            Choice::Later | Choice::Rejected => Ok(0),
        }
    }

    /// Offers the season packs among a feed's new `entries` to the season of
    /// the library episode `job`, once per season in a window (`seen`). A
    /// pack is read at the start of a window only (`fresh_window`): the
    /// feed's time is short.
    pub(crate) fn feed_season_pack(
        &self,
        source: &Source,
        policy_revision: u64,
        job: &Job,
        entries: &[&FeedEntry],
        seen: &mut BTreeSet<(String, u32)>,
        (deadline, fresh_window): (Instant, bool),
    ) -> Result<FeedPack> {
        if job.request.kind != "episode" || !job.monitored || job.shared_file.is_some() {
            return Ok(FeedPack::Skipped);
        }
        let mut probe = job.request.clone();
        probe.kind = "series".into();
        probe.episode = 0;
        if !entries
            .iter()
            .any(|entry| super::season_title_matches(&probe, &entry.release.title))
        {
            return Ok(FeedPack::Skipped);
        }
        let Some(record) = self.season_of(job)? else {
            return Ok(FeedPack::Skipped);
        };
        if seen.contains(&(record.id.clone(), job.request.season)) {
            return Ok(FeedPack::Skipped);
        }
        let Some(season) = self.pack_season(record, job.request.season)? else {
            return Ok(FeedPack::Skipped);
        };
        let config = self.configuration_for_request(&season.request)?;
        let mut found: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                integrations::assess_feed_pack(
                    &config,
                    &season.request,
                    entry,
                    source,
                    season.episodes,
                )
            })
            .collect();
        found.sort_by(|a, b| b.beats(a).cmp(&a.beats(b)));
        let offers = found.into_iter().map(Offer::from).collect();
        let timing = (true, !fresh_window);
        let choice = self.choose_pack(&season, offers, deadline, timing, &mut Vec::new())?;
        let plan = match choice {
            Choice::Later => return Ok(FeedPack::Later),
            Choice::Rejected => {
                seen.insert((season.record.id.clone(), season.number));
                return Ok(FeedPack::Skipped);
            }
            Choice::Plan(plan) => plan,
        };
        seen.insert((season.record.id.clone(), season.number));
        {
            let _publication = self.source_publication(source.options.protection)?;
            let mut policy = lock(&self.indexer_store)?;
            let source_id = crate::indexers::feed::source_id(source);
            let (enabled, revision) = policy.authorization(&source_id)?;
            if !enabled || revision != policy_revision || !source.options.watched() {
                return Ok(FeedPack::Revoked);
            }
        }
        match self.record_pack(&season, &plan) {
            Ok(children) => Ok(FeedPack::Queued(children.len() as u32)),
            Err(error)
                if matches!(
                    error.as_str(),
                    "an upgrade for this media is already pending"
                        | "upgrade source URL is already owned by an unrelated request"
                        | "an upgrade requires a monitored current library import with a release baseline"
                ) =>
            {
                Ok(FeedPack::Skipped)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_pack_is_read_again_only_after_a_while_and_the_memory_is_bounded() {
        let mut inspected = Inspected::default();
        inspected.insert("first", 100);
        assert!(inspected.recent("first", 100 + INSPECTION_RETRY_SECS - 1));
        assert!(!inspected.recent("first", 100 + INSPECTION_RETRY_SECS));
        assert!(!inspected.recent("second", 100));
        for n in 0..MAX_INSPECTED {
            inspected.insert(&format!("pack-{n}"), 200 + n as u64);
        }
        assert_eq!(inspected.0.len(), MAX_INSPECTED);
        // The oldest was forgotten to make room.
        assert!(!inspected.recent("first", 300));
        let newest = format!("pack-{}", MAX_INSPECTED - 1);
        assert!(inspected.recent(&newest, 300));
    }
}
