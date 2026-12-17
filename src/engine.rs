//! Durable orchestration. Locks never cover imports or Plex requests.
mod activity;
#[cfg(test)]
mod import_tests;
#[cfg(test)]
mod kept_seeding_tests;
mod readings;
#[cfg(test)]
mod refusal_tests;
mod rows;
pub(crate) mod schedule;
#[cfg(test)]
mod schedule_tests;
mod startup;
#[cfg(test)]
mod startup_tests;
mod stats;
#[cfg(test)]
mod status_tests;
#[cfg(test)]
mod storage_tests;

use crate::{
    Result,
    config::Config,
    integrations::{self, SweepCursor},
    json::Value,
    media, organizer,
    pack::PackFirst,
    stopping, storage,
    store::{self, Job, RecordedRelease, Request, Store},
    torrent::{Client, FilePriority, SelectionUpdate, TransferPolicy},
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Watchlist pages read by one single-account sync pass.
const WATCHLIST_PAGES: usize = 8;

/// Bounded native-transfer list query. Transfer cursors belong to the transfer
/// index, independently of job and request-reference cursors.
pub struct TransferPageQuery {
    pub after: Option<String>,
    pub limit: usize,
}

impl TransferPageQuery {
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 256 {
            return Err("Transfer page query is too large".into());
        }
        let mut query = Self {
            after: None,
            limit: 50,
        };
        let mut seen = std::collections::BTreeSet::new();
        for pair in text.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').ok_or("Invalid transfer page query")?;
            if !seen.insert(name) {
                return Err("Duplicate transfer page query field".into());
            }
            match name {
                "after"
                    if value.len() == 128 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
                {
                    query.after = Some(value.to_owned());
                }
                "limit" => {
                    query.limit = value
                        .parse()
                        .ok()
                        .filter(|limit| (1..=200).contains(limit) && !value.starts_with('0'))
                        .ok_or("Transfer page limit must be 1 to 200")?;
                }
                "after" => return Err("Invalid transfer page cursor".into()),
                _ => return Err("Unknown transfer page query field".into()),
            }
        }
        Ok(query)
    }
}

pub struct Engine {
    /// The settings it runs with; see [`Engine::config`].
    running: crate::config::Running,
    pub store: Arc<Mutex<Store>>,
    pub(crate) series_store: Mutex<crate::series::SeriesStore>,
    pub(crate) series_refresh_lock: Mutex<()>,
    /// Scopes whose records could not be read, skipped until the instant.
    pub(crate) series_unreadable: Mutex<std::collections::BTreeMap<String, std::time::Instant>>,
    downloads: OnceLock<Client>,
    /// The one network of torrent transfers and metadata inspection.
    pub(crate) torrent_network: Arc<dyn crate::torrent::transport::Network>,
    /// The network of protected indexers, IRC sources and TMDB: the VPN.
    pub(crate) source_network: Arc<dyn crate::torrent::transport::Network>,
    /// Torrents go through the VPN, so transfers wait for it.
    pub(crate) torrents_protected: bool,
    /// Indexers and IRC go through the VPN, so searches wait for it.
    sources_protected: bool,
    pub(crate) vpn: Option<Arc<crate::vpn::Operator>>,
    pub(crate) vpn_gate: Option<Arc<crate::vpn::Gate>>,
    start_downloads: bool,
    startup: Mutex<startup::Startup>,
    startup_runner: Mutex<()>,
    /// Startup validation has not completed: mutations stay refused.
    pub(crate) starting: AtomicBool,
    /// When the native client started opening, in seconds since the epoch;
    /// zero while it is not opening.
    client_opening: AtomicU64,
    /// Leaf lock: why the native client last failed to open, until it opens.
    client_error: Mutex<Option<String>>,
    transfer_sweep: Mutex<Option<String>>,
    pub(crate) manual_sweep: Mutex<crate::manual::ManualSweep>,
    pub(crate) sync_lock: Mutex<()>,
    pub(crate) requester_store: Mutex<crate::requesters::RequesterStore>,
    pub(crate) irc_store: Mutex<crate::irc::AnnouncementStore>,
    pub(crate) irc_runtime: Mutex<crate::irc::client::Runtime>,
    pub(crate) irc_route_runtime: Mutex<crate::irc::routing::Runtime>,
    pub(crate) irc_lookup: Mutex<crate::irc::lookup::Queue>,
    pub(crate) irc_route_lock: Mutex<()>,
    pub(crate) indexer_store: Mutex<crate::indexers::policy::SourceStore>,
    pub(crate) feed_store: Mutex<crate::indexers::feed::FeedStore>,
    pub(crate) feed_runtime: Mutex<crate::indexers::watch::Runtime>,
    pub(crate) feed_lock: Mutex<()>,
    pub(crate) cross_seed_store: Mutex<crate::indexers::cross_seed::store::DiscoveryStore>,
    pub(crate) cross_seed_runtime: Mutex<crate::indexers::cross_seed::Runtime>,
    pub(crate) cross_seed_lock: Mutex<()>,
    pub(crate) upgrade_lock: Mutex<()>,
    /// Leaf lock: the season packs feeds and monitoring read lately.
    pub(crate) packs_read: Mutex<crate::pack::Inspected>,
    /// Leaf lock: what the last pack search of each season found.
    pub(crate) season_packs: Mutex<crate::pack::SeasonPacks>,
    /// Leaf lock: per-title profile bindings, read while other locks are held.
    pub(crate) title_profiles: Mutex<crate::profiles::TitleProfiles>,
    /// Leaf lock: the titles Mynou never acquires, read while other locks are held.
    pub(crate) exclusions: Mutex<crate::exclusions::Exclusions>,
    /// One pass at a time brings the requests in line with the exclusions.
    pub(crate) exclusion_sweep: Mutex<()>,
    pub(crate) read_only: bool,
    pub stopped: AtomicBool,
    pub last_sync_error: Mutex<Option<String>>,
    /// When the watchlist was last read whole without an error; 0 before.
    pub(crate) last_sync_at: AtomicU64,
    stats: Mutex<stats::Cache>,
    /// What the activity page lists, read from the store at most every few
    /// seconds while it is open. The store is read with it held.
    activity: Mutex<activity::Cache>,
    /// Leaf lock: the counters status last read from each store.
    readings: Mutex<readings::Readings>,
    /// Leaf lock: what the requests of each transfer say of it, read lately.
    transfer_labels: Mutex<rows::Labels>,
    pub last_upgrade_error: Mutex<Option<String>>,
    /// An upgrade that could not delete the file it replaced: the earlier
    /// version's id and what to tell. It stays until that version is deleted.
    pub(crate) earlier_kept: Mutex<Option<(String, String)>>,
    /// Leaf lock: the owner's check of the library for damaged files.
    pub(crate) library_check: Mutex<crate::library::Check>,
    /// Leaf lock: the replacements of damaged files the owner asked for.
    pub(crate) replacements: Mutex<crate::library::Replacements>,
    /// The library title by title, kept until a store changes. Taken
    /// before the locks it reads, never while one of them is held.
    pub(crate) library_titles: Mutex<crate::library::Titles>,
    /// Held for reading by an import from the choice of its folder until
    /// its job records its files; a season folder is renamed only while no
    /// import holds it. Taken before the store, never while it is held.
    pub(crate) import_gate: RwLock<()>,
    /// Leaf lock: when the season folders are looked through next.
    pub(crate) season_pass: Mutex<crate::library::SeasonPass>,
    /// Leaf lock: the passes the worker loops recorded, for the schedule.
    pub(crate) passes: schedule::Passes,
    pub last_series_error: Mutex<Option<String>>,
    /// The saved settings document, so that reading it never waits for storage.
    pub(crate) saved_settings: Mutex<Option<crate::json::Value>>,
    /// Validated settings the supervised service applies next.
    pub(crate) pending_settings: Mutex<Option<Config>>,
    /// Why the last saved settings could not be applied.
    pub(crate) settings_error: Mutex<Option<String>>,
    /// A supervised service applies saved settings at once: while it runs
    /// when they allow it, else with a new engine generation.
    pub(crate) supervised: AtomicBool,
    /// One settings change applies at a time.
    pub(crate) settings_apply: Mutex<()>,
}

/// The error of a poisoned engine lock.
const POISONED: &str = "Internal lock poisoned";

pub fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| POISONED.to_owned())
}

/// `None` while another thread holds the lock, for reports that must not wait.
pub(crate) fn try_lock<T>(mutex: &Mutex<T>) -> Result<Option<MutexGuard<'_, T>>> {
    match mutex.try_lock() {
        Ok(guard) => Ok(Some(guard)),
        Err(std::sync::TryLockError::WouldBlock) => Ok(None),
        Err(std::sync::TryLockError::Poisoned(_)) => Err(POISONED.to_owned()),
    }
}

/// Why the library unit looks for no better version, if it does not: its
/// worker runs only with monitoring, its search and downloads all on.
fn library_upgrades_off(config: &Config) -> Option<&'static str> {
    if !config.monitoring.enabled {
        Some("Looking for better versions is off (monitoring.enabled)")
    } else if !config.monitoring.search {
        Some("Searching indexers for better versions is off (monitoring.search)")
    } else if !config.downloads_enabled {
        Some("Downloads are off, so no better version is searched for")
    } else {
        None
    }
}

/// The library unit: the scan that searches indexers for better versions of
/// the films and episodes in the library, and why it is off when it is.
fn library_upgrades(mut value: Value, off: Option<&str>) -> Value {
    let state = value.get("state").and_then(Value::as_str);
    let disabled = state == Some("disabled");
    if disabled || state == Some("ready") {
        value.insert("unit", "library_upgrade_scan");
    }
    if let Some(reason) = off.filter(|_| disabled) {
        value.insert("reason", reason);
    }
    value
}

/// The transfer unit. A transfer stays due until it completes, even while it
/// runs or waits for peers, so its due age does not measure the scan's delay.
fn transfer_queue(mut value: Value) -> Value {
    if value.get("unit").is_some() {
        value.insert(
            "due_description",
            "Unfinished transfers, whether running, checking or waiting for peers. \
             Each stays due until it completes, so oldest_due_age_secs is how long \
             the oldest has been unfinished; last_completed_pass_age_secs says \
             whether the scan is late.",
        );
    }
    value
}

/// Statuses with which a .torrent link refuses a download for good: its key
/// is refused, or the torrent is gone. Asked again, it refuses again.
const FINAL_LINK_STATUSES: [u16; 4] = [401, 403, 404, 410];

/// How long a request waits before it asks a source that limits its rate
/// again, when the source does not say.
const RATE_LIMIT_SECS: u64 = 300;

/// The indexer runtime's error for a source that limits its rate, such as
/// after a 429: it holds the source back for the 429's Retry-After.
const SOURCE_RATE_LIMITED: &str = "Indexer: source rate limit reached";

/// Whether `error` says the release's .torrent link refused it for good.
fn link_refused(error: &str) -> bool {
    crate::torrent::rejected_status(error)
        .is_some_and(|status| FINAL_LINK_STATUSES.contains(&status))
}

/// The indexer `job` takes its release from, if known.
fn release_source(job: &Job) -> Option<&str> {
    job.release
        .as_ref()
        .or_else(|| job.pack_origin.as_ref().map(|origin| &origin.release))?
        .source_id
        .as_deref()
}

/// When `error` says the release's source, `source` of `sources`, limits its
/// rate, how long to wait before asking it again: what is left of the
/// source's own cooldown, which follows its Retry-After, else
/// [`RATE_LIMIT_SECS`].
fn rate_limit_wait(
    sources: &[crate::config::Source],
    source: Option<&str>,
    error: &str,
) -> Option<u64> {
    if crate::torrent::rejected_status(error) != Some(429) && error != SOURCE_RATE_LIMITED {
        return None;
    }
    let cooldown = source
        .and_then(|id| {
            sources
                .iter()
                .find(|source| crate::indexers::feed::source_id(source) == id)
        })
        .and_then(crate::indexers::cooldown);
    Some(cooldown.map_or(RATE_LIMIT_SECS, |left| left.as_secs().saturating_add(1)))
}

/// Logs the step a job just took: a download, an import, a failure. A job
/// that only waits again logs nothing.
fn log_step(previous: &str, job: &Job) {
    if previous == job.state {
        return;
    }
    let request = &job.request;
    let title = if request.kind == "episode" {
        format!(
            "{} S{:02}E{:02}",
            request.title, request.season, request.episode
        )
    } else if request.year > 0 {
        format!("{} ({})", request.title, request.year)
    } else {
        request.title.clone()
    };
    let release = job.release.as_ref().map_or("", |r| r.title.as_str());
    match job.state.as_str() {
        "downloading" => crate::info!("{title}: downloading {release} [job {}]", job.id),
        "importing" | "imported" | "ready" => {
            crate::info!("{title}: {} [job {}]", job.state, job.id);
        }
        "failed" => crate::warn!(
            "{title}: failed after {} attempt(s), {}: {} [job {}]",
            job.attempts,
            if job.next_attempt_at == 0 {
                "no automatic retry"
            } else {
                "retrying later"
            },
            job.last_error.as_deref().unwrap_or("unknown error"),
            job.id
        ),
        "wanted" => crate::info!(
            "{title}: wanted, {}; next search in {} min [job {}]",
            job.last_error.as_deref().unwrap_or("no release yet"),
            job.next_attempt_at.saturating_sub(store::now()) / 60,
            job.id
        ),
        _ => {}
    }
}

/// Keeps a background task's latest error, and logs it when it changes.
fn note_error(slot: &Mutex<Option<String>>, task: &str, error: Option<String>) {
    if let Ok(mut current) = slot.lock() {
        if *current != error {
            match &error {
                Some(error) => crate::warn!("{task}: {error}"),
                None => crate::info!("{task}: working again"),
            }
        }
        *current = error;
    }
}

impl Engine {
    /// The settings the engine runs with now. A change applied without a new
    /// engine replaces them, so code that reads several settings for one task
    /// takes them once and keeps them for the task.
    pub fn config(&self) -> Arc<Config> {
        self.running.get()
    }

    /// Runs with `config` from now on, without a new engine; returns the
    /// settings it replaces. Only `update_settings` changes them.
    pub(crate) fn replace_config(&self, config: Config) -> Arc<Config> {
        self.running.replace(config)
    }

    pub fn open(config: Config) -> Result<Arc<Self>> {
        Self::open_with_downloads(config, true)
    }

    /// Opens the journal for explicit management without starting native transfers.
    pub fn open_for_management(config: Config) -> Result<Arc<Self>> {
        Self::open_with_downloads(config, false)
    }

    /// Loads existing storage without creating, repairing, or changing its permissions.
    pub fn open_for_preview(config: Config) -> Result<Arc<Self>> {
        Self::open_operator(config, false, true, false, None)
    }

    fn open_with_downloads(config: Config, start_downloads: bool) -> Result<Arc<Self>> {
        Self::open_operator(config, start_downloads, false, false, None)
    }

    /// Opens storage behind the bounded validation and VPN readiness gates.
    pub fn open_serving(config: Config) -> Result<Arc<Self>> {
        Self::open_operator(config, true, false, true, None)
    }

    pub(crate) fn open_operator(
        config: Config,
        start_downloads: bool,
        read_only: bool,
        defer: bool,
        operator: Option<Arc<crate::vpn::Operator>>,
    ) -> Result<Arc<Self>> {
        let store = if read_only {
            Store::open_read_only(&config.store_dir)?
        } else {
            Store::open(&config.store_dir)?
        };
        let operator = operator.unwrap_or_else(|| {
            crate::vpn::Operator::load(&config.store_dir, start_downloads && !read_only)
        });
        let gate = operator.gate();
        let network: Arc<dyn crate::torrent::transport::Network> = gate.clone();
        Self::from_store(
            config,
            store,
            start_downloads,
            read_only,
            defer,
            network,
            Some((operator, gate)),
        )
    }

    /// Constructs an engine with exactly the supplied torrent network. No
    /// ordinary transport is constructed on this path. `start_downloads=false`
    /// supports metadata-only management without a native transfer worker.
    /// The network is immutable for this engine's lifetime: stop/drop the old
    /// engine before opening another generation or changing protection mode.
    /// Operator-managed engines instead use the supervised VPN control plane.
    pub fn open_with_network(
        config: Config,
        network: Arc<dyn crate::torrent::transport::Network>,
        start_downloads: bool,
    ) -> Result<Arc<Self>> {
        network.publication()?;
        let store = Store::open(&config.store_dir)?;
        Self::from_store(config, store, start_downloads, false, false, network, None)
    }

    /// Checks stop/revocation under the transport's publication lease. Keep
    /// this lease through publishing a report or committing inspected metadata;
    /// never hold it while doing network I/O.
    pub(crate) fn torrent_publication(
        &self,
    ) -> Result<Box<dyn crate::torrent::transport::Publication + '_>> {
        let publication = self.torrent_network.publication()?;
        if self.stopped.load(Ordering::Acquire) {
            return Err("Torrent operation stopped".into());
        }
        Ok(publication)
    }

    fn from_store(
        mut config: Config,
        mut store: Store,
        start_downloads: bool,
        read_only: bool,
        defer: bool,
        torrent_network: Arc<dyn crate::torrent::transport::Network>,
        operator: Option<(Arc<crate::vpn::Operator>, Arc<crate::vpn::Gate>)>,
    ) -> Result<Arc<Self>> {
        // While the VPN is on, the settings choose what goes through it; with
        // it off, everything is direct. A supplied network carries all of it.
        let protecting = operator
            .as_ref()
            .is_none_or(|(operator, _)| operator.protecting());
        let torrents_protected = protecting && config.vpn.torrents;
        let source_network = torrent_network.clone();
        let torrent_network: Arc<dyn crate::torrent::transport::Network> = match &operator {
            Some((_, gate)) if protecting && !torrents_protected => {
                Arc::new(crate::vpn::Bypass::new(gate.clone()))
            }
            _ => torrent_network,
        };
        // Only a VPN gate can be waited for; a supplied network is ready.
        let sources_protected = operator.is_some() && protecting && config.vpn.indexers;
        let protection = if protecting && config.vpn.indexers {
            crate::source_network::Protection::Protected
        } else {
            crate::source_network::Protection::Direct
        };
        for source in &mut config.sources {
            source.options.network = Some(source_network.clone());
            source.options.protection = protection;
        }
        for source in &mut config.irc.sources {
            source.protection = protection;
        }
        // A reopen reuses the previous config, so clear a retired gate too.
        config.catalog.network = (protecting && config.vpn.tmdb).then(|| source_network.clone());
        let indexer_store =
            crate::indexers::policy::SourceStore::open(&config.store_dir, &config, read_only)?;
        let feed_store =
            crate::indexers::feed::FeedStore::open(&config.store_dir, &config, read_only)?;
        let mut series_store = crate::series::SeriesStore::open(&config.store_dir, read_only)?;
        let title_profiles = crate::profiles::TitleProfiles::open(&config.store_dir, read_only)?;
        let exclusions = crate::exclusions::Exclusions::open(&config.store_dir, read_only)?;
        let cross_seed_store =
            crate::indexers::cross_seed::store::DiscoveryStore::open(&config.store_dir, read_only)?;
        let requester_store =
            crate::requesters::RequesterStore::open(&config.store_dir, &config, read_only)?;
        let irc_store =
            crate::irc::AnnouncementStore::open(&config.store_dir, &config.irc, read_only)?;
        // Status shows these until it reads the stores itself.
        let mut readings = readings::Readings::default();
        let at = store::now();
        if let Ok(counts) = store.counts() {
            readings.jobs.keep(counts, at);
        }
        let maintenance = store.maintenance_error().map(str::to_owned);
        readings.maintenance.keep(maintenance, at);
        if let Ok(counts) = series_store.counts() {
            readings.series.keep(counts.monitored, at);
        }
        let saved_settings = store.settings()?;
        let store = Arc::new(Mutex::new(store));
        let irc_runtime = crate::irc::client::Runtime::new(&config.irc.sources);
        let (vpn, vpn_gate) = operator.map_or((None, None), |(operator, gate)| {
            (Some(operator), Some(gate))
        });
        let engine = Arc::new(Self {
            running: crate::config::Running::new(config),
            store,
            series_store: Mutex::new(series_store),
            series_refresh_lock: Mutex::new(()),
            series_unreadable: Mutex::new(std::collections::BTreeMap::new()),
            downloads: OnceLock::new(),
            torrent_network,
            source_network,
            torrents_protected,
            sources_protected,
            vpn,
            vpn_gate,
            start_downloads,
            startup: Mutex::new(startup::Startup::default()),
            startup_runner: Mutex::new(()),
            starting: AtomicBool::new(true),
            client_opening: AtomicU64::new(0),
            client_error: Mutex::new(None),
            transfer_sweep: Mutex::new(None),
            manual_sweep: Mutex::new(crate::manual::ManualSweep::default()),
            sync_lock: Mutex::new(()),
            requester_store: Mutex::new(requester_store),
            irc_store: Mutex::new(irc_store),
            irc_runtime: Mutex::new(irc_runtime),
            irc_route_runtime: Mutex::new(crate::irc::routing::Runtime::default()),
            irc_lookup: Mutex::new(crate::irc::lookup::Queue::default()),
            irc_route_lock: Mutex::new(()),
            indexer_store: Mutex::new(indexer_store),
            feed_store: Mutex::new(feed_store),
            feed_runtime: Mutex::new(crate::indexers::watch::Runtime::default()),
            feed_lock: Mutex::new(()),
            cross_seed_store: Mutex::new(cross_seed_store),
            cross_seed_runtime: Mutex::new(crate::indexers::cross_seed::Runtime::default()),
            cross_seed_lock: Mutex::new(()),
            upgrade_lock: Mutex::new(()),
            packs_read: Mutex::new(crate::pack::Inspected::default()),
            season_packs: Mutex::new(crate::pack::SeasonPacks::default()),
            title_profiles: Mutex::new(title_profiles),
            exclusions: Mutex::new(exclusions),
            exclusion_sweep: Mutex::new(()),
            read_only,
            stopped: AtomicBool::new(false),
            last_sync_error: Mutex::new(None),
            last_sync_at: AtomicU64::new(0),
            stats: Mutex::new(stats::Cache::default()),
            activity: Mutex::new(activity::Cache::default()),
            readings: Mutex::new(readings),
            transfer_labels: Mutex::new(rows::Labels::default()),
            last_upgrade_error: Mutex::new(None),
            earlier_kept: Mutex::new(None),
            library_check: Mutex::default(),
            replacements: Mutex::default(),
            library_titles: Mutex::default(),
            import_gate: RwLock::default(),
            season_pass: Mutex::default(),
            passes: schedule::Passes::default(),
            last_series_error: Mutex::new(None),
            saved_settings: Mutex::new(saved_settings),
            pending_settings: Mutex::new(None),
            settings_error: Mutex::new(None),
            supervised: AtomicBool::new(false),
            settings_apply: Mutex::new(()),
        });
        if !defer {
            engine.finish_startup()?;
            engine.maintain_manual_torrents();
        }
        Ok(engine)
    }

    /// Preview a title with a temporary profile, without saving it.
    pub fn search_preview_with(
        &self,
        request: &Request,
        page: &crate::integrations::SearchPage,
        profile: Option<&crate::selection::Profile>,
    ) -> Result<Value> {
        let binding = self.title_binding(request)?;
        let config = self.configuration_for_request(request)?;
        let mut report = integrations::search_report_page_with(&config, request, page, profile)?;
        report.insert("title_profile", binding.map_or(Value::Null, Value::String));
        Ok(report)
    }

    pub fn submit(&self, request: Request) -> Result<Vec<Job>> {
        self.submit_from(request, crate::activity::Origin::new("manual"))
    }

    /// Records a request with who or what asked for it: the owner, or the
    /// watchlist of the connected Plex account.
    pub fn submit_from(
        &self,
        request: Request,
        origin: crate::activity::Origin,
    ) -> Result<Vec<Job>> {
        // An excluded title is refused before the catalog is asked, and an
        // episode again once the catalog named it. Exclusion wins until lifted.
        self.refuse_excluded(&request)?;
        if request.kind == "series" {
            let record = self.track_series(&request, false, false)?;
            let id = record
                .get("id")
                .and_then(Value::as_str)
                .ok_or("Missing series identity")?;
            let series = lock(&self.series_store)?
                .get(id)?
                .ok_or("Missing series record")?;
            let keys: std::collections::BTreeSet<_> = series
                .plan
                .episodes
                .iter()
                .map(|episode| series.episode_request(episode).media_key())
                .collect();
            let jobs = {
                let mut store = lock(&self.store)?;
                let mut found = Vec::new();
                for key in &keys {
                    for job in store.media_page(key, None, 64 - found.len())?.0 {
                        if found.len() == 64 {
                            break;
                        }
                        found.push(job);
                    }
                    if found.len() == 64 {
                        break;
                    }
                }
                found
            };
            self.requester_operator_interest(&jobs)?;
            return Ok(jobs);
        }
        let requests = integrations::expand(&self.config(), &request)?;
        for request in &requests {
            self.refuse_excluded(request)?;
        }
        let jobs = {
            let mut store = lock(&self.store)?;
            requests
                .into_iter()
                .map(|r| store.submit_from(r, origin.clone()))
                .collect::<Result<Vec<_>>>()?
        };
        self.requester_operator_interest(&jobs)?;
        Ok(jobs)
    }

    /// Downloads the release an operator chose from a search report, found
    /// again by its candidate ID, instead of the one Mynou would select.
    pub fn grab(&self, request: &Request, candidate_id: &str) -> Result<Job> {
        if self.read_only {
            return Err("Read-only preview cannot record a chosen release".into());
        }
        self.refuse_excluded(request)?;
        let config = self.configuration_for_request(request)?;
        let (selected, _) = integrations::pick_release_before(
            &config,
            request,
            candidate_id,
            Instant::now() + Duration::from_secs(90),
        )?;
        let job = {
            let _publication = self.torrent_publication()?;
            let mut store = lock(&self.store)?;
            let job = store.grab(
                request.clone(),
                selected.url,
                RecordedRelease {
                    source_id: selected.source_id,
                    size_bytes: selected.size_bytes,
                    title: selected.title,
                    profile: selected.profile,
                },
            )?;
            // A transfer the choice detached was recorded in the same transaction.
            self.retire_previous_transfers(&mut store)?;
            job
        };
        self.requester_operator_interest(std::slice::from_ref(&job))?;
        Ok(job)
    }

    pub fn sync(&self) -> Result<usize> {
        self.sweep_watchlists().map(|(submitted, _)| submitted)
    }

    /// One bounded sync pass: the requests it added, and whether it read
    /// every watchlist whole, which is what `last_sync_at` reports.
    fn sweep_watchlists(&self) -> Result<(usize, bool)> {
        // Once a Plex friend was turned on, Plex accounts are requesters, the
        // owner's own watchlist included, like token accounts.
        let plex_requesters = lock(&self.requester_store)?
            .state
            .accounts
            .keys()
            .any(|id| crate::requesters::plex_user(id).is_some());
        if !self.config().requesters.accounts.is_empty() || plex_requesters {
            let before = lock(&self.store)?.counts()?.jobs;
            let report = self.sync_requesters()?;
            let complete = report
                .get("accounts")
                .and_then(Value::as_array)
                .is_some_and(|accounts| {
                    accounts
                        .iter()
                        .all(|a| a.get("complete").and_then(Value::as_bool) == Some(true))
                });
            let submitted = lock(&self.store)?.counts()?.jobs.saturating_sub(before) as usize;
            return Ok((submitted, complete));
        }
        let _guard = lock(&self.sync_lock)?;
        let deadline = Instant::now() + Duration::from_secs(90);
        let before = lock(&self.store)?.counts()?.jobs;
        let mut cursor = lock(&self.store)?
            .watchlist_cursor()?
            .unwrap_or_else(SweepCursor::start);
        // A bounded number of pages per pass; the durable cursor resumes the
        // sweep in the next pass or after a restart.
        let mut complete = false;
        for _ in 0..WATCHLIST_PAGES {
            if self.stopped.load(Ordering::Acquire) || Instant::now() >= deadline {
                break;
            }
            let page = integrations::watchlist_page_before(&self.config(), &cursor, deadline)?;
            // Submissions are idempotent, so an interrupted page is read again.
            for (_, request) in page.entries {
                if request.kind == "series" {
                    self.track_series(&request, false, false)?;
                } else {
                    // An excluded title stays on the watchlist and is not requested.
                    match self.submit_from(request, crate::activity::Origin::new("watchlist")) {
                        Err(error) if crate::exclusions::refused(&error) => {}
                        other => {
                            other?;
                        }
                    }
                }
            }
            // Nothing is removed without requester accounts, so a changed
            // listing only means the next sweep reads it again from the top.
            let finished = page.complete;
            cursor = if finished {
                SweepCursor::start()
            } else {
                page.next
            };
            lock(&self.store)?.save_watchlist_cursor(&cursor)?;
            if finished {
                complete = true;
                break;
            }
        }
        let submitted = lock(&self.store)?.counts()?.jobs.saturating_sub(before) as usize;
        Ok((submitted, complete))
    }

    /// A page of jobs, newest first, with the cursor of the next page.
    pub fn jobs_page(&self, after: Option<&str>, limit: usize) -> Result<Value> {
        let page = lock(&self.store)?.page(after, limit)?;
        Ok(jobs_value(page))
    }

    /// A page of jobs, filtered on the server by `q` and `state`.
    pub fn jobs_query(&self, query: &crate::store::JobQuery) -> Result<Value> {
        jobs_query_value(&mut *lock(&self.store)?, query)
    }

    pub fn cancel(&self, id: &str) -> Result<Job> {
        let (job, shared) = {
            let mut store = lock(&self.store)?;
            let job = store.cancel(id)?;
            let shared = store.has_co_owner(&job)?;
            (job, shared)
        };
        let transfer_id = job.download_id.as_deref().or_else(|| {
            job.shared_file
                .as_ref()
                .map(|file| file.torrent_id.as_str())
        });
        // The last owner gone, the transfer pauses, unless it owes its
        // private swarm: it then finishes and seeds, and imports nothing.
        if !shared
            && let (Some(client), Some(id)) = (self.downloads.get(), transfer_id)
            && client.contains(id)?
        {
            client.release(id)?;
        }
        Ok(job)
    }

    pub fn retry(&self, id: &str) -> Result<Job> {
        // Exclusion wins: lifting it queues again what it cancelled.
        let job = lock(&self.store)?.get(id)?.ok_or("Unknown job")?;
        let excluded = self.exclusion_set()?.job(&job).cloned();
        if let Some(exclusion) = excluded {
            return Err(crate::exclusions::refusal(&exclusion));
        }
        self.requester_retry_allowed(id)?;
        self.forget_season_pack(&job)?;
        let mut store = lock(&self.store)?;
        store.get(id)?.ok_or("Unknown job")?;
        let job = store.retry(id)?;
        if job.irc_origin.is_some() {
            drop(store);
            if let (Some(client), Some(id)) = (self.downloads.get(), &job.download_id)
                && client.contains(id)?
            {
                client.resume_if_allowed(id)?;
            }
            return Ok(job);
        }
        if job.shared_upgrade.is_some() {
            let transfer_id = job
                .shared_file
                .as_ref()
                .ok_or("Missing shared replacement binding")?
                .torrent_id
                .clone();
            drop(store);
            if let Some(client) = self.downloads.get()
                && client.contains(&transfer_id)?
            {
                client.resume_if_allowed(&transfer_id)?;
            }
            return Ok(job);
        }
        // The retry above already recorded any detached transfer durably.
        self.retire_previous_transfers(&mut store)?;
        Ok(job)
    }

    /// The native client, or why there is none: downloads are off, it is
    /// still starting and why, or it could not open. Only `off` is an error
    /// of the caller; the others answer 503.
    pub(crate) fn native_client(&self) -> Result<&Client> {
        use storage::{NOT_STARTED, STARTING};
        if let Some(client) = self.downloads.get() {
            return Ok(client);
        }
        Err(match self.client_phase() {
            ("off", _) => "Native downloads are disabled".into(),
            ("failed", reason) => format!("{NOT_STARTED}{}", reason.unwrap_or_default()),
            (_, Some(reason)) => format!("{STARTING}: {reason}"),
            (_, None) => STARTING.into(),
        })
    }

    /// Native transfer controls affect every request sharing that torrent identity.
    pub fn transfer(&self, id: &str) -> Result<Value> {
        let value = self.native_client()?.transfer(id)?;
        self.with_requests(value, id, None, 200, None)
    }

    /// A transfer with a page of the requests it serves, as `GET
    /// /api/transfers/ID` answers it: it gives up after `storage::API_WAIT`
    /// behind a lock another call holds.
    pub fn transfer_page(&self, id: &str, after: Option<&str>, limit: usize) -> Result<Value> {
        let deadline = storage::deadline();
        let value = self.native_client()?.transfer_until(id, deadline)?;
        let value = self.with_shares(value, id, deadline);
        self.with_requests(value, id, after, limit, Some(deadline))
    }

    /// A transfer's status with a page of the requests it serves; the store
    /// is waited for until `deadline` when one is given.
    fn with_requests(
        &self,
        mut value: Value,
        id: &str,
        after: Option<&str>,
        limit: usize,
        deadline: Option<Instant>,
    ) -> Result<Value> {
        let mut store = match deadline {
            Some(deadline) => storage::lock_until(&self.store, deadline, POISONED)?,
            None => lock(&self.store)?,
        };
        let (jobs, next) = store.transfer_jobs_page(id, after, limit)?;
        mark_kept(&mut store, id, &mut value)?;
        drop(store);
        let requests = jobs
            .into_iter()
            .filter(|job| job.download_id.as_deref() == Some(id))
            .map(|job| Value::String(job.id))
            .collect();
        value.insert("request_ids_next", next.map_or(Value::Null, Value::String));
        value.insert("request_ids", Value::Array(requests));
        Ok(value)
    }

    /// Compatibility array for the first 50 transfers. Use `transfers_page`
    /// to enumerate retained transfers and obtain a continuation cursor.
    pub fn transfers(&self) -> Result<Value> {
        self.transfers_page(None, 50)?
            .get("transfers")
            .cloned()
            .ok_or_else(|| "Invalid native transfer page".into())
    }

    /// One priority/FIFO-ordered page, with point-indexed request references.
    /// It gives up after `storage::API_WAIT` behind a lock another call
    /// holds, as one that waits on a disk that does not answer.
    pub fn transfers_page(&self, after: Option<&str>, limit: usize) -> Result<Value> {
        let deadline = storage::deadline();
        let client = self.native_client()?;
        let mut page = client.transfers_page_until(limit, after, deadline)?;
        let Value::Array(snapshots) = page
            .get_mut("transfers")
            .ok_or("Invalid native transfer page")?
        else {
            return Err("Invalid native transfer page".into());
        };
        for value in snapshots {
            let id = value
                .get("id")
                .and_then(Value::as_str)
                .ok_or("Missing native transfer identity")?
                .to_owned();
            let mut store = storage::lock_until(&self.store, deadline, POISONED)?;
            let (jobs, next) = store.transfer_jobs_page(&id, None, 200)?;
            mark_kept(&mut store, &id, value)?;
            drop(store);
            let references = jobs
                .into_iter()
                .filter(|job| job.download_id.as_deref() == Some(id.as_str()))
                .map(|job| Value::String(job.id))
                .collect();
            value.insert("request_ids_next", next.map_or(Value::Null, Value::String));
            value.insert("request_ids", Value::Array(references));
        }
        Ok(page)
    }

    pub fn pause_transfer(&self, id: &str) -> Result<Value> {
        self.native_client()?.pause(id)?;
        self.transfer(id)
    }

    pub fn cross_seed(
        &self,
        source_id: &str,
        request: &crate::torrent::CrossSeedRequest,
    ) -> Result<Value> {
        // Missing small files are downloaded within the configured bound.
        let request = crate::torrent::CrossSeedRequest {
            metadata: request.metadata.clone(),
            mapping: request.mapping.clone(),
            missing_limit: self.config().cross_seed_missing_bytes,
        };
        let status = self.native_client()?.cross_seed(source_id, &request)?;
        self.transfer(&status.id)
    }

    /// Removes a transfer, and its downloaded files when asked. The requests
    /// still waiting on it are cancelled first, so none starts it again; the
    /// ones already in the library keep their imported files.
    pub fn remove_transfer(&self, id: &str, delete_files: bool) -> Result<Value> {
        if self.read_only {
            return Err("Read-only preview cannot remove a transfer".into());
        }
        let client = self.native_client()?;
        let mut owners = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let (jobs, next) = lock(&self.store)?.transfer_jobs_page(id, after.as_deref(), 200)?;
            owners.extend(jobs);
            after = next;
            if after.is_none() {
                break;
            }
        }
        if owners.iter().any(|job| job.state == "importing") {
            return Err(
                "Mynou is adding this download to the library; remove it once that is done".into(),
            );
        }
        let mut cancelled = 0_u32;
        for job in owners {
            if !matches!(job.state.as_str(), "ready" | "cancelled") {
                self.cancel(&job.id)?;
                cancelled += 1;
            }
        }
        // The status comes from the removal itself: once idle, the transfer
        // is forgotten, so reading it afterwards could find it gone.
        let removing = client.remove(id, delete_files)?;
        let mut value = self.with_requests(removing, id, None, 200, None)?;
        value.insert("cancelled_requests", cancelled);
        Ok(value)
    }

    pub fn resume_transfer(&self, id: &str) -> Result<Value> {
        self.native_client()?.resume(id)?;
        self.transfer(id)
    }

    /// Adds a torrent over files that may already be in `folder` of the
    /// download folder, as `Client::add` describes. It belongs to no request.
    /// This returns before the torrent is checked.
    pub fn add_transfer(&self, metadata: &[u8], folder: &str, paused: bool) -> Result<Value> {
        if self.read_only {
            return Err("Read-only preview cannot add a transfer".into());
        }
        let status = self.seeding_client()?.add(metadata, folder, paused)?;
        let mut value = Value::object();
        value.insert("id", status.id);
        value.insert("paused", paused);
        value.insert("message", status.message);
        Ok(value)
    }

    /// Checks a transfer's files again from the first piece.
    pub fn recheck_transfer(&self, id: &str) -> Result<Value> {
        self.native_client()?.recheck(id)?;
        self.transfer(id)
    }

    /// Pauses, resumes, checks again or removes many transfers. Each one
    /// that cannot change is reported with its error; the others still
    /// change. A removal deletes the downloaded files only when asked.
    pub fn control_transfers(
        &self,
        action: &str,
        ids: &[String],
        delete_files: bool,
    ) -> Result<Value> {
        if !matches!(action, "pause" | "resume" | "recheck" | "remove") {
            return Err("action must be pause, resume, recheck or remove".into());
        }
        if delete_files && action != "remove" {
            return Err("delete_files goes only with remove".into());
        }
        let client = self.native_client()?;
        let mut changed = 0_u32;
        let mut failed = Vec::new();
        for id in ids {
            let result = match action {
                "pause" => client.pause(id),
                "resume" => client.resume(id).map(drop),
                "recheck" => client.recheck(id).map(drop),
                _ => self.remove_transfer(id, delete_files).map(drop),
            };
            match result {
                Ok(()) => changed += 1,
                Err(error) => {
                    let mut row = Value::object();
                    row.insert("id", id.as_str());
                    row.insert("error", error);
                    failed.push(row);
                }
            }
        }
        let mut value = Value::object();
        value.insert("changed", changed);
        value.insert("failed", Value::Array(failed));
        Ok(value)
    }

    pub fn set_transfer_priority(&self, id: &str, priority: i32) -> Result<Value> {
        self.native_client()?.set_priority(id, priority)?;
        self.transfer(id)
    }

    pub fn set_file_priority(
        &self,
        id: &str,
        index: usize,
        priority: FilePriority,
    ) -> Result<Value> {
        self.native_client()?
            .set_file_priority(id, index, priority)?;
        self.transfer(id)
    }

    pub fn set_transfer_policy(&self, id: &str, policy: Option<TransferPolicy>) -> Result<Value> {
        self.native_client()?.set_policy(id, policy)?;
        self.transfer(id)
    }

    pub fn select_transfer_files(&self, id: &str, update: &SelectionUpdate) -> Result<Value> {
        self.native_client()?.select_files(id, update)?;
        self.transfer(id)
    }

    /// Service status. It never waits for a store that a long operation
    /// holds: the counters read from it show their last reading, which
    /// `stale_fields` names, and its other readings say `busy`. Readings of an
    /// index that failed are null instead of failing the whole report;
    /// `storage` says why and `storage_errors` lists the failures.
    pub fn status(&self) -> Result<Value> {
        let config = self.config();
        use readings::Fresh;
        let mut errors = Vec::new();
        let at = store::now();
        let upgrades_off = library_upgrades_off(&config);
        let (counts, maintenance_error, library_backlog, job_backlog) = match try_lock(&self.store)? {
            Some(mut store) => (
                Fresh::of(store.counts(), &mut errors),
                Fresh::Read(store.maintenance_error().map(str::to_owned)),
                store
                    .library_backlog(
                        at,
                        config.monitoring.interval_secs,
                        upgrades_off.is_none(),
                    )
                    .unwrap_or_else(|_| {
                        let mut value = crate::inventory::report("unavailable", None);
                        value.insert("error", "Library backlog unavailable; restart with write access to prepare index counts or recover storage");
                        value
                    }),
                store.job_backlog(at).unwrap_or_else(|_| {
                    let mut value = crate::inventory::report("unavailable", None);
                    value.insert("error", "Job backlog unavailable; restart with write access to prepare index counts or recover storage");
                    value
                }),
            ),
            None => (Fresh::Busy, Fresh::Busy, crate::inventory::report("busy", None), crate::inventory::report("busy", None)),
        };
        let (monitored, series_storage, series_backlog) = match try_lock(&self.series_store)? {
            Some(mut series) => (
                Fresh::of(series.counts().map(|counts| counts.monitored), &mut errors),
                series.describe(),
                series.backlog(at).unwrap_or_else(|_| {
                    // A status read never publishes record contents or raw I/O
                    // errors. Other status fields remain available on failure.
                    let mut value = crate::inventory::report("unavailable", None);
                    value.insert("error", "Series backlog unavailable; restart with write access to prepare index counts or recover storage");
                    value
                }),
            ),
            None => (
                Fresh::Busy,
                crate::inventory::report("busy", None),
                crate::inventory::report("busy", None),
            ),
        };
        let transfers = self
            .downloads
            .get()
            .map(|client| Fresh::found(client.try_aggregate_stats(), &mut errors));
        // A busy store's counters show their last reading.
        let mut stale = readings::Stale::default();
        let mut kept = lock(&self.readings)?;
        let counts = kept.jobs.settle(counts, at, &mut stale);
        let maintenance = kept.maintenance.settle(maintenance_error, at, &mut stale);
        let monitored = kept.series.settle(monitored, at, &mut stale);
        let transfers = transfers.map(|fresh| kept.transfers.settle(fresh, at, &mut stale));
        drop(kept);
        let number = |n: Option<u64>| n.map_or(Value::Null, |n| Value::Number(n as f64));
        let mut v = Value::object();
        v.insert("vpn", self.vpn_status());
        v.insert("version", env!("CARGO_PKG_VERSION"));
        v.insert("downloads_enabled", config.downloads_enabled);
        v.insert("update", crate::update::report());
        v.insert("jobs", number(counts.map(|counts| counts.jobs)));
        v.insert("active", number(counts.map(|counts| counts.active)));
        v.insert("ready", number(counts.map(|counts| counts.ready)));
        // Films and episodes Mynou filed itself.
        v.insert("library", number(counts.map(|counts| counts.library)));
        v.insert(
            "last_sync_at",
            match self.last_sync_at.load(Ordering::Acquire) {
                0 => Value::Null,
                at => Value::Number(at as f64),
            },
        );
        v.insert("stopped", self.stopped.load(Ordering::Acquire));
        v.insert("startup", self.startup_status()?);
        v.insert("native_client", self.client_report());
        // A folder whose file system calls have not returned for a while.
        v.insert("storage_blocked", storage::report(at));
        v.insert(
            "maintenance_error",
            maintenance.flatten().map_or(Value::Null, Value::String),
        );
        v.insert(
            "last_sync_error",
            lock(&self.last_sync_error)?
                .clone()
                .map_or(Value::Null, Value::String),
        );
        v.insert("monitoring_enabled", config.monitoring.enabled);
        v.insert("monitoring_search", config.monitoring.search);
        v.insert("monitored_series", number(monitored));
        v.insert("series_storage", series_storage);
        let mut inventory = Value::object();
        inventory.insert("series", series_backlog);
        inventory.insert("library", library_upgrades(library_backlog, upgrades_off));
        // Idle workers look for a job once a poll interval, which may be
        // longer than the checkpoint of their pass.
        let mut job_backlog = job_backlog;
        let poll = config.poll_interval_ms.div_ceil(1000);
        crate::inventory::backlog::passes_every(&mut job_backlog, poll);
        inventory.insert("jobs", job_backlog);
        let requesters = match try_lock(&self.requester_store)? {
            Some(ledger) => ledger
                .backlog(at)
                .unwrap_or_else(|_| crate::inventory::backlog::unavailable()),
            None => crate::inventory::report("busy", None),
        };
        let irc = match try_lock(&self.irc_store)? {
            Some(ledger) => {
                let mut value = ledger
                    .backlog(at)
                    .unwrap_or_else(|_| crate::inventory::backlog::unavailable());
                if !crate::irc::routing::enabled(&config)
                    && value.get("state").and_then(Value::as_str) == Some("ready")
                {
                    value.insert("state", "disabled");
                    crate::inventory::backlog::Due::default().insert(&mut value, at);
                }
                value
            }
            None => crate::inventory::report("busy", None),
        };
        let policies = match try_lock(&self.indexer_store)? {
            Some(store) => store.backlog(),
            None => crate::inventory::report("busy", None),
        };
        inventory.insert("requesters", requesters);
        inventory.insert("irc", crate::irc::routing::describe(&config, irc));
        inventory.insert(
            "feeds",
            self.feed_backlog(at)
                .unwrap_or_else(|_| crate::inventory::backlog::unavailable()),
        );
        inventory.insert("source_policies", policies);
        inventory.insert(
            "transfers",
            self.downloads.get().map_or_else(
                || crate::inventory::report("not_started", None),
                |client| transfer_queue(client.backlog(at)),
            ),
        );
        crate::inventory::backlog::pass_ages(&mut inventory, at);
        // What holds a unit that stopped completing passes, when status
        // knows it already: storage that does not answer may hold any of
        // them, and the request workers say why they look for no job.
        crate::inventory::backlog::stalls(&mut inventory, at, |name| {
            let blocked = || {
                let roots = storage::blocked();
                let hint = roots.first()?.hint();
                Some(format!("storage may hold it: {hint}"))
            };
            match name {
                "jobs" => self.claims_held().or_else(blocked),
                _ => blocked(),
            }
        });
        v.insert("inventory", inventory);
        v.insert(
            "series_unreadable",
            Value::Number(self.series_unreadable_count() as f64),
        );
        v.insert(
            "last_series_error",
            lock(&self.last_series_error)?
                .clone()
                .map_or(Value::Null, Value::String),
        );
        v.insert(
            "last_upgrade_error",
            lock(&self.last_upgrade_error)?
                .clone()
                .map_or(Value::Null, Value::String),
        );
        v.insert(
            "earlier_kept",
            lock(&self.earlier_kept)?
                .as_ref()
                .map_or(Value::Null, |(_, text)| Value::String(text.clone())),
        );
        v.insert("storage", self.storage()?);
        if let Some(client) = self.downloads.get() {
            v.insert("peer_port", client.listen_port() as u32);
            let stats = transfers.flatten();
            v.insert("torrents", number(stats.map(|(total, _, _)| total)));
            for (name, bytes) in [
                ("downloaded_bytes", stats.map(|(_, down, _)| down)),
                ("uploaded_bytes", stats.map(|(_, _, up)| up)),
            ] {
                v.insert(
                    name,
                    bytes.map_or(Value::Null, |bytes| bytes.to_string().into()),
                );
            }
        }
        stale.insert(&mut v);
        v.insert(
            "storage_errors",
            Value::Array(errors.into_iter().map(Value::String).collect()),
        );
        Ok(v)
    }

    /// Per-store index sizes and states, read from each durable root in
    /// constant time; no record is read, so a large inventory costs nothing.
    /// A store busy with a long operation reports `busy` instead of blocking.
    pub fn storage(&self) -> Result<Value> {
        fn read<T>(mutex: &Mutex<T>, report: impl FnOnce(&T) -> Value) -> Result<Value> {
            Ok(try_lock(mutex)?.map_or_else(
                || crate::inventory::report("busy", None),
                |store| report(&store),
            ))
        }
        let mut v = Value::object();
        v.insert("jobs", read(&self.store, Store::storage)?);
        v.insert("series", read(&self.series_store, |s| s.storage())?);
        v.insert("requesters", read(&self.requester_store, |s| s.storage())?);
        v.insert("announcements", read(&self.irc_store, |s| s.storage())?);
        v.insert("sources", read(&self.indexer_store, |s| s.storage())?);
        v.insert("feeds", read(&self.feed_store, |s| s.storage())?);
        v.insert(
            "transfers",
            match self.downloads.get() {
                Some(client) => client.storage()?,
                None => crate::inventory::report("not_open", None),
            },
        );
        Ok(v)
    }

    /// Completes any remaining startup stages on a launcher thread, then
    /// starts the workers there. A startup failure keeps every worker,
    /// mutation and native transfer stopped and is reported by status.
    pub fn start(self: &Arc<Self>) -> Workers {
        storage::watch();
        let engine = self.clone();
        let threads = Arc::new(Mutex::new(Vec::new()));
        let started = threads.clone();
        let launcher = thread::spawn(move || {
            match engine.finish_startup() {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    crate::error!("Startup validation failed: {error}");
                    return;
                }
            }
            let mut parts = Vec::new();
            engine.maintain_manual_torrents();
            engine.spawn_workers(&mut parts);
            engine.passes.workers_started();
            // Workers stop with the engine; a poisoned list leaves them so.
            if let Ok(mut threads) = started.lock() {
                threads.extend(parts);
            }
        });
        Workers {
            engine: self.clone(),
            launcher: Some(launcher),
            threads,
        }
    }

    fn spawn_workers(self: &Arc<Self>, parts: &mut Vec<stopping::Part>) {
        // Each thread is named by its part of Mynou: a stop that does not
        // finish names the parts that did not stop.
        let mut handles = Vec::new();
        let mut name = |handles: &mut Vec<JoinHandle<()>>, part: &'static str| {
            parts.extend(handles.drain(..).map(|handle| (part, handle)));
        };
        if self.vpn.is_some() {
            let engine = self.clone();
            handles.push(thread::spawn(move || {
                engine.start_protected_transfers();
                engine.maintain_manual_torrents();
            }));
            name(&mut handles, "protected transfers");
        }
        {
            let engine = self.clone();
            handles.push(thread::spawn(move || {
                while !engine.stopped.load(Ordering::Acquire) {
                    engine.refresh_stats();
                    engine.maintain_manual_torrents();
                    engine.settle_exclusions_if_needed();
                    engine.season_folders_if_due();
                    engine.wait(60_000);
                }
            }));
            name(&mut handles, "maintenance");
        }
        crate::irc::client::start(self, &mut handles);
        name(&mut handles, "IRC client");
        crate::irc::routing::start(self, &mut handles);
        name(&mut handles, "IRC routing");
        crate::irc::lookup::start(self, &mut handles);
        name(&mut handles, "IRC lookups");
        crate::indexers::watch::start(self, &mut handles);
        name(&mut handles, "indexer feeds");
        crate::indexers::cross_seed::start(self, &mut handles);
        name(&mut handles, "cross-seed search");
        crate::wanted::start(self, &mut handles);
        name(&mut handles, "wanted titles");
        crate::library::start_damage_work(self, &mut handles);
        name(&mut handles, "library repair");
        // Settings may turn automatic updates on or off while Mynou runs.
        if crate::update::executable().is_ok() {
            let engine = self.clone();
            handles.push(thread::spawn(move || {
                let mut deferred = false;
                while !engine.stopped.load(Ordering::Acquire) {
                    engine.passes.wake("update", schedule::PAUSE);
                    if !engine.config().updates_automatic {
                        engine.wait(60_000);
                        continue;
                    }
                    if crate::update::due() {
                        crate::update::check_in_background();
                    }
                    if crate::update::staged().is_some() && engine.idle() {
                        // A stop would wait on calls that do not return.
                        let waits = crate::update::WAITS_FOR_STORAGE;
                        match storage::answering(waits) {
                            Ok(()) => {
                                // Stop cleanly; the caller backs up and restarts.
                                crate::update::request_restart();
                                engine.stopped.store(true, Ordering::Release);
                                break;
                            }
                            Err(reason) if !deferred => {
                                crate::warn!("Update deferred: {reason}");
                                deferred = true;
                            }
                            Err(_) => {}
                        }
                    }
                    engine.wait(60_000);
                }
            }));
            name(&mut handles, "automatic updates");
        }
        if self.config().catalog.enabled {
            let engine = self.clone();
            handles.push(thread::spawn(move || {
                while !engine.stopped.load(Ordering::Acquire) {
                    engine.passes.begin("series");
                    let error = engine.refresh_series_due().err();
                    engine
                        .passes
                        .end("series", error.is_none(), schedule::PAUSE);
                    note_error(&engine.last_series_error, "Series refresh", error);
                    engine.wait(60_000);
                }
            }));
            name(&mut handles, "series refresh");
        }
        for _ in 0..self.config().workers {
            let engine = self.clone();
            handles.push(thread::spawn(move || {
                while !engine.stopped.load(Ordering::Acquire) {
                    match engine.tick() {
                        Ok(true) => {}
                        Ok(false) => engine.wait(engine.config().poll_interval_ms),
                        Err(error) => {
                            crate::error!("{error}");
                            engine.wait(1000);
                        }
                    }
                }
            }));
        }
        name(&mut handles, "request workers");
        if self.config().plex.enabled || !self.config().requesters.accounts.is_empty() {
            let engine = self.clone();
            handles.push(thread::spawn(move || {
                while !engine.stopped.load(Ordering::Acquire) {
                    engine.passes.begin("watchlists");
                    let result = engine.sweep_watchlists();
                    engine
                        .passes
                        .end("watchlists", result.is_ok(), schedule::PAUSE);
                    if matches!(result, Ok((_, true))) {
                        engine.last_sync_at.store(store::now(), Ordering::Release);
                    }
                    note_error(&engine.last_sync_error, "Watchlist sync", result.err());
                    engine.wait(60_000);
                }
            }));
            name(&mut handles, "watchlist sync");
        }
        // Looking for better versions searches indexers: not while downloads
        // are off, and not at all when only feeds and IRC bring them. The
        // settings may turn it on or off while Mynou runs: a pass that started
        // finishes, and the next one follows the settings.
        {
            let engine = self.clone();
            handles.push(thread::spawn(move || {
                while !engine.stopped.load(Ordering::Acquire) {
                    if library_upgrades_off(&engine.config()).is_some() {
                        // Off, as at a start: no earlier failure stays shown.
                        if let Ok(mut error) = engine.last_upgrade_error.lock() {
                            *error = None;
                        }
                        engine.wait(1_000);
                        continue;
                    }
                    engine.passes.begin("library");
                    let error = engine.check_due_upgrades().err();
                    engine
                        .passes
                        .end("library", error.is_none(), schedule::PAUSE);
                    note_error(&engine.last_upgrade_error, "Upgrade check", error);
                    engine.wait(60_000);
                }
            }));
            name(&mut handles, "upgrade checks");
        }
    }

    /// Seconds a job waits for its next Plex check while downloads are off.
    /// The queue serves the oldest jobs first and a waiting job keeps its
    /// place, so jobs back every minute would stay ahead of newer ones that
    /// were never checked. The wait leaves the workers time to check every
    /// open job once, at a second a check, and is never under a minute.
    fn downloads_off_wait(&self) -> Result<u64> {
        let active = lock(&self.store)?.counts()?.active;
        let workers = self.config().workers.max(1) as u64;
        Ok((active / workers).max(60))
    }

    /// No request is in progress, so a restart interrupts nothing.
    fn idle(&self) -> bool {
        try_lock(&self.store)
            .ok()
            .flatten()
            .and_then(|mut store| store.counts().ok())
            .is_some_and(|counts| counts.active == 0)
    }

    pub(crate) fn wait(&self, millis: u64) {
        for _ in 0..millis.div_ceil(100) {
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(millis.min(100)));
        }
    }

    /// A network this engine's work needs is retired or not connected yet:
    /// torrents, or protected indexers while torrents bypass the VPN.
    pub(crate) fn network_waiting(&self) -> bool {
        self.torrent_network.generation().is_err()
            || (self.sources_protected && !matches!(self.source_network.generation(), Ok(Some(_))))
    }

    /// Why `tick` looks for no job, as status tells it: the network or the
    /// native client it waits for, with the phase and reason of the client.
    fn claims_held(&self) -> Option<String> {
        if self.network_waiting() {
            return Some("the request workers wait for the VPN to connect".into());
        }
        if !self.transfers_waiting() {
            return None;
        }
        let (phase, reason) = self.client_phase();
        let reason = reason.map_or_else(String::new, |reason| format!(": {reason}"));
        Some(format!(
            "the request workers wait for the native client ({phase}){reason}"
        ))
    }

    /// Run one step and release the lease before waiting for the next poll.
    pub fn tick(self: &Arc<Self>) -> Result<bool> {
        let config = self.config();
        // A retired VPN generation suspends acquisition, not the request's
        // retry budget. Its durable intent gates restart until protected again.
        // Transfers that wait for the VPN to connect suspend it the same way.
        // Once Mynou is stopping, no step starts.
        if self.stopped.load(Ordering::Acquire)
            || self.network_waiting()
            || self.transfers_waiting()
        {
            return Ok(false);
        }
        let Some(mut job) = self.claim_requester_job()? else {
            return Ok(false);
        };
        let lease = job.lease_id.clone().ok_or("Missing lease")?;
        let previous = job.state.clone();
        let heartbeat = Heartbeat::start(self.clone(), job.id.clone(), lease.clone());
        // Held by an import until its files are recorded below.
        let mut gate = None;
        let result = self.advance(&mut job, &heartbeat.active, &mut gate);
        // Read as the step ends: a step that failed before the stop counts.
        let interrupted = result.is_err() && self.stopped.load(Ordering::Acquire);
        heartbeat.finish();
        // Cancellation or a new lease owner makes this result stale.
        let mut store = lock(&self.store)?;
        let Some(current) = store.get(&job.id)? else {
            return Ok(true);
        };
        if current.lease_id.as_deref() != Some(&lease) || current.lease_until <= store::now() {
            return Ok(true);
        }
        if interrupted {
            // Once Mynou is stopping, the native client refuses work, imports
            // are cancelled and networks may go away: the error may be the
            // stop's. The job keeps what the step saved as it went, such as
            // the release or the transfer, and spends no attempt. Nothing of
            // the stop is recorded: it runs again at the next start, where a
            // real failure counts.
            store.release_lease(&job.id, &lease)?;
            drop(store);
            crate::info!(
                "{}: interrupted, Mynou is stopping; runs again at the next start [job {}]",
                job.request.title,
                job.id
            );
            return Ok(false);
        }
        let result = result.and_then(|()| {
            if job.state == "ready" {
                organizer::check_retained_imports(&job, &config)?;
            }
            store.check_ready_promotion(&job)
        });
        if result.is_err() && self.network_waiting() {
            store.release_lease(&job.id, &lease)?;
            return Ok(false);
        }
        let mut refused = None;
        let mut search_again = false;
        // The indexer and the link that refused the release for good.
        let mut refused_link = None;
        let wanted = result.as_ref().err().and_then(|error| {
            crate::wanted::unfulfilled(error).filter(|_| crate::wanted::searchable(&job))
        });
        if let Err(error) = &result
            && organizer::import_waits(error)
        {
            // Another import held the library folder past the wait: no fault
            // of this one, nor of its release, which is not refused. It keeps
            // its verified download and its place, spends no attempt, and
            // takes its turn a few seconds later.
            if previous != job.state {
                crate::info!(
                    "{}: waits for another import to finish [job {}]",
                    job.request.title,
                    job.id
                );
            }
            job.next_attempt_at = store::now().saturating_add(organizer::IMPORT_RETRY_SECS);
            job.last_error = Some(error.clone());
        } else if let Err(error) = &result
            && crate::disk::waits(error)
        {
            // A disk short of space is no fault of the request: it spends no
            // attempt, and looks for room again a few minutes later.
            job.state = "queued".into();
            job.next_attempt_at = store::now().saturating_add(crate::disk::RETRY_SECS);
            job.last_error = Some(error.clone());
            crate::warn!(
                "{}: {error}; trying again in {} min [job {}]",
                job.request.title,
                crate::disk::RETRY_SECS / 60,
                job.id
            );
        } else if let Err(error) = &result
            && let Some(wait) = rate_limit_wait(&config.sources, release_source(&job), error)
        {
            // A source that limits its rate refuses no release: the request
            // spends no attempt, and asks for the same link again once the
            // source allows it.
            job.state = "queued".into();
            job.next_attempt_at = store::now().saturating_add(wait);
            job.last_error = Some(error.clone());
            crate::warn!(
                "{}: {error}; trying again in {wait} s [job {}]",
                job.request.title,
                job.id
            );
        } else if let (Err(error), Some(reason)) = (&result, wanted) {
            // No release yet, or no indexer to ask: wanted, not failed, and
            // no attempt spent. The wanted search tries again later.
            crate::wanted::settle(&mut job, reason, &config.wanted, store::now());
            job.last_error = Some(error.clone());
        } else if let Err(error) = result {
            job.attempts = job.attempts.saturating_add(1);
            job.state = "failed".into();
            job.next_attempt_at = if job.attempts < config.max_attempts {
                store::now().saturating_add((1_u64 << job.attempts.min(10)).min(900))
            } else {
                0
            };
            let link = link_refused(&error);
            if link
                || error.starts_with(organizer::RUNTIME_MISMATCH)
                || error.starts_with(crate::library::DAMAGED_DOWNLOAD)
            {
                // The same file, or the same link, would be refused again:
                // the release is refused for this title. A link refused for
                // good leaves a request that searches by itself free to
                // search for another release at its next attempt; else no
                // automatic retry, and a retry searches for another one.
                if let Some(release) = &job.release {
                    store::refuse_release(&mut job.rejected_releases, &release.title);
                    refused = Some(release.title.clone());
                }
                search_again = link && job.next_attempt_at > 0 && store::searches_again(&job);
                if !search_again {
                    job.next_attempt_at = 0;
                }
                // Cross-seeding would meet the same refusal: it sets the
                // link aside too.
                if link {
                    refused_link = release_source(&job)
                        .map(str::to_owned)
                        .zip(job.acquisition_url.clone());
                }
            }
            job.last_error = Some(error);
        }
        store.update(job.clone())?;
        // An upgrade's title is its parent's: its upgrade checks pass over
        // the refused release too.
        if let (Some(title), Some(parent)) = (&refused, &job.upgrade_parent)
            && job.shared_upgrade.is_none()
        {
            store.record_refused_release(parent, title)?;
        }
        if !matches!(
            job.state.as_str(),
            "ready" | "failed" | "cancelled" | "wanted"
        ) {
            store.release_lease(&job.id, &lease)?;
        }
        if search_again {
            job = store.search_again(&job.id)?;
            crate::warn!(
                "{}: {}; release {} refused for this title, searching for another in {} s [job {}]",
                job.request.title,
                job.last_error.as_deref().unwrap_or("download refused"),
                refused.as_deref().unwrap_or_default(),
                job.next_attempt_at.saturating_sub(store::now()),
                job.id
            );
        }
        drop(store);
        drop(gate);
        if let Some((indexer, url)) = &refused_link {
            self.set_aside_link(indexer, url);
        }
        log_step(&previous, &job);
        if job.state == "ready"
            && job.shared_file.is_none()
            && let Some(parent) = &job.upgrade_parent
        {
            self.replace_earlier(parent);
        }
        self.requester_reconcile()?;
        Ok(true)
    }

    /// Pauses, without deleting files, each transfer an automatic retry detached
    /// from its request, unless a live request still needs it. The request keeps
    /// the record until this finishes, so an interruption is repaired by the next
    /// call: after any retry, requester reconciliation and startup.
    pub(crate) fn retire_previous_transfers(&self, store: &mut Store) -> Result<()> {
        retire_transfers(self.downloads.get(), store)
    }

    pub(crate) fn pause_unwanted_transfers(&self, store: &mut Store) -> Result<()> {
        let Some(client) = self.downloads.get() else {
            return Ok(());
        };
        cancel_orphaned_transfers(client, store, &mut *lock(&self.transfer_sweep)?)
    }

    /// Imports the chosen file of `job` and the subtitles that go with it,
    /// recording both and how the import went on the job. `available` is
    /// every verified file of the download, for its subtitles; empty for a
    /// file imported from a path, whose subtitles are those named after it.
    fn import_version(
        &self,
        config: &Config,
        source: &Path,
        root: &Path,
        job: &mut Job,
        available: &[std::path::PathBuf],
        active: &AtomicBool,
    ) -> Result<()> {
        if let Some(file) = &job.shared_file {
            let imported = organizer::import_shared_file_cancellable(source, root, file, active)?;
            job.imports.push(imported.to_string_lossy().into_owned());
            return Ok(());
        }
        // An upgrade takes the place of the file it replaces.
        let replaced = match &job.upgrade_parent {
            Some(parent) => lock(&self.store)?
                .get(parent)?
                .map(|parent| parent.imports)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let mut plex = || {
            if config.plex.enabled {
                integrations::plex_title_files(config, &job.request).map(Some)
            } else {
                Ok(None)
            }
        };
        let placement = organizer::placement(root, &job.request, &replaced, &mut plex)?;
        add_notes(&mut job.import_notes, &placement.notes);
        // A native payload is copied: a second link would stop its seeding.
        let copy = job.download_id.is_some();
        let imported = organizer::import_placed(source, root, &placement, &replaced, active, copy)?;
        let (candidates, whole_release) = if available.is_empty() {
            (organizer::neighbours(source), false)
        } else {
            (available.to_vec(), true)
        };
        let subtitles = organizer::release_subtitles(source, &candidates, whole_release);
        let (subtitles, notes) =
            organizer::import_subtitles(&imported, root, &subtitles, active, copy)?;
        add_notes(&mut job.import_notes, &notes);
        job.imports.push(imported.to_string_lossy().into_owned());
        job.subtitles = subtitles;
        Ok(())
    }

    /// Takes the next step of `job`. An import takes `gate`, the import
    /// gate, for the caller to hold until the job records its files.
    fn advance<'a>(
        &'a self,
        job: &mut Job,
        active: &AtomicBool,
        gate: &mut Option<RwLockReadGuard<'a, ()>>,
    ) -> Result<()> {
        let config = self.configuration_for(job)?;
        if !active.load(Ordering::Acquire) {
            return Err("Processing interrupted".into());
        }
        job.last_error = None;
        if config.downloads_enabled
            && job.state == "processing"
            && job.imports.is_empty()
            && let Some(id) = &job.download_id
        {
            self.downloads
                .get()
                .ok_or("Downloads are disabled")?
                .resume_if_allowed(id)?;
        }
        if config.plex.enabled
            && job.imports.is_empty()
            && job.files.is_empty()
            // A pack gives its file to every episode of its season that waits,
            // before Plex is asked whether it has them already.
            && (job.acquisition_url.is_none()
                || (job.pack_file.is_some() && job.download_id.is_none()))
            && job.request.source_path.is_none()
            && job.request.source_url.is_none()
            && if job.requester.is_some() {
                integrations::available_destination(&config, &job.request)?
            } else {
                integrations::available(&config, &job.request)?
            }
        {
            if job.pack_file.is_some() {
                store::forget_release(job);
            }
            job.state = "ready".into();
            job.progress = 1.0;
            job.next_attempt_at = 0;
            return Ok(());
        }
        // With downloads turned off, only what needs no download moves on: a
        // title already in Plex is ready above, an interrupted import resumes
        // below. The rest waits, without searching or spending attempts.
        if !config.downloads_enabled && job.imports.is_empty() && job.request.source_path.is_none()
        {
            if job.download_id.is_none() {
                job.state = "queued".into();
            }
            job.next_attempt_at = store::now().saturating_add(self.downloads_off_wait()?);
            return Ok(());
        }
        if crate::irc::routing::selection_from_irc(
            &self.config(),
            job,
            &*lock(&self.requester_store)?,
            self.title_binding(&job.request)?.as_deref(),
        )? {
            job.state = "queued".into();
            job.next_attempt_at = store::now().saturating_add(60);
            return Ok(());
        }
        // Resume a confirmed import after interruption without copying it again.
        if !job.imports.is_empty() {
            organizer::check_retained_imports(job, &config)?;
            if config.plex.enabled {
                if job.state != "scanning" {
                    integrations::refresh(&config, &job.request)?;
                }
                job.state = "scanning".into();
                let available = if job.upgrade_parent.is_some()
                    || job.shared_file.is_some()
                    || job.requester.is_some()
                {
                    integrations::available_import(&config, &job.request, &job.imports)?
                } else {
                    integrations::available(&config, &job.request)?
                };
                if !available {
                    job.next_attempt_at = store::now().saturating_add(5);
                    return Ok(());
                }
            }
            job.state = "ready".into();
            job.progress = 1.0;
            job.next_attempt_at = 0;
            return Ok(());
        }
        // Every verified file of the download, where its subtitles are found.
        let mut available = Vec::new();
        if job.imports.is_empty() && !job.files.is_empty() && job.download_id.is_some() {
            let client = self.downloads.get().ok_or("Downloads are disabled")?;
            let id = job.download_id.as_deref().ok_or("Missing download")?;
            let status = if let Some(origin) = &job.irc_origin {
                client.require_bound_files(
                    id,
                    std::slice::from_ref(&origin.file),
                    &origin.torrent_id,
                )?
            } else if let Some(path) = &job.pack_file {
                if let Some(file) = &job.shared_file {
                    client.require_bound_files(id, std::slice::from_ref(path), &file.torrent_id)?
                } else if let Some(origin) = &job.pack_origin {
                    client.require_bound_files(
                        id,
                        std::slice::from_ref(path),
                        &origin.torrent_id,
                    )?
                } else {
                    client.require_files(id, std::slice::from_ref(path))?
                }
            } else {
                client.require_all(id)?
            };
            if !self.source_files_available(job, &status) {
                job.state = "downloading".into();
                job.progress = status.progress;
                job.next_attempt_at = store::now().saturating_add(1);
                return Ok(());
            }
            available = status.available_files;
        }
        if job.files.is_empty() {
            if let Some(path) = &job.request.source_path {
                job.files.push(path.clone());
            } else {
                let client = self.downloads.get().ok_or("Downloads are disabled")?;
                // An episode takes its file of a season pack, when one fits,
                // before a release of its own is searched.
                let after_packs = match self.pack_first(&config, job)? {
                    PackFirst::Later(seconds) => {
                        job.state = "queued".into();
                        job.next_attempt_at = store::now().saturating_add(seconds);
                        return Ok(());
                    }
                    PackFirst::Taken => false,
                    PackFirst::Episode { after_packs } => after_packs,
                };
                if job.acquisition_url.is_none() {
                    // A film is not searched before it can be found.
                    if job.request.source_url.is_none() && self.film_waits(&config, job) {
                        return Ok(());
                    }
                    let (url, release) = match &job.request.source_url {
                        Some(url) => (url.clone(), None),
                        None => {
                            // Kept on the job, which is saved whatever the search finds.
                            integrations::learn_original_language(&config, &mut job.request);
                            // Right after the search of its packs, it waits
                            // for an indexer's minimum interval to run.
                            let (selected, search) = integrations::select_release_reporting(
                                &config,
                                &job.request,
                                &job.rejected_releases,
                                after_packs.then_some(&self.stopped),
                            );
                            // What it found is kept, the job saved whatever happens.
                            if search.is_some() {
                                job.search = search;
                            }
                            let aside = self.release_aside(&config, job, selected.as_ref().ok())?;
                            match aside {
                                Some(aside) => (
                                    aside.url,
                                    Some(RecordedRelease {
                                        source_id: aside.source_id,
                                        size_bytes: aside.size_bytes,
                                        title: aside.title,
                                        profile: aside.profile,
                                    }),
                                ),
                                None => {
                                    let selected = selected?;
                                    (
                                        selected.url,
                                        Some(RecordedRelease {
                                            source_id: selected.source_id,
                                            size_bytes: selected.size_bytes,
                                            title: selected.title,
                                            profile: selected.profile,
                                        }),
                                    )
                                }
                            }
                        }
                    };
                    // Fence before mutating even the worker's copy: its error path is saved too.
                    let _publication = self.torrent_publication()?;
                    job.acquisition_url = Some(url);
                    if let Some(release) = release {
                        job.release = Some(release);
                    }
                    // Persist the selection before performing network operations.
                    lock(&self.store)?.update(job.clone())?;
                }
                let status = if let Some(id) = &job.download_id {
                    if let Some(origin) = &job.irc_origin {
                        client.require_bound_files(
                            id,
                            std::slice::from_ref(&origin.file),
                            &origin.torrent_id,
                        )?
                    } else if let Some(path) = &job.pack_file {
                        if let Some(file) = &job.shared_file {
                            client.require_bound_files(
                                id,
                                std::slice::from_ref(path),
                                &file.torrent_id,
                            )?
                        } else if let Some(origin) = &job.pack_origin {
                            client.require_bound_files(
                                id,
                                std::slice::from_ref(path),
                                &origin.torrent_id,
                            )?
                        } else {
                            client.require_files(id, std::slice::from_ref(path))?
                        }
                    } else {
                        client.require_all(id)?
                    }
                } else {
                    // Fetch metadata before acquiring the client internal lock.
                    let source = job.acquisition_url.as_deref().ok_or("Missing source")?;
                    let paths = job
                        .irc_origin
                        .as_ref()
                        .map(|origin| std::slice::from_ref(&origin.file))
                        .or_else(|| job.pack_file.as_ref().map(std::slice::from_ref));
                    // A shared or pack torrent is bound only to its pack file.
                    let expected = job
                        .irc_origin
                        .as_ref()
                        .map(|origin| origin.torrent_id.as_str())
                        .or_else(|| {
                            job.pack_file.as_ref()?;
                            job.shared_file
                                .as_ref()
                                .map(|file| file.torrent_id.as_str())
                                .or_else(|| {
                                    job.pack_origin
                                        .as_ref()
                                        .map(|origin| origin.torrent_id.as_str())
                                })
                        });
                    let indexer = job
                        .release
                        .as_ref()
                        .or_else(|| job.pack_origin.as_ref().map(|origin| &origin.release))
                        .and_then(|release| release.source_id.as_ref())
                        .and_then(|id| {
                            config
                                .sources
                                .iter()
                                .find(|source| crate::indexers::feed::source_id(source) == *id)
                        });
                    let policy = indexer
                        .and_then(|source| source.options.seed_policy(&config.download_policy));
                    // A link its indexer published is downloaded as the
                    // indexer's other requests are, not by the client.
                    match indexer
                        .filter(|_| source.starts_with("http://") || source.starts_with("https://"))
                    {
                        Some(indexer) => {
                            let metainfo = crate::indexers::request_metainfo(
                                indexer,
                                source,
                                None,
                                &self.stopped,
                            )?;
                            client
                                .ensure_acquisition_metainfo(&metainfo, paths, expected, policy)?
                        }
                        None => client.ensure_acquisition(source, paths, expected, policy)?,
                    }
                };
                if job
                    .shared_file
                    .as_ref()
                    .is_some_and(|file| file.torrent_id != status.id)
                {
                    return Err("Shared transfer uses another authenticated alias; ownership cannot be rebound".into());
                }
                job.download_id = Some(status.id.clone());
                if let Some(origin) = &job.irc_origin
                    && !origin.torrent_aliases.contains(&status.id)
                {
                    return Err("IRC: native transfer has another authenticated identity".into());
                }
                job.progress = status.progress;
                job.state = "downloading".into();
                // ensure may fetch a URL before creating the transfer. Cancellation
                // during that fetch must also pause the resulting transfer,
                // without waiting for the next heartbeat.
                {
                    let mut store = lock(&self.store)?;
                    let current = store.get(&job.id)?.ok_or("Missing job")?;
                    if current.lease_id != job.lease_id || current.lease_until <= store::now() {
                        if current.state == "cancelled"
                            && current.acquisition_url == job.acquisition_url
                            && current.download_id.is_none()
                        {
                            let mut cancelled = current;
                            cancelled.download_id = Some(status.id.clone());
                            store.update(cancelled)?;
                        }
                        let shared =
                            store.transfer_claimed(&status.id, job.acquisition_url.as_deref())?;
                        if !shared {
                            // Only local writes: no network requests while
                            // this decision is protected by the lock.
                            client.release(&status.id)?;
                        }
                        return Err("Processing lease expired".into());
                    }
                    // Publish the identity before continuing so cancel
                    // can always find the transfer associated with this job.
                    store.update(job.clone())?;
                }
                if !self.source_files_available(job, &status) {
                    job.next_attempt_at = store::now().saturating_add(1);
                    return Ok(());
                }
                let mapped = job
                    .pack_file
                    .as_ref()
                    .or_else(|| job.irc_origin.as_ref().map(|o| &o.file))
                    .map(|path| config.downloads.data_dir.join(&status.id).join(path));
                job.files = status
                    .available_files
                    .iter()
                    .filter(|path| mapped.as_ref().is_none_or(|expected| *path == expected))
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                available = status.available_files;
                if mapped.is_some() && job.files.len() != 1 {
                    return Err(
                        "Mapped torrent file is absent or ambiguous in the verified payload".into(),
                    );
                }
            }
        }
        if let Some(path) = job
            .pack_file
            .as_ref()
            .or_else(|| job.irc_origin.as_ref().map(|o| &o.file))
        {
            let id = job
                .download_id
                .as_ref()
                .ok_or("Verified file mapping requires a native transfer")?;
            let expected = config.downloads.data_dir.join(id).join(path);
            if job.files.len() != 1 || Path::new(&job.files[0]) != expected {
                return Err("Mapped torrent file differs from the retained verified path".into());
            }
        }
        // An exclusion that arrived while this lease ran wins: nothing is
        // imported, and the transfer stays as it is until it is lifted.
        if self.excluded_job(job)? {
            job.next_attempt_at = store::now().saturating_add(60);
            return Ok(());
        }
        // Group ownership serializes claims. Organizer compares existing bytes and
        // publishes one destination, including recovery after a pre-journal crash.
        job.state = "importing".into();
        lock(&self.store)?.update(job.clone())?;
        let pack = job.request.kind == "episode" && job.pack_file.is_none() && job.files.len() > 1;
        let files = job.files.clone();
        let (source, duration) = import_source(&files, &job.request, pack, active)?;
        job.import_notes.clear();
        // The file must be able to be the requested title before anything is
        // written. A file shared by several episodes has no single runtime.
        let runtime = if job.shared_file.is_some() {
            "runtime_check_skipped: the file holds several episodes".to_owned()
        } else {
            organizer::check_runtime(
                &job.request,
                duration,
                integrations::import_runtime(&config, &job.request),
            )?
        };
        add_notes(&mut job.import_notes, &[runtime]);
        // A replacement never trades a damaged file for another damaged one:
        // the download is checked before it takes the file's place.
        if job.replacement
            && let Some(damage) = crate::media::integrity::check(source)?
        {
            return Err(format!(
                "{}: the download is damaged too: {}",
                crate::library::DAMAGED_DOWNLOAD,
                damage.reason()
            ));
        }
        let root = if pack || job.request.kind == "episode" {
            &config.series_root
        } else {
            &config.movies_root
        };
        // The copy must leave the free space the setting keeps on the disk.
        let size = std::fs::metadata(source).map_or(0, |file| file.len());
        let minimum = config.downloads.min_free_bytes;
        let library = crate::storage::Root::Library;
        if let Some(reason) = crate::disk::short(root, library, size, minimum, "in the library") {
            return Err(reason);
        }
        // No season folder is renamed from the choice of the folder until
        // the job records the files in it.
        *gate = Some(self.import_gate.read().map_err(|_| POISONED.to_owned())?);
        self.import_version(&config, source, root, job, &available, active)?;
        job.progress = 1.0;
        job.state = "imported".into();
        job.next_attempt_at = 0;
        // Persist the import before requesting a scan, which resumes on the next poll.
        Ok(())
    }

    /// Whether a transfer of the native client keeps a file below `folder`.
    pub(crate) fn transfer_files_below(&self, folder: &Path) -> Result<bool> {
        let Some(client) = self.downloads.get() else {
            return Ok(false);
        };
        let mut after = None;
        loop {
            let (statuses, next) = client.statuses_page(after.as_deref(), 50)?;
            if statuses
                .iter()
                .any(|status| status.files.iter().any(|file| file.starts_with(folder)))
            {
                return Ok(true);
            }
            match next {
                Some(next) => after = Some(next),
                None => return Ok(false),
            }
        }
    }

    fn source_files_available(&self, job: &Job, status: &crate::torrent::DownloadStatus) -> bool {
        job.pack_file
            .as_ref()
            .or_else(|| job.irc_origin.as_ref().map(|o| &o.file))
            .map_or(status.ready, |path| {
                let expected = self.config().downloads.data_dir.join(&status.id).join(path);
                status.available_files.contains(&expected)
            })
    }
}

/// Adds `added` to a job's import notes, within their bounds.
fn add_notes(notes: &mut Vec<String>, added: &[String]) {
    for note in added {
        if notes.len() >= store::MAX_JOB_NOTES {
            break;
        }
        notes.push(store::bounded_note(note));
    }
}

/// The file of a download to import: the largest supported media file with
/// video, or for an episode in a pack the single file named for it, with its
/// analyzed duration in seconds when the container gives one.
fn import_source<'a>(
    files: &'a [String],
    request: &Request,
    pack: bool,
    active: &AtomicBool,
) -> Result<(&'a Path, Option<f64>)> {
    // Supported media files, largest first, sized without opening them.
    let mut supported = Vec::new();
    for file in files {
        let p = Path::new(file);
        // Ignore auxiliary torrent files.
        let ext = p
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if [
            "mp4", "m4v", "mov", "mkv", "webm", "avi", "wav", "flac", "mp3",
        ]
        .contains(&ext.as_str())
        {
            let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            supported.push((size, p));
        }
    }
    // Among equal sizes the last listed file wins, as it always has.
    supported.reverse();
    supported.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    let video_only = matches!(request.kind.as_str(), "movie" | "episode");
    if pack {
        let numbering =
            request
                .source_numbering
                .unwrap_or(crate::numbering::SourceNumber::SeasonEpisode(
                    crate::numbering::EpisodeNumber {
                        season: request.season,
                        episode: request.episode,
                    },
                ));
        // Only files named for this episode are analyzed.
        supported.retain(|(_, path)| numbering.matches_file(path, request.year, &request.title));
    }
    // A damaged or unsupported extra, such as a truncated sample, is skipped
    // rather than failing the import; its error is kept if nothing else serves.
    let mut failure = None;
    let mut candidates = Vec::new();
    for (_, p) in supported {
        if !active.load(Ordering::Acquire) {
            return Err("Processing interrupted".into());
        }
        let analysis = match media::analyze(p) {
            Ok(analysis) => analysis,
            Err(e) => {
                failure.get_or_insert(format!("{}: {e}", p.display()));
                continue;
            }
        };
        let video = !analysis.video_streams.is_empty();
        if video_only && !video {
            continue;
        }
        candidates.push((video, p, analysis.duration_seconds));
        // Each request represents one movie or episode: the largest file with
        // video wins, which avoids importing samples. A pack needs every match
        // to prove that only one file holds the episode.
        if video && !pack {
            break;
        }
    }
    if pack && candidates.len() != 1 {
        return Err("Ambiguous pack: exactly one file matching the episode is required".into());
    }
    let (_, source, duration) = *candidates
        .iter()
        .find(|(video, _, _)| *video)
        .or(candidates.first())
        .ok_or_else(|| match &failure {
            Some(failure) => format!("No supported media found for this request ({failure})"),
            None => "No supported media found for this request".into(),
        })?;
    Ok((source, duration))
}

pub struct Workers {
    engine: Arc<Engine>,
    /// Finishes startup, then starts the workers.
    launcher: Option<JoinHandle<()>>,
    /// The workers, each with its part of Mynou.
    threads: Arc<Mutex<Vec<stopping::Part>>>,
}
impl Workers {
    fn take_threads(&self) -> Vec<stopping::Part> {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *threads)
    }

    /// Stops the workers and waits for them until `deadline` at most. Returns
    /// the parts of Mynou that had not stopped by then: those are left to run
    /// to the end of the process, as a worker blocked in a file system call
    /// that does not return would hold the stop forever.
    pub(crate) fn stop_by(mut self, deadline: Instant) -> Vec<&'static str> {
        self.engine.stopped.store(true, Ordering::Release);
        let launcher = self.launcher.take().map(|thread| ("startup", thread));
        let mut unfinished = stopping::join_by(launcher.into_iter().collect(), deadline);
        for part in stopping::join_by(self.take_threads(), deadline) {
            if !unfinished.contains(&part) {
                unfinished.push(part);
            }
        }
        unfinished
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.engine.stopped.store(true, Ordering::Release);
        if let Some(launcher) = self.launcher.take() {
            let _ = launcher.join();
        }
        for (_, thread) in self.take_threads() {
            let _ = thread.join();
        }
    }
}

struct Heartbeat {
    active: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}
impl Heartbeat {
    fn start(engine: Arc<Engine>, id: String, lease: String) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        let done = Arc::new(AtomicBool::new(false));
        let a = active.clone();
        let d = done.clone();
        let handle = thread::spawn(move || {
            let mut last = std::time::Instant::now();
            while !d.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(100));
                if engine.stopped.load(Ordering::Acquire) {
                    a.store(false, Ordering::Release);
                    break;
                }
                let valid = (|| -> Result<()> {
                    let ledger = lock(&engine.requester_store)?;
                    let mut s = lock(&engine.store)?;
                    let j = s.get(&id)?.ok_or("Missing job")?;
                    if j.lease_id.as_deref() != Some(&lease)
                        || j.lease_until <= store::now()
                        || !crate::requesters::engine::interest(&*ledger, &j, &engine.config())?
                    {
                        return Err("Lease or admitted demand lost".into());
                    }
                    // The lease duration may change while the job runs.
                    let duration = engine.config().lease_duration_secs;
                    if last.elapsed() >= Duration::from_secs((duration / 3).max(1)) {
                        s.renew(&id, &lease, store::now(), duration)?;
                        last = std::time::Instant::now();
                    }
                    Ok(())
                })();
                if valid.is_err() {
                    a.store(false, Ordering::Release);
                    break;
                }
            }
        });
        Self {
            active,
            done,
            handle: Some(handle),
        }
    }
    fn finish(mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Settles one bounded batch of recorded retirements: release an unowned
/// transfer, then clear the record. Released, it pauses, unless it owes its
/// private swarm: it then finishes and seeds (`Client::release`). Without a
/// native client the records stay for a later run. User pause state is never
/// touched, and no payload or metadata is removed. Each round reads a bounded
/// batch, so memory does not grow with the backlog.
fn retire_transfers(client: Option<&Client>, store: &mut Store) -> Result<()> {
    let Some(client) = client else {
        return Ok(());
    };
    let pending = store.pending_retirements(RETIREMENT_BATCH)?;
    if pending.is_empty() {
        return Ok(());
    }
    for (job_id, id) in pending {
        // A live request, including this one if it found the same release
        // again, keeps the transfer. Cancelled requests do not; finished
        // ones retain it.
        if client.contains(&id)? && !store.transfer_has_owner(&id)? {
            client.release(&id)?;
        }
        store.complete_retirement(&job_id, &id)?;
    }
    Ok(())
}

/// Requests examined per retirement round.
const RETIREMENT_BATCH: usize = 64;

/// Releases a native transfer that only cancelled requests still name: it
/// pauses, unless it owes its private swarm, when it finishes and seeds and a
/// pause an earlier version left on it is lifted (`Client::release`). A pause
/// by hand always stays. The native client reads one identity page;
/// successive reconciliation rounds continue the sweep. Each identity uses the
/// request store's transfer index.
fn cancel_orphaned_transfers(
    client: &Client,
    store: &mut Store,
    after: &mut Option<String>,
) -> Result<()> {
    let (statuses, next) = client.statuses_page(after.as_deref(), RETIREMENT_BATCH)?;
    for status in statuses {
        if !store.transfer_has_owner(&status.id)? && store.transfer_cancelled(&status.id)? {
            client.release(&status.id)?;
        }
    }
    *after = next;
    Ok(())
}

/// Why a transfer whose requests were all cancelled still runs.
pub(crate) const KEPT_SEEDING: &str = "Kept seeding: its requests were cancelled";

/// Whether a transfer is cancelled and unowned: requests named it, all of
/// them were cancelled, and no live one depends on it.
pub(crate) fn orphaned(store: &mut Store, transfer: &str) -> Result<bool> {
    Ok(store.transfer_cancelled(transfer)? && !store.transfer_has_owner(transfer)?)
}

/// Marks a transfer's status with `kept_seeding`: its requests were all
/// cancelled, yet it runs because it owes its private swarm. Its message
/// then says so, unless it already met its seeding policy.
fn mark_kept(store: &mut Store, id: &str, value: &mut Value) -> Result<()> {
    let flag = |name: &str| value.get(name).and_then(Value::as_bool) == Some(true);
    let kept = flag("owes_seeding") && !flag("paused") && !flag("failed") && orphaned(store, id)?;
    value.insert("kept_seeding", kept);
    if kept && value.get("status").and_then(Value::as_str) != Some("seed_limited") {
        value.insert("message", KEPT_SEEDING);
    }
    Ok(())
}

/// The JSON of one page of jobs: `jobs`, the `next` cursor and the `total`.
pub fn jobs_value(page: crate::store::JobPage) -> Value {
    let mut value = Value::object();
    value.insert(
        "jobs",
        Value::Array(page.jobs.iter().map(public_job).collect()),
    );
    value.insert("next", page.next.map_or(Value::Null, Value::String));
    value.insert("total", Value::Number(page.total as f64));
    value.insert("sequence", Value::String(page.sequence.to_string()));
    value
}

/// One page of jobs for `query`. A filtered page also reports `scanned`, the
/// rows it examined: it may hold fewer matches than its limit while `next`
/// continues the search.
pub fn jobs_query_value(
    store: &mut crate::store::Store,
    query: &crate::store::JobQuery,
) -> Result<Value> {
    if query.filter.is_empty() {
        return Ok(jobs_value(store.page(query.after.as_deref(), query.limit)?));
    }
    let (page, scanned) =
        store.search(&query.filter, false, query.after.as_deref(), query.limit)?;
    let mut value = jobs_value(page);
    value.insert("scanned", Value::Number(scanned as f64));
    Ok(value)
}

pub fn public_job(job: &Job) -> Value {
    let mut value = job.to_json();
    if let Value::Object(map) = &mut value {
        map.remove("lease_id");
        map.remove("lease_until");
        map.remove("acquisition_url");
        if let Some(origin) = &job.irc_origin {
            map.insert("irc_origin".into(), origin.public_json());
        }
        if let Some(Value::String(path)) = map.get_mut("pack_file") {
            *path = integrations::report_text(path, 4096);
        }
        if let Some(Value::Object(origin)) = map.get_mut("pack_origin")
            && let Some(Value::Object(release)) = origin.get_mut("release")
            && let Some(Value::String(title)) = release.get_mut("title")
        {
            *title = integrations::report_text(title, 2_048);
        }
        if let Some(Value::Object(release)) = map.get_mut("release")
            && let Some(Value::String(title)) = release.get_mut("title")
        {
            *title = integrations::report_text(title, 2_048);
        }
        if let Some(Value::Object(request)) = map.get_mut("request")
            && request
                .get("source_url")
                .is_some_and(|v| matches!(v, Value::String(_)))
        {
            request.insert(
                "source_url".into(),
                Value::String("[configured source]".into()),
            );
        }
    }
    value
}
