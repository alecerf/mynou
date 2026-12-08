use crate::{
    Result,
    json::Value,
    torrent::{ClientIdentity, DownloadConfig, TransferPolicy},
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

/// The `--host` and `--port` of `mynou serve`: each replaces its part of the
/// saved listen address, for this run only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenOverride {
    pub host: Option<std::net::IpAddr>,
    pub port: Option<u16>,
    /// Set at startup when the run's address reaches the network and no
    /// password exists: computers on the local network come in without one,
    /// as with Settings, Network's switch, for this run.
    pub opens_local_network: bool,
}

impl ListenOverride {
    /// The override the two options name, or none when neither is given.
    pub fn parse(host: Option<&str>, port: Option<&str>) -> Result<Option<Self>> {
        let host = host
            .map(|text| {
                text.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .map_err(|_| {
                        format!(
                            "--host takes an IP address, such as 127.0.0.1, 0.0.0.0 or ::, not {text}"
                        )
                    })
            })
            .transpose()?;
        let port = port
            .map(|text| {
                text.parse::<u16>()
                    .ok()
                    .filter(|port| *port > 0)
                    .ok_or_else(|| format!("--port takes a number from 1 to 65535, not {text}"))
            })
            .transpose()?;
        Ok((host.is_some() || port.is_some()).then_some(Self {
            host,
            port,
            opens_local_network: false,
        }))
    }

    /// `listen` with the parts this override replaces.
    pub fn apply(&self, listen: &str) -> Result<String> {
        let mut address = listen
            .parse::<std::net::SocketAddr>()
            .map_err(|_| format!("Configuration: invalid listen address {listen}"))?;
        if let Some(host) = self.host {
            address.set_ip(host);
        }
        if let Some(port) = self.port {
            address.set_port(port);
        }
        Ok(address.to_string())
    }
}

impl Config {
    /// Listens where `--host` and `--port` say for this run, whatever the
    /// saved address.
    pub fn override_listen(&mut self, value: ListenOverride) -> Result<()> {
        self.listen = value.apply(&self.listen)?;
        self.listen_override = Some(value);
        Ok(())
    }

    /// Without a password, `--host` on the network lets computers on the
    /// local network in without one for this run; anything else still needs
    /// a password, so it stays out. With a password, nothing changes.
    pub fn open_local_network_without_password(&mut self, password_set: bool) {
        if let Some(value) = &mut self.listen_override
            && !password_set
            && !crate::access::loopback(&self.listen)
        {
            value.opens_local_network = true;
            self.local_network_open = true;
        }
    }
}

/// Secret values in one store record, and the size of each.
pub const MAX_SECRETS: usize = 256;
pub const MAX_SECRET_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitoring {
    pub enabled: bool,
    pub interval_secs: u64,
    pub max_checks: usize,
    /// Each library title is also searched for once per interval. Off,
    /// better versions come only from feeds and IRC announcements.
    pub search: bool,
}

impl Default for Monitoring {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 3600,
            max_checks: 32,
            search: true,
        }
    }
}

/// The search of wanted titles, those with no acceptable release yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// Each wanted title is searched at most once per interval.
    pub interval_secs: u64,
    /// Titles searched in one hourly pass, spread evenly over the hour.
    pub titles_per_pass: u32,
    /// Days after a film's first theatrical release after which it counts as
    /// released, when TMDB gives no earlier digital, physical or TV release.
    pub theatrical_delay_days: u32,
}

impl Default for Wanted {
    fn default() -> Self {
        Self {
            interval_secs: 21_600,
            titles_per_pass: 20,
            theatrical_delay_days: 90,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathMapping {
    pub mynou_prefix: String,
    pub plex_prefix: String,
}

#[derive(Clone, Debug)]
pub struct Plex {
    pub enabled: bool,
    pub url: String,
    pub watchlist_url: String,
    pub token_env: String,
    pub movies_section: String,
    pub series_section: String,
    pub token_override: Option<String>,
    pub path_mappings: Vec<PathMapping>,
    /// Plex services the connection's token also reads: the account, the
    /// community API (friends and their watchlists) and the metadata of a
    /// watchlist item. Not settings: Plex's own origins, which only tests
    /// replace.
    pub identity_url: String,
    pub community_url: String,
    pub metadata_url: String,
}

/// The account behind the Plex connection's token.
pub const PLEX_IDENTITY_URL: &str = "https://plex.tv/api/v2/user";
/// Plex's community API, which lists friends and their watchlists.
pub const PLEX_COMMUNITY_URL: &str = "https://community.plex.tv/api";
/// Where an item of a watchlist is described, with its TMDB identity.
pub const PLEX_METADATA_URL: &str = "https://discover.provider.plex.tv/library/metadata/";
#[derive(Clone)]
pub struct Catalog {
    pub enabled: bool,
    pub url: String,
    pub token_env: String,
    /// The VPN, when TMDB goes through it; the engine sets it.
    pub(crate) network: Option<Arc<dyn crate::torrent::transport::Network>>,
}
impl std::fmt::Debug for Catalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalog")
            .field("enabled", &self.enabled)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}
/// What goes through the VPN while it is on. With the VPN off, all of it is
/// direct.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpnUses {
    pub torrents: bool,
    /// Indexers and IRC sources.
    pub indexers: bool,
    pub tmdb: bool,
}
#[derive(Clone, Debug)]
pub struct Source {
    pub options: crate::indexers::Options,
    pub name: String,
    pub kind: String,
    pub url: String,
    pub api_key_env: String,
}
#[derive(Clone, Debug)]
pub struct Config {
    /// Holds `state/`; relative settings paths resolve against it.
    pub data_dir: PathBuf,
    /// The settings document this configuration was validated from.
    pub document: Value,
    pub store_dir: PathBuf,
    /// Where the API listens: the saved address, or the one `--host` and
    /// `--port` gave `mynou serve` for this run.
    pub listen: String,
    /// The `--host` and `--port` of this run, which the saved address does
    /// not change until Mynou starts without them.
    pub listen_override: Option<ListenOverride>,
    /// Host names the owner allows besides the detected ones, when `listen`
    /// is reachable from the network.
    pub allowed_hosts: Vec<String>,
    /// Computers on the local network use Mynou without signing in.
    pub local_network_open: bool,
    pub vpn: VpnUses,
    pub movies_root: PathBuf,
    pub series_root: PathBuf,
    pub downloads: DownloadConfig,
    pub download_policy: TransferPolicy,
    pub downloads_enabled: bool,
    /// Identities shown to chosen trackers instead of Mynou's own; none by
    /// default.
    pub client_identities: Vec<ClientIdentity>,
    /// Bytes of missing small files (never video) a cross-seed may download.
    pub cross_seed_missing_bytes: u64,
    pub cross_seed_folders: CrossSeedFolders,
    /// Bytes per second a check of a torrent's existing files reads at most;
    /// zero does not limit it.
    pub check_limit_bps: u64,
    pub poll_interval_ms: u64,
    pub lease_duration_secs: u64,
    pub workers: usize,
    pub max_attempts: u32,
    pub minimum_seeders: u64,
    pub selection: crate::selection::SelectionConfig,
    pub monitoring: Monitoring,
    pub wanted: Wanted,
    pub series_packs_enabled: bool,
    /// Install published updates in the background, the way Plex does.
    pub updates_automatic: bool,
    pub plex: Plex,
    pub catalog: Catalog,
    pub sources: Vec<Source>,
    pub requesters: crate::requesters::Settings,
    pub irc: crate::irc::Settings,
}

/// The settings an engine runs with. A change that applies without a new
/// engine replaces them whole: each reader takes the current ones and keeps
/// them for what it is doing, so it never sees half of a change.
pub struct Running {
    current: RwLock<Arc<Config>>,
}

impl Running {
    pub fn new(config: Config) -> Self {
        Self {
            current: RwLock::new(Arc::new(config)),
        }
    }

    /// The current settings.
    pub fn get(&self) -> Arc<Config> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Runs with `config` from now on; returns the settings it replaces.
    pub fn replace(&self, config: Config) -> Arc<Config> {
        let mut current = self.current.write().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *current, Arc::new(config))
    }
}

/// Where cross-seed discovery places new cross-seeds, and the folders it
/// scans for releases that no transfer holds. Each folder is relative to the
/// download folder; none is set by default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrossSeedFolders {
    /// New cross-seeds are hard links of their source's files in this folder,
    /// added as torrents over files on disk. `None` seeds them from the
    /// source's own files, read-only.
    pub folder: Option<String>,
    /// Folders whose entries are searched for by name.
    pub scan: Vec<String>,
    /// How often those folders are listed again; `None` never lists them.
    pub scan_interval_secs: Option<u64>,
}

/// What a cross-seed may download by default: 50 MB of extras.
const CROSS_SEED_MISSING_BYTES: u64 = 50_000_000;
/// Folders a cross-seed scan lists at most.
const MAX_SCAN_FOLDERS: usize = 16;
const SCAN_INTERVAL: &str =
    "Configuration: cross_seed_scan_interval_secs must be null or from 3600 to 2592000";
/// Free space kept by default on every disk Mynou writes media to: 100 MB,
/// the default of Radarr and Sonarr.
const MIN_FREE_BYTES: u64 = 100_000_000;
/// The largest free space to keep that the setting accepts: 1 PB.
const MAX_FREE_BYTES: u64 = 1_000_000_000_000_000;

fn object(items: Vec<(&str, Value)>) -> Value {
    Value::Object(items.into_iter().map(|(k, v)| (k.into(), v)).collect())
}
fn n(v: u64) -> Value {
    Value::Number(v as f64)
}
pub fn default_json() -> Value {
    object(vec![
        ("schema_version", n(1)),
        ("listen", "127.0.0.1:8787".into()),
        ("poll_interval_ms", n(500)),
        ("lease_duration_secs", n(60)),
        ("workers", n(2)),
        ("max_attempts", n(10)),
        ("minimum_seeders", n(1)),
        (
            "selection",
            crate::selection::SelectionConfig::fresh().to_json(),
        ),
        (
            "monitoring",
            object(vec![
                ("enabled", false.into()),
                ("interval_secs", n(3600)),
                ("max_checks", n(32)),
                ("search", true.into()),
            ]),
        ),
        (
            "wanted",
            object(vec![
                ("interval_secs", n(21_600)),
                ("titles_per_pass", n(20)),
                ("theatrical_delay_days", n(90)),
            ]),
        ),
        (
            "library",
            object(vec![
                ("movies_root", "library/movies".into()),
                ("series_root", "library/series".into()),
            ]),
        ),
        (
            "downloads",
            object(vec![
                ("enabled", true.into()),
                ("data_dir", "downloads".into()),
                ("state_dir", "state/torrents".into()),
                ("listen_port", n(6881)),
                ("seed", true.into()),
                ("dht", true.into()),
                ("pex", true.into()),
                ("max_active", n(2)),
                ("max_seeding", n(0)),
                ("max_peers", n(50)),
                ("download_limit_bps", n(0)),
                ("upload_limit_bps", n(0)),
                ("seed_ratio_milli", Value::Null),
                ("seed_time_secs", Value::Null),
                ("cross_seed_missing_bytes", n(CROSS_SEED_MISSING_BYTES)),
                ("cross_seed_folder", Value::Null),
                ("cross_seed_scan_folders", Value::Array(Vec::new())),
                ("cross_seed_scan_interval_secs", Value::Null),
                ("min_free_bytes", n(MIN_FREE_BYTES)),
                ("check_limit_bps", n(0)),
                ("client_identities", Value::Array(Vec::new())),
            ]),
        ),
        (
            "plex",
            object(vec![
                ("enabled", false.into()),
                ("url", "http://127.0.0.1:32400".into()),
                (
                    "watchlist_url",
                    "https://discover.provider.plex.tv/library/sections/watchlist/all".into(),
                ),
                ("token_env", "MYNOU_PLEX_TOKEN".into()),
                ("movies_section", "1".into()),
                ("series_section", "2".into()),
                ("path_mappings", Value::Array(Vec::new())),
            ]),
        ),
        (
            "catalog",
            object(vec![
                ("enabled", false.into()),
                ("url", "https://api.themoviedb.org/3".into()),
                ("token_env", "MYNOU_TMDB_TOKEN".into()),
            ]),
        ),
        (
            "vpn",
            object(vec![
                ("torrents", true.into()),
                ("indexers", false.into()),
                ("tmdb", false.into()),
            ]),
        ),
        ("series_packs", object(vec![("enabled", false.into())])),
        ("updates", object(vec![("automatic", true.into())])),
        ("indexers", Value::Array(Vec::new())),
    ])
}

fn text(v: &Value, k: &str, default: &str) -> Result<String> {
    match v.get(k) {
        None => Ok(default.into()),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.trim().into()),
        _ => Err(format!("Configuration: {k} must be a nonempty string")),
    }
}
fn number(v: &Value, k: &str, default: u64, max: u64) -> Result<u64> {
    let n = match v.get(k) {
        None => default,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("Configuration: {k} must be an integer"))?,
    };
    if n > max {
        return Err(format!("Configuration: {k} is too large"));
    }
    Ok(n)
}
fn boolean(v: &Value, k: &str, default: bool) -> Result<bool> {
    match v.get(k) {
        None => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("Configuration: {k} must be a boolean")),
    }
}
fn section<'a>(v: &'a Value, k: &str) -> Result<&'a Value> {
    let s = v
        .get(k)
        .ok_or_else(|| format!("Configuration: missing section {k}"))?;
    if s.as_object().is_none() {
        return Err(format!("Configuration: {k} must be an object"));
    }
    Ok(s)
}
/// Fields Mynou does not know are ignored, so older or newer documents load.
fn expect_object(v: &Value) -> Result<()> {
    v.as_object().ok_or("Configuration: expected an object")?;
    Ok(())
}
fn absolute_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("Configuration: cannot determine current directory: {error}"))?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Collapsing a parent after a symlink changes its filesystem meaning.
                // Keep ordinary symlink components visible to storage/import checks.
                crate::store::reject_symlinks(&normalized)
                    .map_err(|error| format!("Configuration: {error}"))?;
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    Ok(normalized)
}

pub(crate) fn path(base: &Path, value: String) -> Result<PathBuf> {
    let p = PathBuf::from(value);
    absolute_path(&if p.is_absolute() { p } else { base.join(p) })
}

fn mapping_path(value: &Value, name: &str) -> Result<String> {
    let path = value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Configuration: path mapping {name} must be a string"))?;
    if path.len() > 4096
        || !path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || (path != "/"
            && path[1..]
                .split('/')
                .any(|component| matches!(component, "" | "." | "..")))
    {
        return Err(format!(
            "Configuration: path mapping {name} requires a normalized absolute path of at most 4096 bytes"
        ));
    }
    Ok(path.into())
}

fn path_mappings(plex: &Value) -> Result<Vec<PathMapping>> {
    let Some(value) = plex.get("path_mappings") else {
        return Ok(Vec::new());
    };
    let entries = value
        .as_array()
        .ok_or("Configuration: plex.path_mappings must be an array")?;
    if entries.len() > 32 {
        return Err("Configuration: plex.path_mappings allows at most 32 entries".into());
    }
    let mut mappings = Vec::with_capacity(entries.len());
    let mut prefixes = std::collections::BTreeSet::new();
    for entry in entries {
        expect_object(entry)?;
        let mynou_prefix = mapping_path(entry, "mynou_prefix")?;
        let plex_prefix = mapping_path(entry, "plex_prefix")?;
        if !prefixes.insert(mynou_prefix.clone()) {
            return Err("Configuration: duplicate Plex path mapping Mynou prefix".into());
        }
        mappings.push(PathMapping {
            mynou_prefix,
            plex_prefix,
        });
    }
    Ok(mappings)
}

fn allowed_hosts(value: &Value) -> Result<Vec<String>> {
    let Some(section) = value.get("access") else {
        return Ok(Vec::new());
    };
    expect_object(section)?;
    let Some(names) = section.get("allowed_hosts") else {
        return Ok(Vec::new());
    };
    let names = names
        .as_array()
        .ok_or("Configuration: access.allowed_hosts must be an array")?;
    if names.len() > crate::access::MAX_ALLOWED_HOSTS {
        return Err(format!(
            "Configuration: access.allowed_hosts allows at most {} names",
            crate::access::MAX_ALLOWED_HOSTS
        ));
    }
    names
        .iter()
        .map(|name| {
            crate::access::check_allowed_host(
                name.as_str()
                    .ok_or("Configuration: access.allowed_hosts takes strings")?,
            )
        })
        .collect()
}

fn local_network_open(value: &Value) -> Result<bool> {
    match value.get("access") {
        Some(section) => boolean(section, "local_network_open", false),
        None => Ok(false),
    }
}

/// Only torrents go through the VPN unless chosen otherwise.
fn vpn_uses(value: &Value) -> Result<VpnUses> {
    let Some(section) = value.get("vpn") else {
        return Ok(VpnUses {
            torrents: true,
            indexers: false,
            tmdb: false,
        });
    };
    expect_object(section)?;
    Ok(VpnUses {
        torrents: boolean(section, "torrents", true)?,
        indexers: boolean(section, "indexers", false)?,
        tmdb: boolean(section, "tmdb", false)?,
    })
}

fn monitoring(value: &Value) -> Result<Monitoring> {
    let Some(section) = value.get("monitoring") else {
        return Ok(Monitoring::default());
    };
    expect_object(section)?;
    let interval_secs = number(section, "interval_secs", 3600, 86400)?;
    let max_checks = number(section, "max_checks", 32, 256)? as usize;
    if interval_secs < 60 || max_checks == 0 {
        return Err(
            "Configuration: monitoring requires interval_secs between 60 and 86400 and max_checks between 1 and 256"
                .into(),
        );
    }
    Ok(Monitoring {
        enabled: boolean(section, "enabled", false)?,
        interval_secs,
        max_checks,
        search: boolean(section, "search", true)?,
    })
}

fn wanted(value: &Value) -> Result<Wanted> {
    let defaults = Wanted::default();
    let Some(section) = value.get("wanted") else {
        return Ok(defaults);
    };
    expect_object(section)?;
    let interval_secs = number(section, "interval_secs", defaults.interval_secs, 2_592_000)?;
    let titles_per_pass = number(section, "titles_per_pass", 20, 120)? as u32;
    if interval_secs < 3_600 || titles_per_pass == 0 {
        return Err(
            "Configuration: wanted requires interval_secs between 3600 and 2592000 and titles_per_pass between 1 and 120"
                .into(),
        );
    }
    Ok(Wanted {
        interval_secs,
        titles_per_pass,
        theatrical_delay_days: number(section, "theatrical_delay_days", 90, 730)? as u32,
    })
}

/// A folder of the download folder, as plain names joined by `/`. It may not
/// look like an info hash, which names Mynou's own transfer folders, nor hold
/// or lie in any of `apart`: the library and Mynou's state.
fn download_folder(data_dir: &Path, apart: &[&Path], key: &str, value: &Value) -> Result<String> {
    let text = value.as_str().unwrap_or_default();
    let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty()).collect();
    let plain = |part: &&str| {
        !matches!(*part, "." | "..") && part.len() <= 255 && !part.chars().any(char::is_control)
    };
    if text.starts_with('/') || text.len() > 1024 || parts.is_empty() || !parts.iter().all(plain) {
        return Err(format!("Configuration: {key} must be a relative folder"));
    }
    let first = parts[0];
    if matches!(first.len(), 40 | 64) && first.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("Configuration: {key} looks like an info hash"));
    }
    let folder = parts.join("/");
    let full = data_dir.join(&folder);
    if apart
        .iter()
        .any(|other| full.starts_with(other) || other.starts_with(&full))
    {
        return Err(format!("Configuration: {key} overlaps library or state"));
    }
    Ok(folder)
}

/// The cross-seed folder and the scanned folders, all off by default.
fn cross_seed_folders(d: &Value, data_dir: &Path, apart: &[&Path]) -> Result<CrossSeedFolders> {
    let folder = |key: &str, value: &Value| download_folder(data_dir, apart, key, value);
    let set = |key: &str| d.get(key).filter(|value| **value != Value::Null);
    let placed = set("cross_seed_folder")
        .map(|value| folder("cross_seed_folder", value))
        .transpose()?;
    let mut scan = Vec::new();
    if let Some(value) = set("cross_seed_scan_folders") {
        let entries = value
            .as_array()
            .ok_or("Configuration: cross_seed_scan_folders must be an array")?;
        if entries.len() > MAX_SCAN_FOLDERS {
            return Err("Configuration: at most 16 cross_seed_scan_folders".into());
        }
        for entry in entries {
            let name = folder("cross_seed_scan_folders", entry)?;
            if !scan.contains(&name) {
                scan.push(name);
            }
        }
    }
    let scan_interval_secs = match set("cross_seed_scan_interval_secs").map(Value::as_u64) {
        None => None,
        Some(Some(secs @ 3_600..=2_592_000)) => Some(secs),
        Some(_) => return Err(SCAN_INTERVAL.into()),
    };
    Ok(CrossSeedFolders {
        folder: placed,
        scan,
        scan_interval_secs,
    })
}

fn download_policy(downloads: &Value) -> Result<TransferPolicy> {
    let policy = Value::Object(
        [
            "download_limit_bps",
            "upload_limit_bps",
            "seed_ratio_milli",
            "seed_time_secs",
        ]
        .into_iter()
        .filter_map(|name| {
            downloads
                .get(name)
                .map(|value| (name.into(), value.clone()))
        })
        .collect(),
    );
    TransferPolicy::from_json(&policy).map_err(|error| format!("Configuration: downloads: {error}"))
}

/// The data directory: `--dir`, else `MYNOU_HOME`, else the account's
/// default, [`default_data_dir`].
pub fn data_dir(option: Option<&str>) -> Result<PathBuf> {
    let path = match option {
        Some(path) if !path.trim().is_empty() => PathBuf::from(path),
        Some(_) => return Err("--dir requires a directory".into()),
        None => match std::env::var_os("MYNOU_HOME").filter(|v| !v.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => default_data_dir(
                std::env::var_os("HOME").map(PathBuf::from),
                std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
            )?,
        },
    };
    absolute_path(&path)
}

/// The XDG data directory: `$XDG_DATA_HOME/mynou`, else
/// `~/.local/share/mynou`. `XDG_DATA_HOME` counts only when absolute, as the
/// XDG rules say.
fn default_data_dir(home: Option<PathBuf>, xdg_data_home: Option<PathBuf>) -> Result<PathBuf> {
    let base = match xdg_data_home.filter(|path| path.is_absolute()) {
        Some(base) => base,
        None => home
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or("Set --dir or MYNOU_HOME: HOME is missing for the default data directory")?
            .join(".local/share"),
    };
    Ok(base.join("mynou"))
}

/// The job store, which also holds the settings and secrets.
pub fn store_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("state/jobs")
}

/// Loads the saved settings and secrets of a stopped installation; without
/// saved settings, the defaults apply. A running service holds the store.
pub fn load(data_dir: &Path) -> Result<Config> {
    let data_dir = absolute_path(data_dir)?;
    let store = store_dir(&data_dir);
    let (document, secrets) = if crate::store::Store::directory_exists(&store)? {
        let mut store = crate::store::Store::open_read_only(&store)?;
        (store.settings()?, store.secrets()?)
    } else {
        (None, BTreeMap::new())
    };
    install_secrets(secrets);
    from_json(&document.unwrap_or_else(default_json), &data_dir)
}
pub fn from_json(v: &Value, base: &Path) -> Result<Config> {
    if number(v, "schema_version", 0, 1)? != 1 {
        return Err("Configuration: use schema 1".into());
    }
    check_secret_fields(v)?;
    let library = section(v, "library")?;
    let d = section(v, "downloads")?;
    let p = section(v, "plex")?;
    let c = section(v, "catalog")?;
    let mut sources = Vec::new();
    if let Some(indexers) = v.get("indexers") {
        for source in indexers
            .as_array()
            .ok_or("Configuration: indexers must be an array")?
        {
            expect_object(source)?;
            let kind = text(source, "kind", "json")?;
            if !["rss", "json", "torznab"].contains(&kind.as_str()) {
                return Err("Configuration: expected an rss, json or torznab source".into());
            }
            let url = text(source, "url", "")?;
            crate::net::parse_url(&url)?;
            // The indexer's website, for people to open from the settings;
            // Mynou itself never requests it.
            let site = text(source, "site_url", "")?;
            if !site.is_empty() {
                crate::net::parse_url(&site)
                    .map_err(|e| format!("Configuration: indexer website: {e}"))?;
            }
            sources.push(Source {
                options: crate::indexers::Options::from_json(source, &url)?,
                name: text(source, "name", "source")?,
                kind,
                url,
                api_key_env: text(source, "api_key_env", "MYNOU_INDEXER_API_KEY")?,
            });
        }
    }
    if sources.iter().filter(|s| s.options.watch.enabled).count()
        > crate::indexers::feed::MAX_WATCHED
    {
        return Err("Configuration: too many watched feeds".into());
    }
    let workers = number(v, "workers", 2, 32)? as usize;
    let max_active = number(d, "max_active", 2, u32::MAX as u64)? as usize;
    let max_peers = number(d, "max_peers", 50, u32::MAX as u64)? as usize;
    let poll_interval_ms = number(v, "poll_interval_ms", 500, 3600000)?;
    let lease_duration_secs = number(v, "lease_duration_secs", 60, 86400)?;
    if workers == 0 || poll_interval_ms < 10 || lease_duration_secs < 5 {
        return Err("Configuration: invalid concurrency or timing settings".into());
    }
    let listen = text(v, "listen", "127.0.0.1:8787")?;
    // Another address also needs a password, or the local network opened:
    // see `access::require`.
    listen
        .parse::<std::net::SocketAddr>()
        .map_err(|_| "Configuration: listen requires an IP address and port, such as 127.0.0.1:8787 or 0.0.0.0:80")?;
    let allowed_hosts = allowed_hosts(v)?;
    let local_network_open = local_network_open(v)?;
    let vpn = vpn_uses(v)?;
    for url in [
        text(p, "url", "http://127.0.0.1:32400")?,
        text(
            p,
            "watchlist_url",
            "https://discover.provider.plex.tv/library/sections/watchlist/all",
        )?,
        text(c, "url", "https://api.themoviedb.org/3")?,
    ] {
        crate::net::parse_url(&url)?;
    }
    let selection = match v.get("selection") {
        Some(selection) => crate::selection::SelectionConfig::from_json(selection)?,
        None => crate::selection::SelectionConfig::default(),
    };
    let series_packs_enabled = match v.get("series_packs") {
        None => false,
        Some(section) => {
            expect_object(section)?;
            boolean(section, "enabled", false)?
        }
    };
    let updates_automatic = match v.get("updates") {
        None => true,
        Some(section) => {
            expect_object(section)?;
            boolean(section, "automatic", true)?
        }
    };
    let base = absolute_path(base)?;
    let requesters = crate::requesters::Settings::from_json(v.get("requesters"), &base)?;
    let mut irc = match v.get("irc") {
        Some(v) => crate::irc::Settings::from_json(v, &selection)?,
        None => crate::irc::Settings::default(),
    };
    // Indexers and IRC sources go through the VPN together, as chosen.
    let protection = if vpn.indexers {
        crate::source_network::Protection::Protected
    } else {
        crate::source_network::Protection::Direct
    };
    for source in &mut sources {
        source.options.protection = protection;
    }
    for source in &mut irc.sources {
        source.protection = protection;
    }
    // A rule names a token account, or a Plex friend (or the owner), whose
    // requester is `plex-<Plex user ID>`.
    if irc.rules.iter().any(|r| {
        r.requester.as_ref().is_some_and(|id| {
            crate::requesters::plex_user(id).is_none()
                && !requesters.accounts.iter().any(|a| &a.id == id)
        })
    }) {
        return Err("IRC: rule requester is not configured".into());
    }
    for lookup in irc
        .sources
        .iter()
        .filter_map(|s| s.announcement_lookup.as_ref())
    {
        if !sources.iter().any(|s| {
            s.options.id.as_deref() == Some(&lookup.indexer)
                && (s.kind == "torznab"
                    || (s.kind == "json" && s.options.mapping.describes_details()))
        }) {
            return Err("IRC: lookup_indexer must name a Torznab indexer, or a JSON indexer whose mapping has details, tmdb_id and info_hash, with that id".into());
        }
    }
    for release in irc
        .sources
        .iter()
        .filter_map(|s| s.announcement_release.as_ref())
    {
        if !sources
            .iter()
            .any(|s| s.options.id.as_deref() == Some(&release.indexer) && s.options.watch.enabled)
        {
            return Err("IRC: a release format needs a watched indexer with that id".into());
        }
    }
    let movies_root = path(&base, text(library, "movies_root", "library/movies")?)?;
    let series_root = path(&base, text(library, "series_root", "library/series")?)?;
    let downloads = DownloadConfig {
        data_dir: path(&base, text(d, "data_dir", "downloads")?)?,
        state_dir: path(&base, text(d, "state_dir", "state/torrents")?)?,
        listen_port: number(d, "listen_port", 6881, 65535)? as u16,
        seed: boolean(d, "seed", true)?,
        dht: boolean(d, "dht", true)?,
        pex: boolean(d, "pex", true)?,
        max_active,
        max_seeding: number(d, "max_seeding", 0, u32::MAX as u64)? as usize,
        max_peers,
        min_free_bytes: number(d, "min_free_bytes", MIN_FREE_BYTES, MAX_FREE_BYTES)?,
    };
    let store = store_dir(&base);
    let apart = [
        movies_root.as_path(),
        series_root.as_path(),
        downloads.state_dir.as_path(),
        store.as_path(),
    ];
    let cross_seed_folders = cross_seed_folders(d, &downloads.data_dir, &apart)?;
    Ok(Config {
        store_dir: store_dir(&base),
        data_dir: base.clone(),
        document: v.clone(),
        listen,
        listen_override: None,
        allowed_hosts,
        local_network_open,
        vpn,
        movies_root,
        series_root,
        downloads,
        cross_seed_folders,
        download_policy: download_policy(d)?,
        downloads_enabled: boolean(d, "enabled", true)?,
        client_identities: ClientIdentity::list_from_json(d.get("client_identities"))?,
        cross_seed_missing_bytes: number(
            d,
            "cross_seed_missing_bytes",
            CROSS_SEED_MISSING_BYTES,
            10_000_000_000,
        )?,
        check_limit_bps: number(d, "check_limit_bps", 0, 1_000_000_000_000)?,
        poll_interval_ms,
        lease_duration_secs,
        workers,
        max_attempts: number(v, "max_attempts", 10, 1000)? as u32,
        minimum_seeders: number(v, "minimum_seeders", 1, 1000000)?,
        selection,
        monitoring: monitoring(v)?,
        wanted: wanted(v)?,
        series_packs_enabled,
        updates_automatic,
        plex: Plex {
            enabled: boolean(p, "enabled", false)?,
            url: text(p, "url", "http://127.0.0.1:32400")?,
            watchlist_url: text(
                p,
                "watchlist_url",
                "https://discover.provider.plex.tv/library/sections/watchlist/all",
            )?,
            token_env: text(p, "token_env", "MYNOU_PLEX_TOKEN")?,
            movies_section: text(p, "movies_section", "1")?,
            series_section: text(p, "series_section", "2")?,
            token_override: None,
            path_mappings: path_mappings(p)?,
            identity_url: PLEX_IDENTITY_URL.into(),
            community_url: PLEX_COMMUNITY_URL.into(),
            metadata_url: PLEX_METADATA_URL.into(),
        },
        catalog: Catalog {
            enabled: boolean(c, "enabled", false)?,
            url: text(c, "url", "https://api.themoviedb.org/3")?,
            token_env: text(c, "token_env", "MYNOU_TMDB_TOKEN")?,
            network: None,
        },
        sources,
        requesters,
        irc,
    })
}
/// Secrets saved in the store, installed when settings load and whenever one
/// is saved, so that a change applies without a restart.
static STORED: RwLock<BTreeMap<String, String>> = RwLock::new(BTreeMap::new());

pub fn install_secrets(secrets: BTreeMap<String, String>) {
    *STORED.write().unwrap_or_else(|e| e.into_inner()) = secrets;
}

fn stored(name: &str) -> Option<String> {
    STORED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(name)
        .cloned()
}

/// The raw saved secret, else the environment variable of the same name.
/// Only `MYNOU_` variables are read, so that settings cannot reach the rest
/// of the service's environment.
pub fn lookup(name: &str) -> Option<String> {
    stored(name).or_else(|| environment(name))
}

/// Every secret value this process knows, saved or from a `MYNOU_`
/// environment variable other than `MYNOU_HOME`: the log hides them.
pub fn known_secret_values() -> Vec<String> {
    let mut values: Vec<String> = STORED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    values.extend(std::env::vars_os().filter_map(|(name, value)| {
        let name = name.to_str()?;
        (name != "MYNOU_HOME" && check_secret_name(name).is_ok())
            .then(|| value.into_string().ok())
            .flatten()
    }));
    values
}

fn environment(name: &str) -> Option<String> {
    check_secret_name(name).ok()?;
    std::env::var(name).ok()
}

/// A saved secret, else the environment variable of the same name.
pub fn secret(name: &str) -> Result<String> {
    let value = lookup(name).unwrap_or_default().trim().to_owned();
    if value.is_empty() {
        Err(format!("Missing secret {name}"))
    } else if value.contains(['\r', '\n', '\0']) {
        Err(format!("Invalid secret {name}"))
    } else {
        Ok(value)
    }
}

/// Like `secret`, but an unset secret is `None` instead of an error.
pub fn optional_secret(name: &str) -> Result<Option<String>> {
    match source(name) {
        "missing" => Ok(None),
        _ => secret(name).map(Some),
    }
}

/// Where a secret comes from: `stored`, `environment` or `missing`.
pub fn source(name: &str) -> &'static str {
    if stored(name).is_some_and(|v| !v.trim().is_empty()) {
        "stored"
    } else if environment(name).is_some_and(|v| !v.trim().is_empty()) {
        "environment"
    } else {
        "missing"
    }
}

/// Secret names are environment-variable names starting with `MYNOU_`.
pub fn check_secret_name(name: &str) -> Result<()> {
    if name.len() <= "MYNOU_".len()
        || name.len() > 128
        || !name.starts_with("MYNOU_")
        || !name
            .bytes()
            .all(|b| b == b'_' || b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(
            "Secret names start with MYNOU_ and use up to 128 uppercase letters, digits and underscores"
                .into(),
        );
    }
    Ok(())
}

/// Every field ending in `_env` names a secret.
fn check_secret_fields(value: &Value) -> Result<()> {
    match value {
        Value::Object(map) => map.iter().try_for_each(|(key, value)| match value {
            Value::String(name) if key.ends_with("_env") => {
                check_secret_name(name).map_err(|e| format!("Configuration: {key}: {e}"))
            }
            _ => check_secret_fields(value),
        }),
        Value::Array(items) => items.iter().try_for_each(check_secret_fields),
        _ => Ok(()),
    }
}

pub fn check_secret_value(value: &str) -> Result<()> {
    if value.trim().is_empty()
        || value.len() > MAX_SECRET_BYTES
        || value.chars().any(char::is_control)
    {
        return Err("Secret values use 1 to 4096 bytes without control characters".into());
    }
    Ok(())
}

/// Every secret a settings document names (fields ending in `_env`), with
/// the usual ones, so that the interface can offer to set them.
pub fn secret_names(document: &Value) -> BTreeSet<String> {
    fn walk(value: &Value, names: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    match value {
                        Value::String(name) if key.ends_with("_env") => {
                            if check_secret_name(name).is_ok() {
                                names.insert(name.clone());
                            }
                        }
                        _ => walk(value, names),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, names)),
            _ => {}
        }
    }
    let mut names: BTreeSet<String> = [
        "MYNOU_PLEX_TOKEN",
        "MYNOU_TMDB_TOKEN",
        "MYNOU_INDEXER_API_KEY",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    walk(document, &mut names);
    names
}
