//! Settings and secrets saved in the job store and managed through the API.
//!
//! A saved settings document is validated with the same rules before anything is written. The
//! supervised service applies it while it runs when every change can apply
//! live (see `changes`), and keeps it once applied. Any other change replaces
//! the engine generation, and is kept only once the new generation opened;
//! other engines save it for the next start. Secret values are write-only:
//! reports carry names and sources.
mod changes;

use crate::{
    Result,
    config::{self, Config},
    engine::{Engine, lock},
    json::Value,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::Ordering};

fn document(body: &Value) -> Result<&Value> {
    body.get("settings")
        .filter(|value| value.as_object().is_some())
        .ok_or_else(|| "settings must be an object".to_owned())
}

/// The folders a person types: full paths on the machine running Mynou.
const FOLDERS: [(&str, &str, &str); 3] = [
    ("library", "movies_root", "Movies folder"),
    ("library", "series_root", "Series folder"),
    ("downloads", "data_dir", "Download folder"),
];

/// The document with its folders as full paths on this machine: `~/` is the
/// home folder, and a relative path, as in the defaults and older documents,
/// is under the data directory. A folder may not be a file.
fn full_folders(document: Value, data_dir: &Path) -> Result<Value> {
    folders(document, data_dir, true)
}

/// The same paths for showing: a folder that became a file is reported when
/// saving, and must not stop the settings page from loading.
fn shown_folders(document: Value, data_dir: &Path) -> Value {
    folders(document.clone(), data_dir, false).unwrap_or(document)
}

fn folders(mut document: Value, data_dir: &Path, check: bool) -> Result<Value> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    for (section, key, label) in FOLDERS {
        let Some(Value::String(folder)) = document.get_mut(section).and_then(|s| s.get_mut(key))
        else {
            continue;
        };
        let typed = folder.trim();
        let path = match (typed.strip_prefix("~/"), &home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(typed),
        };
        let path = config::path(data_dir, path.to_string_lossy().into_owned())?;
        if check && path.exists() && !path.is_dir() {
            return Err(format!(
                "{label}: {} is a file, not a folder",
                path.display()
            ));
        }
        *folder = path.to_string_lossy().into_owned();
    }
    Ok(document)
}

impl Engine {
    /// The settings being applied, else the saved ones, else the defaults,
    /// with full folder paths.
    pub(crate) fn current_settings(&self) -> Result<Value> {
        let saved = lock(&self.saved_settings)?.clone();
        let pending = lock(&self.pending_settings)?
            .as_ref()
            .map(|config| config.document.clone());
        let current = pending.or(saved).unwrap_or_else(config::default_json);
        Ok(shown_folders(current, &self.config().data_dir))
    }

    /// Saved settings (or the defaults), the document the engine runs with,
    /// and whether a change is still applying or failed to apply.
    pub fn settings(&self) -> Result<Value> {
        let config = self.config();
        let pending = lock(&self.pending_settings)?.is_some();
        let current = self.current_settings()?;
        let mut value = Value::object();
        let saved = current.get("listen").and_then(Value::as_str).map(|listen| {
            match &config.listen_override {
                Some(value) => value.apply(listen).unwrap_or_else(|_| listen.to_owned()),
                None => listen.to_owned(),
            }
        });
        value.insert(
            "restart_required",
            saved.as_deref() != Some(config.listen.as_str()),
        );
        value.insert("settings", current);
        value.insert("active", config.document.clone());
        value.insert(
            "defaults",
            shown_folders(config::default_json(), &config.data_dir),
        );
        value.insert("data_dir", config.data_dir.to_string_lossy().into_owned());
        value.insert("applying", pending);
        value.insert(
            "error",
            lock(&self.settings_error)?
                .clone()
                .map_or(Value::Null, Value::String),
        );
        Ok(value)
    }

    /// Validates and saves a whole settings document (`{"settings": {...}}`).
    /// The supervised service applies it at once: `applied` when every change
    /// applied while Mynou runs, or `applying` with the `restart_reasons`
    /// that make it replace its engine. Nothing changes when it is refused.
    pub fn update_settings(&self, body: &Value) -> Result<Value> {
        let data_dir = self.config().data_dir.clone();
        let document = &full_folders(document(body)?.clone(), &data_dir)?;
        let mut config = config::from_json(document, &data_dir)?;
        crate::access::require(
            &config.listen,
            lock(&self.store)?.access()?.is_some(),
            config.local_network_open,
        )?;
        *lock(&self.settings_error)? = None;
        let mut value = Value::object();
        if !self.supervised.load(Ordering::Acquire) {
            self.save_settings(document)?;
            value.insert("state", "saved");
            value.insert("restart_required", true);
            return Ok(value);
        }
        // One change applies at a time; the lock guards no data.
        let _apply = self
            .settings_apply
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.stopped.load(Ordering::Acquire) {
            return Err(
                "Mynou is stopping or restarting its engine: save again in a moment".into(),
            );
        }
        let running = self.config();
        keep_listen(&mut config, &running);
        // Live changes need an engine that started: one still starting, or
        // that could not, opens again with the new settings.
        let mut reasons = if lock(&self.pending_settings)?.is_some() {
            vec!["A change saved just before is still being applied".to_owned()]
        } else {
            match self.startup_state()? {
                "ready" => {
                    let before = shown_folders(running.document.clone(), &running.data_dir);
                    changes::restart_reasons(&before, document)
                }
                "failed" => vec!["Mynou could not start".to_owned()],
                _ => vec!["Mynou is still starting".to_owned()],
            }
        };
        if reasons.is_empty() {
            match self.apply_live(config, &running, document)? {
                None => {
                    value.insert("state", "applied");
                    return Ok(value);
                }
                Some(reason) => {
                    reasons.push(reason);
                    // The new engine takes the document as it was validated.
                    config = config::from_json(document, &data_dir)?;
                    keep_listen(&mut config, &running);
                }
            }
        }
        for reason in &reasons {
            crate::info!("Settings: Mynou restarts its engine for {reason}");
        }
        *lock(&self.pending_settings)? = Some(config);
        value.insert("state", "applying");
        value.insert(
            "restart_reasons",
            Value::Array(reasons.into_iter().map(Value::String).collect()),
        );
        Ok(value)
    }

    /// Applies `config`, whose changes [`changes`] found live, while Mynou
    /// runs, then saves `document`. `None` once applied and saved; an error
    /// leaves the running and saved settings as they were. `Some` names why
    /// it still needs a new engine; then the document may already be saved,
    /// and the new engine applies it whole.
    fn apply_live(
        &self,
        mut config: Config,
        running: &Arc<Config>,
        document: &Value,
    ) -> Result<Option<String>> {
        // The same indexers and IRC sources, in place, take over what the
        // running ones hold; anything else needs a new engine.
        let mut irc = config.irc.clone();
        for (new, old) in irc.sources.iter_mut().zip(&running.irc.sources) {
            new.protection = old.protection;
        }
        let same = config.sources.len() == running.sources.len()
            && config
                .sources
                .iter()
                .zip(&running.sources)
                .all(|(new, old)| crate::indexers::same_source(new, old))
            && irc == running.irc;
        if !same {
            return Ok(Some("Indexers or IRC sources (indexers, irc)".into()));
        }
        crate::torrent::check_settings(&config.download_policy, &config.client_identities)?;
        for (new, old) in config.sources.iter_mut().zip(&running.sources) {
            new.options.keep_runtime(&old.options);
        }
        config.irc.clone_from(&running.irc);
        config.catalog.network.clone_from(&running.catalog.network);
        // Plex's own origins are no settings; only tests replace them.
        config
            .plex
            .token_override
            .clone_from(&running.plex.token_override);
        config
            .plex
            .identity_url
            .clone_from(&running.plex.identity_url);
        config
            .plex
            .community_url
            .clone_from(&running.plex.community_url);
        config
            .plex
            .metadata_url
            .clone_from(&running.plex.metadata_url);
        let enabled_changed = config
            .sources
            .iter()
            .zip(&running.sources)
            .any(|(new, old)| new.options.enabled != old.options.enabled);
        let previous = self.replace_config(config);
        let applied = self
            .retune_client()
            .and_then(|()| self.save_settings(document));
        if let Err(error) = applied {
            // Back to the settings that ran: the client takes them again.
            self.replace_config(Config::clone(&previous));
            if let Err(again) = self.retune_client() {
                crate::error!("Settings: the native client kept the new limits: {again}");
            }
            return Err(format!("Settings were not applied: {error}"));
        }
        // What derives from the settings is read again.
        *lock(&self.library_titles)? = Default::default();
        if enabled_changed && let Err(error) = self.settle_indexer_policies() {
            // A start settles them from the saved document.
            return Ok(Some(format!(
                "Indexers turned on or off could not apply while Mynou runs: {error}"
            )));
        }
        let before = shown_folders(previous.document.clone(), &previous.data_dir);
        let changed = changes::changed_settings(&before, document).join(", ");
        crate::info!("Settings applied while Mynou runs: {changed}");
        Ok(None)
    }

    /// Applies each indexer's `enabled` setting to its policy, as a start
    /// does: a paused indexer stops its feed as the pause control does.
    fn settle_indexer_policies(&self) -> Result<()> {
        let config = self.config();
        let mut policies = lock(&self.indexer_store)?;
        for source in &config.sources {
            if policies.settle_configured(source)? == Some(false) {
                lock(&self.feed_store)?.suspend(&crate::indexers::feed::source_id(source))?;
            }
        }
        Ok(())
    }

    /// Saves the document for the next start of this data directory.
    pub(crate) fn save_settings(&self, document: &Value) -> Result<()> {
        lock(&self.store)?.save_settings(document)?;
        *lock(&self.saved_settings)? = Some(document.clone());
        Ok(())
    }

    pub(crate) fn settings_need_reload(&self) -> bool {
        lock(&self.pending_settings).is_ok_and(|pending| pending.is_some())
    }

    pub(crate) fn take_pending_settings(&self) -> Option<Config> {
        lock(&self.pending_settings).ok()?.take()
    }
}

/// What a new settings document keeps of the running engine's: the listen
/// address until the next start, with what `--host` and `--port` set for
/// this run.
pub(crate) fn keep_listen(config: &mut Config, running: &Config) {
    config.listen.clone_from(&running.listen);
    config.listen_override = running.listen_override;
    if running
        .listen_override
        .is_some_and(|value| value.opens_local_network)
    {
        config.local_network_open = true;
    }
}

impl Engine {
    /// Every secret the settings name, with where its value comes from.
    pub fn secrets(&self) -> Result<Value> {
        let config = self.config();
        let saved = lock(&self.store)?.secrets()?;
        let document = lock(&self.saved_settings)?.clone();
        let mut documents = vec![&config.document];
        documents.extend(document.as_ref());
        Ok(secrets_report(&documents, &saved))
    }

    /// Saves (`{"name", "value"}`) or removes (`"value": null`) one secret.
    /// It applies at once; values are never returned.
    pub fn update_secret(&self, body: &Value) -> Result<Value> {
        let mut store = lock(&self.store)?;
        let mut secrets = store.secrets()?;
        apply_secret(&mut secrets, body)?;
        store.save_secrets(&secrets)?;
        config::install_secrets(secrets);
        drop(store);
        self.secrets()
    }
}

/// Names and sources of the secrets the documents name or the store holds.
pub fn secrets_report(documents: &[&Value], saved: &BTreeMap<String, String>) -> Value {
    let mut names: BTreeSet<String> = saved.keys().cloned().collect();
    for document in documents {
        names.extend(config::secret_names(document));
    }
    let mut value = Value::object();
    value.insert(
        "secrets",
        Value::Array(
            names
                .iter()
                .map(|name| {
                    let mut entry = Value::object();
                    entry.insert("name", name.as_str());
                    entry.insert(
                        "source",
                        if saved.contains_key(name) {
                            "stored"
                        } else {
                            config::source(name)
                        },
                    );
                    entry
                })
                .collect(),
        ),
    );
    value
}

/// Applies one `{"name", "value"}` update (a `null` value removes it).
pub fn apply_secret(secrets: &mut BTreeMap<String, String>, body: &Value) -> Result<()> {
    let map = body.as_object().ok_or("Expected a JSON object")?;
    if map
        .keys()
        .any(|key| !matches!(key.as_str(), "name" | "value"))
    {
        return Err("Secret updates accept only name and value".into());
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .ok_or("name is required")?;
    config::check_secret_name(name)?;
    match body.get("value") {
        Some(Value::Null) => {
            secrets.remove(name);
        }
        Some(Value::String(value)) => {
            config::check_secret_value(value)?;
            secrets.insert(name.into(), value.clone());
            if secrets.len() > config::MAX_SECRETS {
                return Err("At most 256 secrets can be stored".into());
            }
        }
        _ => return Err("value must be a string, or null to remove the secret".into()),
    }
    Ok(())
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
