//! Startup validation and recovery as bounded steps. Each step reads at most
//! one page (200 rows) of one store with the locks it needs, then releases
//! them. Nothing writes before every read-only provenance stage passes, and
//! workers, API mutations and native transfers wait until the last stage.
//! Transfers that go through the VPN also wait for it to connect, without
//! holding back the workers.
//! A restart validates again from the first stage: the stores may have
//! changed while Mynou was stopped, so no earlier progress is trusted.
use super::{Engine, cancel_orphaned_transfers, lock, retire_transfers};
use crate::{
    Result,
    inventory::Key,
    json::Value,
    torrent::{Client, ClientMode},
};
use std::sync::{Arc, atomic::Ordering};

/// Stage names, in order, as reported by status.
pub(crate) const STAGES: [&str; 13] = [
    "requester-demands",
    "requester-jobs",
    "irc-admissions",
    "irc-demands",
    "irc-routes",
    "irc-origins",
    "initialize",
    "irc-admission-recovery",
    "irc-demand-recovery",
    "irc-route-recovery",
    "irc-origin-recovery",
    "requester-cancellation",
    "transfers",
];
/// The last stage, which opens the native transfers.
const TRANSFERS: usize = STAGES.len() - 1;

#[derive(Clone, Default)]
pub(crate) struct Startup {
    stage: usize,
    after: Option<Key>,
    /// The current stage already ran a page.
    entered: bool,
    pages: u64,
    rows: u64,
    stage_pages: u64,
    error: Option<String>,
}

impl Startup {
    fn state(&self) -> &'static str {
        if self.error.is_some() {
            "failed"
        } else if self.stage >= STAGES.len() {
            "ready"
        } else {
            "validating"
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut v = Value::object();
        v.insert("state", self.state());
        v.insert(
            "stage",
            STAGES
                .get(self.stage)
                .map_or(Value::Null, |stage| (*stage).into()),
        );
        v.insert("stages_done", self.stage.min(STAGES.len()) as u32);
        v.insert("stages", STAGES.len() as u32);
        v.insert("stage_pages", self.stage_pages.to_string());
        v.insert("pages", self.pages.to_string());
        v.insert("rows", self.rows.to_string());
        v.insert(
            "error",
            self.error.clone().map_or(Value::Null, Value::String),
        );
        v
    }
}

impl Engine {
    /// Runs one bounded startup step; true once startup is complete. A
    /// failure is kept: every later call returns it and the gate stays shut.
    pub(crate) fn startup_step(&self) -> Result<bool> {
        // One step runs at a time. The progress lock is held only to read and
        // record progress, never across a page, so status and readiness
        // answer while a page waits for a busy store.
        let _step = lock(&self.startup_runner)?;
        let current = lock(&self.startup)?.clone();
        if let Some(error) = current.error {
            return Err(error);
        }
        if current.stage < STAGES.len() {
            let page = self.startup_page(&current);
            let mut startup = lock(&self.startup)?;
            match page {
                Ok((rows, next)) => {
                    startup.pages += 1;
                    startup.stage_pages += 1;
                    startup.rows += rows as u64;
                    startup.after = next;
                    startup.entered = next.is_some();
                    if next.is_none() {
                        startup.stage += 1;
                        startup.stage_pages = 0;
                    }
                }
                Err(error) => {
                    // A stop is no failure: the next start validates again.
                    if current.stage == TRANSFERS && self.cancelled_by_stop() {
                        return Ok(false);
                    }
                    startup.error = Some(error.clone());
                    return Err(error);
                }
            }
        }
        if lock(&self.startup)?.stage < STAGES.len() {
            return Ok(false);
        }
        self.starting.store(false, Ordering::Release);
        Ok(true)
    }

    /// Completes startup in bounded steps until it finishes, fails or the
    /// engine stops. True when the engine may start its workers.
    pub(crate) fn finish_startup(&self) -> Result<bool> {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(false);
            }
            if self.startup_step()? {
                return Ok(true);
            }
        }
    }

    /// `validating`, `ready` or `failed`.
    pub(crate) fn startup_state(&self) -> Result<&'static str> {
        Ok(lock(&self.startup)?.state())
    }

    pub(crate) fn startup_status(&self) -> Result<Value> {
        Ok(lock(&self.startup)?.to_json())
    }

    /// One page of the current stage: rows read and the cursor of the next
    /// page, or `None` when the stage is complete.
    fn startup_page(&self, startup: &Startup) -> Result<(usize, Option<Key>)> {
        let after = startup.after;
        let stage = startup.stage;
        let writable = !self.read_only;
        match stage {
            0 | 1 => {
                let ledger = lock(&self.requester_store)?;
                let mut jobs = lock(&self.store)?;
                crate::requesters::engine::validate_storage_page(
                    &*ledger,
                    &mut *jobs,
                    stage as u8,
                    after,
                )
            }
            2 | 3 | 7 | 8 if writable || stage < 7 => {
                let mut irc = lock(&self.irc_store)?;
                let ledger = lock(&self.requester_store)?;
                crate::irc::admission::recover_page(
                    &mut irc,
                    &*ledger,
                    stage >= 7,
                    u8::from(matches!(stage, 3 | 8)),
                    after,
                )
            }
            4 | 5 | 9 | 10 if writable || stage < 7 => {
                let mut irc = lock(&self.irc_store)?;
                let mut jobs = lock(&self.store)?;
                crate::irc::routing::recover_page(
                    &mut irc,
                    &mut *jobs,
                    stage >= 7,
                    u8::from(matches!(stage, 5 | 10)),
                    after,
                )
            }
            6 => {
                self.initialize_stores()?;
                Ok((0, None))
            }
            11 if writable => {
                let ledger = lock(&self.requester_store)?;
                let mut jobs = lock(&self.store)?;
                if !startup.entered {
                    jobs.finish_requester_sweep(None)?;
                }
                let (rows, done) = crate::requesters::engine::cancel_unwanted_page(
                    &*ledger,
                    &mut jobs,
                    &self.config(),
                )?;
                // The sweep keeps its own durable cursor; a placeholder marks
                // that this stage continues.
                Ok((rows, (!done).then_some([0; 64])))
            }
            12 => {
                if !self.client_waiting() || self.vpn_ready() {
                    self.start_transfers()?;
                }
                Ok((0, None))
            }
            _ => Ok((0, None)),
        }
    }

    /// Store initialization, run only after every read-only stage passed.
    fn initialize_stores(&self) -> Result<()> {
        let config = self.config();
        lock(&self.indexer_store)?.initialize(&config)?;
        let mut feeds = lock(&self.feed_store)?;
        feeds.initialize()?;
        if !self.read_only {
            for source in &config.sources {
                if !source.options.watched() {
                    feeds.suspend(&crate::indexers::feed::source_id(source))?;
                }
                // Harmless, but most likely not what was meant.
                if !source.options.downloads && !source.options.cross_seed.enabled {
                    crate::warn!(
                        "Indexer {}: downloads and cross-seed discovery are both off, so it only keeps seeding",
                        source.name
                    );
                }
            }
            let indexers = &config.sources;
            let downloads = |indexer: &str| crate::indexers::downloads_from(indexers, indexer);
            for source in &config.irc.sources {
                let release = source.announcement_release.as_ref();
                let released = release.is_some_and(|release| !downloads(&release.indexer));
                if source.enabled && (released || !source.looks_up_from(indexers)) {
                    crate::warn!(
                        "IRC {}: its indexer does not download, so its announcements are ignored",
                        source.id
                    );
                }
            }
        }
        drop(feeds);
        lock(&self.requester_store)?.initialize()?;
        lock(&self.irc_store)?.initialize()?;
        Ok(())
    }

    /// Transfers go through the VPN and its client is not open yet.
    pub(crate) fn transfers_waiting(&self) -> bool {
        self.torrents_protected
            && self.start_downloads
            && self.config().downloads_enabled
            && self.downloads.get().is_none()
    }

    /// Whether the native client opens at startup: to download, or, with
    /// downloads off, to seed and check the transfers it already holds.
    pub(crate) fn client_wanted(&self) -> bool {
        let config = self.config();
        self.start_downloads
            && (config.downloads_enabled
                || (config.downloads.seed && config.downloads.state_dir.is_dir()))
    }

    /// The native client goes through the VPN and is not open yet.
    pub(crate) fn client_waiting(&self) -> bool {
        self.torrents_protected && self.client_wanted() && self.downloads.get().is_none()
    }

    /// Where the native client is: `open`; `off` when it does not open;
    /// `validating` while startup validation runs; `waiting_for_vpn`;
    /// `opening`, which a folder that does not answer can hold; `starting`
    /// between those; or `failed`. With the reason it waits or failed.
    pub(crate) fn client_phase(&self) -> (&'static str, Option<String>) {
        let phase = |state: &'static str, reason: &str| (state, Some(reason.to_owned()));
        if self.downloads.get().is_some() {
            return ("open", None);
        }
        if !self.client_wanted() {
            return ("off", None);
        }
        if self.client_opening.load(Ordering::Acquire) != 0 {
            let reason = match crate::storage::blocked().first() {
                Some(blocked) => format!("opening its folders: {}", blocked.hint()),
                None => "opening its folders and state".to_owned(),
            };
            return ("opening", Some(reason));
        }
        let failed = lock(&self.client_error).map(|error| error.clone());
        if let Ok(Some(error)) = failed {
            return ("failed", Some(error));
        }
        if self.starting.load(Ordering::Acquire) {
            return match self.startup_state() {
                Ok("failed") | Err(_) => phase("failed", "startup validation failed"),
                Ok(_) => phase("validating", "waiting for startup validation"),
            };
        }
        // Once startup passed, only the VPN holds a client that is wanted.
        if self.client_waiting() {
            return phase("waiting_for_vpn", "waiting for the VPN to connect");
        }
        ("starting", None)
    }

    /// What status says of the native client: its phase, why it waits, and
    /// since when it has been opening.
    pub(crate) fn client_report(&self) -> Value {
        let (state, reason) = self.client_phase();
        let mut value = Value::object();
        value.insert("state", state);
        value.insert("reason", reason.map_or(Value::Null, Value::String));
        let opening = self.client_opening.load(Ordering::Acquire);
        value.insert(
            "opening_since",
            match opening {
                0 => Value::Null,
                at => Value::Number(at as f64),
            },
        );
        value
    }

    /// Waits for the VPN to connect, then opens the transfers that wait for
    /// it. The VPN's sources and TMDB need the connection too.
    pub(crate) fn start_protected_transfers(&self) {
        while !self.stopped.load(Ordering::Acquire) {
            if self.vpn_ready() {
                if self.client_waiting()
                    && let Err(error) = self.start_transfers()
                    && !self.cancelled_by_stop()
                {
                    crate::error!("Transfers did not start: {error}");
                    if let Ok(mut startup) = lock(&self.startup) {
                        startup.error = Some(error);
                    }
                }
                return;
            }
            self.wait(250);
        }
    }

    /// Whether transfers that did not open were cancelled by a stop, and if
    /// so says it. That is no failure to log as an error or to keep: the
    /// next start opens them again.
    fn cancelled_by_stop(&self) -> bool {
        let stopping = self.stopped.load(Ordering::Acquire);
        if stopping {
            crate::info!("Transfers were not opened: Mynou is stopping");
        }
        stopping
    }

    /// Opens the native client once requester cancellation settled, then
    /// finishes retirements a previous run recorded but did not complete.
    fn start_transfers(&self) -> Result<()> {
        if self.client_wanted() && self.downloads.get().is_none() {
            self.open_client()
        } else if !self.read_only {
            retire_transfers(self.downloads.get(), &mut *lock(&self.store)?)
        } else {
            Ok(())
        }
    }

    /// Opens the native client now when downloads are off and it was not
    /// needed at startup: a torrent added by hand seeds without downloads.
    pub(crate) fn seeding_client(&self) -> Result<&Client> {
        if let Some(client) = self.downloads.get() {
            return Ok(client);
        }
        if !self.start_downloads
            || self.read_only
            || self.config().downloads_enabled
            || !self.config().downloads.seed
        {
            return self.native_client();
        }
        if self.torrents_protected && !self.vpn_ready() {
            return Err("Torrents wait for the VPN to connect".into());
        }
        let _step = lock(&self.startup_runner)?;
        if self.downloads.get().is_none() {
            self.open_client()?;
        }
        self.native_client()
    }

    /// Opens the native client: a seed-only one while downloads are off.
    /// Status tells while it opens, which a folder that does not answer can
    /// make last, and why it failed.
    fn open_client(&self) -> Result<()> {
        self.client_opening
            .store(crate::store::now().max(1), Ordering::Release);
        let opened = self.open_native_client();
        self.client_opening.store(0, Ordering::Release);
        if let Ok(mut error) = lock(&self.client_error) {
            // An opening a stop cancelled did not fail.
            let stopping = self.stopped.load(Ordering::Acquire);
            *error = opened.as_ref().err().filter(|_| !stopping).cloned();
        }
        opened
    }

    fn open_native_client(&self) -> Result<()> {
        let config = self.config();
        let admission_store = Arc::clone(&self.store);
        let mut downloads = config.downloads.clone();
        // A forwarded port is listened on before any announce names it.
        if let Some(port) = self.forwarded_port() {
            downloads.listen_port = port;
        }
        let client = Client::open_with_mode(
            downloads,
            config.download_policy.clone(),
            Arc::new(move |id| {
                // Client workers must never wait for the request journal
                // while holding their own state lock: request mutations
                // can call native controls while holding the journal.
                let mut store = match admission_store.try_lock() {
                    Ok(store) => store,
                    Err(std::sync::TryLockError::WouldBlock) => return Ok(false),
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err("Request journal lock is poisoned".into());
                    }
                };
                Ok(!store.transfer_cancelled(id)? || store.transfer_has_owner(id)?)
            }),
            Arc::clone(&self.torrent_network),
            client_mode(&config),
        )?;
        let mut sweep = lock(&self.transfer_sweep)?;
        cancel_orphaned_transfers(&client, &mut *lock(&self.store)?, &mut sweep)?;
        drop(sweep);
        // Publish the client only after every check that can fail: an
        // error drops it, stopping its listener and transfers.
        if !self.read_only {
            retire_transfers(Some(&client), &mut *lock(&self.store)?)?;
        }
        let _publication = self.torrent_publication()?;
        self.downloads
            .set(client)
            .map_err(|_| "Native transfers already started")?;
        // Settings applied while it opened apply to it now.
        if !Arc::ptr_eq(&config, &self.config()) {
            self.retune_client()?;
        }
        Ok(())
    }

    /// Gives the open native client, if any, the download settings the
    /// engine runs with now (see `Client::reconfigure`).
    pub(crate) fn retune_client(&self) -> Result<()> {
        let Some(client) = self.downloads.get() else {
            return Ok(());
        };
        let config = self.config();
        client.reconfigure(
            &config.downloads,
            &config.download_policy,
            &client_mode(&config),
        )
    }
}

/// How the native client runs with `config`, besides its download settings.
pub(crate) fn client_mode(config: &crate::config::Config) -> ClientMode {
    ClientMode {
        fetch: config.downloads_enabled,
        check_limit_bps: config.check_limit_bps,
        identities: config.client_identities.clone(),
        library: vec![config.movies_root.clone(), config.series_root.clone()],
    }
}
