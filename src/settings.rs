//! Settings and secrets saved in the job store and managed through the API.
//!
//! A saved settings document is validated with the same rules before anything is written. The
//! supervised service applies it by replacing the engine generation, and keeps
//! it only once the new generation opened; other engines save it for the next
//! start. Secret values are write-only: reports carry names and sources.
use crate::{
    Result,
    config::{self, Config},
    engine::{Engine, lock},
    json::Value,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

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
    pub fn update_settings(&self, body: &Value) -> Result<Value> {
        let data_dir = self.config().data_dir.clone();
        let document = &full_folders(document(body)?.clone(), &data_dir)?;
        let config = config::from_json(document, &data_dir)?;
        crate::access::require(
            &config.listen,
            lock(&self.store)?.access()?.is_some(),
            config.local_network_open,
        )?;
        *lock(&self.settings_error)? = None;
        let mut value = Value::object();
        if self.supervised.load(Ordering::Acquire) {
            *lock(&self.pending_settings)? = Some(config);
            value.insert("state", "applying");
        } else {
            self.save_settings(document)?;
            value.insert("state", "saved");
            value.insert("restart_required", true);
        }
        Ok(value)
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
