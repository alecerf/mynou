//! Native bounded source authentication. Sessions are ephemeral and origin-bound.
#[cfg(test)]
mod contract_tests;
pub mod cross_seed;
pub(crate) mod feed;
pub(crate) mod mapping;
pub(crate) mod policy;
mod session;
pub(crate) mod watch;
use crate::{
    Result,
    config::Source,
    json::Value,
    net::{self, HttpClient, Response},
};
pub use policy::ControlRequest;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
#[derive(Clone, Debug, Default)]
pub enum Authentication {
    #[default]
    None,
    Bearer {
        token_env: String,
    },
    Basic {
        username_env: String,
        password_env: String,
    },
    Form(Form),
}
#[derive(Clone, Debug)]
pub struct Form {
    pub login_url: String,
    pub username_env: String,
    pub password_env: String,
    pub username_field: String,
    pub password_field: String,
    pub cookie_name: String,
    pub max_age_secs: u64,
}
impl Authentication {
    pub fn mode(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bearer { .. } => "bearer",
            Self::Basic { .. } => "basic",
            Self::Form(_) => "form",
        }
    }
}
/// Opt-in bounded polling of an RSS, Torznab or JSON feed for new releases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watch {
    pub enabled: bool,
    pub interval_secs: u64,
}
impl Default for Watch {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 900,
        }
    }
}
/// Opt-in automatic cross-seed discovery over this source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrossSeedDiscovery {
    pub enabled: bool,
    /// Read the feed every `interval_secs` for candidates of completed transfers.
    pub feed: bool,
    pub interval_secs: u64,
    /// Search a Torznab source by name once a transfer completes.
    pub search: bool,
    /// Repeat that search after this delay; `None` searches once per transfer.
    pub search_interval_secs: Option<u64>,
    /// The longest search, in characters, the source accepts: a longer one
    /// is cut between two words to its leading words. `None` sends every
    /// search whole.
    pub max_query_chars: Option<usize>,
}
impl Default for CrossSeedDiscovery {
    fn default() -> Self {
        Self {
            enabled: false,
            feed: true,
            interval_secs: 3_600,
            search: false,
            search_interval_secs: None,
            max_query_chars: None,
        }
    }
}
#[derive(Clone)]
pub struct Options {
    pub id: Option<String>,
    pub protection: crate::source_network::Protection,
    pub(crate) network: Option<Arc<dyn crate::torrent::transport::Network>>,
    policy_initialized: Arc<AtomicBool>,
    policy_enabled: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    reset_pending: Arc<AtomicBool>,
    pub enabled: bool,
    /// New media may come from this source. Off, it is kept for seeding and
    /// cross-seeding only: no search, feed or announcement downloads from it,
    /// and a cross-seed from it must find every file already here.
    pub downloads: bool,
    pub min_interval_ms: u64,
    pub priority: u32,
    pub minimum_seeders: Option<u64>,
    pub prefer_freeleech: bool,
    pub seed_ratio_milli: Option<u32>,
    pub seed_time_secs: Option<u64>,
    pub authentication: Authentication,
    pub watch: Watch,
    pub cross_seed: CrossSeedDiscovery,
    pub(crate) mapping: mapping::Mapping,
    runtime: Arc<Mutex<Runtime>>,
}
impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("enabled", &self.enabled)
            .field("downloads", &self.downloads)
            .field("min_interval_ms", &self.min_interval_ms)
            .field("authentication", &self.authentication.mode())
            .finish_non_exhaustive()
    }
}
impl Default for Options {
    fn default() -> Self {
        Self {
            id: None,
            protection: crate::source_network::Protection::Direct,
            network: None,
            policy_initialized: Arc::new(AtomicBool::new(false)),
            policy_enabled: Arc::new(AtomicBool::new(true)),
            generation: Arc::new(AtomicU64::new(0)),
            reset_pending: Arc::new(AtomicBool::new(false)),
            enabled: true,
            downloads: true,
            min_interval_ms: 0,
            priority: 25,
            minimum_seeders: None,
            prefer_freeleech: false,
            seed_ratio_milli: None,
            seed_time_secs: None,
            authentication: Authentication::None,
            watch: Watch::default(),
            cross_seed: CrossSeedDiscovery::default(),
            mapping: mapping::Mapping::default(),
            runtime: Arc::new(Mutex::new(Runtime::default())),
        }
    }
}
#[derive(Default)]
struct Runtime {
    session: Option<session::Session>,
    network_generation: Option<String>,
    last_start: Option<Instant>,
    blocked_until: Option<Instant>,
    requests: u64,
    successes: u64,
    failures: u64,
    /// When a request last succeeded, in Unix seconds; 0 before the first.
    last_success_at: u64,
    /// Requests failed since the last success.
    consecutive_failures: u32,
    last_status: Option<u16>,
    last_error: Option<&'static str>,
    last_parse: Option<bool>,
    last_failure: Option<Failure>,
}
impl Runtime {
    /// What remains of a 429 cooldown, if any.
    fn cooldown(&self) -> Option<Duration> {
        self.blocked_until
            .and_then(|at| at.checked_duration_since(Instant::now()))
            .filter(|remaining| !remaining.is_zero())
    }
}
/// The last network failure of a source, in fixed codes and numbers only:
/// the phase that failed, why, when, and how long after the request began
/// against the time it was given.
#[derive(Clone, Copy)]
struct Failure {
    phase: &'static str,
    cause: &'static str,
    after_ms: u64,
    timeout_ms: u64,
    at: u64,
}
impl Failure {
    fn json(self) -> Value {
        let ms = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        let mut v = Value::object();
        v.insert("phase", self.phase);
        v.insert("cause", self.cause);
        v.insert("after_ms", ms(self.after_ms));
        v.insert("timeout_ms", ms(self.timeout_ms));
        v.insert("at", self.at.to_string());
        v
    }
    /// For the log: `: <phase> <cause> after <n> ms of <m> ms`.
    fn describe(self) -> String {
        let (phase, cause) = (self.phase, self.cause);
        let (after, timeout) = (self.after_ms, self.timeout_ms);
        format!(": {phase} {cause} after {after} ms of {timeout} ms")
    }
}
const NETWORK_FAILED: &str = "Indexer: network request failed";
const RESPONSE_REJECTED: &str = "Indexer: response rejected";
const SOURCE_UNAVAILABLE: &str = "Indexer: source unavailable";
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn text(v: &Value, k: &str) -> Result<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("Indexer: invalid {k}"))
}
fn environment(v: &Value, k: &str) -> Result<String> {
    let s = text(v, k)?;
    if s.is_empty() || s.len() > 128 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("Indexer: invalid credential environment name".into());
    }
    Ok(s)
}
fn integer(v: &Value, k: &str, default: u64, max: u64) -> Result<u64> {
    match v.get(k) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| *n <= max)
            .ok_or_else(|| format!("Indexer: invalid {k}")),
    }
}
fn token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn watch(v: &Value) -> Result<Watch> {
    let Some(section) = v.get("watch") else {
        return Ok(Watch::default());
    };
    crate::numbering::only(section, &["enabled", "interval_secs"])?;
    let enabled = match section.get("enabled") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err("Indexer: invalid watch flag".into()),
    };
    let watch = Watch {
        enabled,
        interval_secs: integer(section, "interval_secs", 900, 86_400)?,
    };
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("json");
    if watch.interval_secs < 60 || (watch.enabled && !matches!(kind, "rss" | "torznab" | "json")) {
        return Err("Indexer: watching requires an rss, torznab or json source and an interval of 60 to 86400 seconds".into());
    }
    Ok(watch)
}
fn cross_seed(v: &Value) -> Result<CrossSeedDiscovery> {
    let Some(section) = v.get("cross_seed") else {
        return Ok(CrossSeedDiscovery::default());
    };
    crate::numbering::only(
        section,
        &[
            "enabled",
            "feed",
            "interval_secs",
            "search",
            "search_interval_secs",
            "max_query_chars",
        ],
    )?;
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("json");
    let flag = |key: &str, default: bool| match section.get(key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(format!("Indexer: invalid cross_seed {key} flag")),
    };
    let discovery = CrossSeedDiscovery {
        enabled: flag("enabled", false)?,
        feed: flag("feed", true)?,
        interval_secs: integer(section, "interval_secs", 3_600, 86_400)?,
        search: flag("search", matches!(kind, "torznab" | "json"))?,
        search_interval_secs: match section.get("search_interval_secs") {
            None | Some(Value::Null) => None,
            Some(_) => Some(integer(section, "search_interval_secs", 0, 31_536_000)?),
        },
        max_query_chars: match section.get("max_query_chars") {
            None | Some(Value::Null) => None,
            Some(_) => Some(integer(section, "max_query_chars", 0, 1_000)? as usize),
        },
    };
    if discovery.interval_secs < 60
        || discovery
            .search_interval_secs
            .is_some_and(|secs| secs < 3_600)
    {
        return Err("Indexer: cross_seed interval_secs must be 60 to 86400 and search_interval_secs null or 3600 to 31536000".into());
    }
    if discovery.max_query_chars.is_some_and(|chars| chars < 10) {
        return Err("Indexer: cross_seed max_query_chars must be null or 10 to 1000".into());
    }
    if discovery.enabled
        && (!matches!(kind, "rss" | "torznab" | "json")
            || (discovery.search && kind == "rss")
            || !(discovery.feed || discovery.search))
    {
        return Err("Indexer: cross-seed discovery needs an rss, torznab or json source with feed or search; search needs Torznab or JSON".into());
    }
    Ok(discovery)
}
/// Whether two configured sources are the same one, with the same identity,
/// binding, feed and cross-seed settings: one may take over the other's
/// runtime without anything that depends on them being opened again.
pub(crate) fn same_source(a: &Source, b: &Source) -> bool {
    a.options.identity(a) == b.options.identity(b)
        && a.options.binding(a) == b.options.binding(b)
        && a.options.downloads == b.options.downloads
        && a.options.watch == b.options.watch
        && a.options.cross_seed == b.options.cross_seed
}
impl Options {
    pub(crate) fn seed_policy(
        &self,
        defaults: &crate::torrent::TransferPolicy,
    ) -> Option<crate::torrent::TransferPolicy> {
        if self.seed_ratio_milli.is_none() && self.seed_time_secs.is_none() {
            return None;
        }
        let mut policy = defaults.clone();
        policy.seed_ratio_milli = self.seed_ratio_milli.or(policy.seed_ratio_milli);
        policy.seed_time_secs = self.seed_time_secs.or(policy.seed_time_secs);
        Some(policy)
    }

    /// A source new media may come from: enabled, not paused, and not kept
    /// for seeding and cross-seeding only.
    pub(crate) fn acquires(&self) -> bool {
        self.downloads && self.effective_enabled()
    }
    /// A watched source is opted in, not paused, and downloads from its feed.
    pub(crate) fn watched(&self) -> bool {
        self.watch.enabled && self.acquires()
    }
    /// Keeps what the running `previous`, the same source, holds while it
    /// runs: its policy, session, request pacing and network.
    pub(crate) fn keep_runtime(&mut self, previous: &Self) {
        self.network.clone_from(&previous.network);
        self.protection = previous.protection;
        self.policy_initialized = previous.policy_initialized.clone();
        self.policy_enabled = previous.policy_enabled.clone();
        self.generation = previous.generation.clone();
        self.reset_pending = previous.reset_pending.clone();
        self.runtime = previous.runtime.clone();
    }
    pub(crate) fn from_json(v: &Value, url: &str) -> Result<Self> {
        let enabled = match v.get("enabled") {
            None => true,
            Some(Value::Bool(b)) => *b,
            _ => return Err("Indexer: invalid enabled flag".into()),
        };
        // Off keeps the source for seeding and cross-seeding only. With
        // cross-seed discovery off too it only keeps seeding: a warning at
        // start says so, as such a setting harms nothing.
        let downloads = match v.get("downloads") {
            None => true,
            Some(Value::Bool(b)) => *b,
            _ => return Err("Indexer: invalid downloads flag".into()),
        };
        let id = match v.get("id") {
            None => None,
            Some(Value::String(s)) if crate::requesters::valid_id(s) => Some(s.clone()),
            _ => return Err("Indexer: invalid stable source ID".into()),
        };
        let nullable = |field: &str, max| -> Result<Option<u64>> {
            match v.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(_) => integer(v, field, 0, max).map(Some),
            }
        };
        // Share downloads' validation, including the positive seeding bounds.
        let seed_policy = crate::torrent::TransferPolicy {
            seed_ratio_milli: nullable("seed_ratio_milli", 1_000_000)?.map(|n| n as u32),
            seed_time_secs: nullable("seed_time_secs", 315_360_000)?,
            ..Default::default()
        };
        seed_policy.validate()?;
        let priority = integer(v, "priority", 25, 50)? as u32;
        if priority == 0 {
            return Err("Indexer: priority must be between 1 and 50".into());
        }
        let mut options = Self {
            priority,
            minimum_seeders: nullable("minimum_seeders", 1_000_000)?,
            prefer_freeleech: match v.get("prefer_freeleech") {
                None => false,
                Some(v) => v
                    .as_bool()
                    .ok_or("Indexer: invalid prefer_freeleech flag")?,
            },
            seed_ratio_milli: seed_policy.seed_ratio_milli,
            seed_time_secs: seed_policy.seed_time_secs,
            id,
            protection: crate::source_network::Protection::from_json(v)?,
            enabled,
            downloads,
            min_interval_ms: integer(v, "min_interval_ms", 0, 60_000)?,
            watch: watch(v)?,
            cross_seed: cross_seed(v)?,
            mapping: mapping::Mapping::from_json(v)?,
            ..Self::default()
        };
        if let Some(auth) = v.get("authentication") {
            let method = text(auth, "method")?;
            options.authentication = match method.as_str() {
                "none" => {
                    crate::numbering::only(auth, &["method"])?;
                    Authentication::None
                }
                "bearer" => {
                    crate::numbering::only(auth, &["method", "token_env"])?;
                    Authentication::Bearer {
                        token_env: environment(auth, "token_env")?,
                    }
                }
                "basic" => {
                    crate::numbering::only(auth, &["method", "username_env", "password_env"])?;
                    Authentication::Basic {
                        username_env: environment(auth, "username_env")?,
                        password_env: environment(auth, "password_env")?,
                    }
                }
                "form" => {
                    crate::numbering::only(
                        auth,
                        &[
                            "method",
                            "login_url",
                            "username_env",
                            "password_env",
                            "username_field",
                            "password_field",
                            "cookie_name",
                            "max_age_secs",
                        ],
                    )?;
                    let login_url = text(auth, "login_url")?;
                    let endpoint = net::parse_url(url)?;
                    let login = net::parse_url(&login_url)?;
                    if login.origin() != endpoint.origin() || login_url.contains(['?', '#']) {
                        return Err("Indexer: login endpoint must share the source origin without queries or fragments".into());
                    }
                    let form = Form {
                        login_url,
                        username_env: environment(auth, "username_env")?,
                        password_env: environment(auth, "password_env")?,
                        username_field: text(auth, "username_field")?,
                        password_field: text(auth, "password_field")?,
                        cookie_name: text(auth, "cookie_name")?,
                        max_age_secs: integer(auth, "max_age_secs", 1800, 3600)?,
                    };
                    if form.max_age_secs == 0
                        || !token(&form.cookie_name)
                        || !token(&form.username_field)
                        || !token(&form.password_field)
                        || form.username_field == form.password_field
                    {
                        return Err("Indexer: invalid form or cookie settings".into());
                    }
                    Authentication::Form(form)
                }
                _ => return Err("Indexer: unsupported authentication method".into()),
            };
        }
        if !matches!(options.authentication, Authentication::None) {
            let u = net::parse_url(url)?;
            if u.scheme != "https"
                && !u
                    .host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            {
                return Err("Indexer: authentication requires HTTPS or literal loopback".into());
            }
        }
        Ok(options)
    }
}
fn remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "Indexer: request budget expired".into())
}
fn secret(name: &str) -> Result<String> {
    let s = crate::config::lookup(name).ok_or("Indexer: authentication unavailable")?;
    if s.is_empty() || s.len() > 4096 || s.chars().any(char::is_control) {
        return Err("Indexer: authentication unavailable".into());
    }
    Ok(s)
}
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for b in bytes.chunks(3) {
        let n = (u32::from(b[0]) << 16)
            | (u32::from(*b.get(1).unwrap_or(&0)) << 8)
            | u32::from(*b.get(2).unwrap_or(&0));
        out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
        out.push(if b.len() > 1 {
            ALPHABET[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if b.len() > 2 {
            ALPHABET[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
/// What a request to an indexer accepts. Each list ends with a fallback: a
/// site that serves a file under another media type then answers instead of
/// refusing the request with HTTP 406. The body's own parser stays the check.
pub(crate) const ACCEPT_FEED: &str =
    "application/rss+xml, application/xml, text/xml;q=0.9, */*;q=0.8";
pub(crate) const ACCEPT_JSON: &str = "application/json, */*;q=0.8";
/// A `.torrent` link: it must still parse as bencoded metainfo.
pub(crate) const ACCEPT_METAINFO: &str =
    "application/x-bittorrent, application/octet-stream;q=0.9, */*;q=0.8";
/// Where a request may go and what it may carry.
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    /// An address built from the source URL: its origin only.
    Source,
    /// A download link the source published: any origin. The source's
    /// credentials still go to its own origin only.
    Link,
}

/// One request to the source's own origin, with its credentials.
pub(crate) fn fetch(
    source: &Source,
    url: &str,
    accept: &str,
    deadline: Instant,
) -> Result<Response> {
    fetch_scoped(
        source,
        url,
        accept,
        deadline,
        Scope::Source,
        &mut Outcome::default(),
    )
}

/// One download from a link the source published. A link on another origin,
/// such as another host of the same site, is fetched without the source's
/// authentication headers or cookies: such links carry their own key. Its
/// error also gives the status an answer refused the download with, if one
/// did, but a 429: cross-seed asks a link that answered 403 again later.
pub(crate) fn fetch_link(
    source: &Source,
    url: &str,
    accept: &str,
    deadline: Instant,
) -> std::result::Result<Response, (String, Option<u16>)> {
    let mut outcome = Outcome::default();
    fetch_scoped(source, url, accept, deadline, Scope::Link, &mut outcome)
        .map_err(|error| (error, outcome.refused))
}

/// [`fetch`], which waits for its turn: while another request holds the
/// source or its minimum interval runs, for that interval and
/// [`REQUEST_LINK_TIMEOUT`] more, or until `stopped`. It leaves at least
/// [`REQUEST_LINK_TIMEOUT`] of `deadline` to what follows.
pub(crate) fn fetch_in_turn(
    source: &Source,
    url: &str,
    accept: &str,
    deadline: Instant,
    stopped: &AtomicBool,
) -> Result<Response> {
    let patience = deadline
        .checked_sub(REQUEST_LINK_TIMEOUT)
        .map_or_else(Instant::now, |end| end.min(turn_patience(source)));
    in_turn(stopped, patience, &mut Outcome::default(), |outcome| {
        fetch_scoped(source, url, accept, deadline, Scope::Source, outcome)
    })
}

/// How long the download of a request's `.torrent` link may take once its
/// source takes it: as long as the torrent client gave such a link.
const REQUEST_LINK_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a request waiting for a busy source waits before it asks again.
const TURN_STEP: Duration = Duration::from_millis(25);
/// How long a request sleeps at a time while a minimum interval runs.
const PACE_STEP: Duration = Duration::from_millis(250);

/// How long a request waits for its turn at `source` by default.
fn turn_patience(source: &Source) -> Instant {
    Instant::now() + Duration::from_millis(source.options.min_interval_ms) + REQUEST_LINK_TIMEOUT
}

/// Sends a request again until the source takes it, up to `patience` or
/// until `stopped`. A 429 cooldown is never waited out.
fn in_turn(
    stopped: &AtomicBool,
    patience: Instant,
    outcome: &mut Outcome,
    send: impl Fn(&mut Outcome) -> Result<Response>,
) -> Result<Response> {
    loop {
        *outcome = Outcome::default();
        let error = match send(outcome) {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        match outcome.turn_in {
            Some(wait) if !stopped.load(Ordering::Acquire) && Instant::now() + wait < patience => {
                std::thread::sleep(wait.min(PACE_STEP));
            }
            _ => return Err(error),
        }
    }
}

/// Downloads the `.torrent` link of a request's release from the source that
/// published it, as [`fetch_link`] does: on the source's network, with its
/// session, pacing and health, as cross-seed does. While another request
/// holds the source or its minimum interval runs, it waits for its turn, up
/// to that interval and [`REQUEST_LINK_TIMEOUT`] more, or until `stopped`;
/// never through a 429 cooldown. The download then has
/// [`REQUEST_LINK_TIMEOUT`] at most. All of it ends by `deadline`, if any.
/// An answer that refused it with a status other than 429 makes a
/// [`crate::torrent::METADATA_REJECTED`] error.
pub(crate) fn request_metainfo(
    source: &Source,
    url: &str,
    deadline: Option<Instant>,
    stopped: &AtomicBool,
) -> Result<Vec<u8>> {
    let by = |end: Instant| deadline.map_or(end, |deadline| end.min(deadline));
    let mut outcome = Outcome::default();
    let patience = by(turn_patience(source));
    in_turn(stopped, patience, &mut outcome, |outcome| {
        let end = by(Instant::now() + REQUEST_LINK_TIMEOUT);
        fetch_scoped(source, url, ACCEPT_METAINFO, end, Scope::Link, outcome)
    })
    .map(|response| response.body)
    .map_err(|error| {
        let Some(status) = outcome.refused else {
            return error;
        };
        let error = format!("{} (HTTP {status})", crate::torrent::METADATA_REJECTED);
        // The job's retries read the status back from it.
        debug_assert_eq!(crate::torrent::rejected_status(&error), Some(status));
        error
    })
}

const AUTHENTICATION_REJECTED: &str = "Indexer: authentication rejected";

/// What a request learned besides its result.
#[derive(Default)]
struct Outcome {
    /// The status an answer refused it with, but a 429.
    refused: Option<u16>,
    /// When the source could take it instead: it was not sent, as another
    /// request held the source or its minimum interval ran.
    turn_in: Option<Duration>,
}

fn fetch_scoped(
    source: &Source,
    url: &str,
    accept: &str,
    deadline: Instant,
    scope: Scope,
    outcome: &mut Outcome,
) -> Result<Response> {
    source
        .options
        .protection
        .check(source.options.network.as_ref())?;
    let runtime = &source.options.runtime;
    let Ok(mut state) = runtime.try_lock() else {
        outcome.turn_in = Some(TURN_STEP);
        return Err("Indexer: source is busy".into());
    };
    let network_generation =
        if source.options.protection == crate::source_network::Protection::Protected {
            source
                .options
                .network
                .as_ref()
                .ok_or("Source: protected network unavailable")?
                .generation()?
        } else {
            None
        };
    if state.network_generation != network_generation {
        state.session = None;
        state.network_generation = network_generation;
    }
    let generation = source.options.generation.load(Ordering::Acquire);
    if !source.options.effective_enabled() {
        state.last_error = Some("disabled");
        return Err("Indexer: source is disabled".into());
    }
    let now = Instant::now();
    let paced = state
        .last_start
        .map(|at| {
            (at + Duration::from_millis(source.options.min_interval_ms))
                .saturating_duration_since(now)
        })
        .filter(|wait| !wait.is_zero());
    let cooling = state.blocked_until.is_some_and(|at| at > now);
    if cooling || paced.is_some() {
        state.last_error = Some("rate_limited");
        // A cooldown is not waited out: only the minimum interval.
        outcome.turn_in = paced.filter(|_| !cooling);
        return Err("Indexer: source rate limit reached".into());
    }
    state.last_start = Some(now);
    state.requests = state.requests.saturating_add(1);
    if source.options.reset_pending.swap(false, Ordering::AcqRel) {
        state.session = None;
    }
    let mut result = if generation == source.options.generation.load(Ordering::Acquire) {
        fetch_before(source, url, accept, deadline, scope, &mut state)
    } else {
        Err("Indexer: source policy changed during the request".into())
    };
    if generation != source.options.generation.load(Ordering::Acquire) {
        state.session = None;
        state.last_error = Some("policy_changed");
        result = Err("Indexer: source policy changed during the request".into());
    }
    let publication = source
        .options
        .protection
        .publication(source.options.network.as_ref());
    if publication.is_err() {
        state.session = None;
        state.last_error = Some("protection_unavailable");
        result = Err("Indexer: protected network unavailable".into());
    }
    match &result {
        Ok(_) => {
            state.successes = state.successes.saturating_add(1);
            state.last_success_at = crate::store::now();
            state.consecutive_failures = 0;
            state.last_error = None;
        }
        Err(error) => {
            state.failures = state.failures.saturating_add(1);
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            if state.last_error.is_none() {
                state.last_error = Some("request_failed");
            }
            let line = failure_line(error, &source.name, scope, &state);
            crate::warn!("{line}");
            outcome.refused = refusal(error, &state);
        }
    }
    result
}
/// The status an answer refused a request with, read while no other request
/// can have replaced it. None for a 429, whose cooldown says more, nor for a
/// request that failed otherwise, even after an answer.
fn refusal(error: &str, state: &Runtime) -> Option<u16> {
    [
        RESPONSE_REJECTED,
        SOURCE_UNAVAILABLE,
        AUTHENTICATION_REJECTED,
    ]
    .contains(&error)
    .then_some(state.last_status)
    .flatten()
}
/// The log line of a failed request: which request it was and, in codes and
/// numbers only, where a network failure failed or the status a response was
/// rejected for.
fn failure_line(error: &str, name: &str, scope: Scope, state: &Runtime) -> String {
    let request = match scope {
        Scope::Source => "",
        Scope::Link => ", download link",
    };
    let detail = match (state.last_failure, state.last_status) {
        (Some(failure), _) if error == NETWORK_FAILED => failure.describe(),
        (_, Some(status)) if error == RESPONSE_REJECTED || error == SOURCE_UNAVAILABLE => {
            format!(": HTTP {status}")
        }
        _ => String::new(),
    };
    format!("{error} ({name}{request}){detail}")
}
fn source_client(source: &Source) -> Result<HttpClient> {
    source
        .options
        .protection
        .check(source.options.network.as_ref())?;
    Ok(
        if source.options.protection == crate::source_network::Protection::Protected {
            source
                .options
                .network
                .as_ref()
                .ok_or("Source: protected network unavailable")?
                .http()
        } else {
            crate::source_network::direct::http()
        },
    )
}
/// How the refusal of a download link to plain HTTP starts.
pub(crate) const LINK_REFUSED: &str = "Indexer: download link";

/// A host as an error may name it: never a path, a query or user information.
fn host_name(url: &net::Url) -> String {
    let default = if url.scheme == "https" { 443 } else { 80 };
    if url.port == default {
        url.host.clone()
    } else {
        format!("{} port {}", url.host, url.port)
    }
}

/// Whether a request to `target` may go out, and the refusal when it may not.
/// Credentials go only to the exact origin of the source: not to a parent or
/// sibling host either, since telling a site's hosts from a shared domain's
/// would need the public suffix list. Browsers drop credentials the same way
/// when a request leaves its origin.
fn reachable(home: &net::Url, target: &net::Url, scope: Scope) -> Result<()> {
    if target.origin() == home.origin() {
        return Ok(());
    }
    let (from, to) = (host_name(home), host_name(target));
    if scope == Scope::Source {
        let moved = if from == to {
            format!("Indexer: request scheme changed on {to}")
        } else {
            format!("Indexer: request origin changed from {from} to {to}")
        };
        return Err(moved);
    }
    // A link may carry its own key: it never leaves HTTPS for plain HTTP.
    if home.scheme == "https" && target.scheme != "https" {
        return Err(format!(
            "{LINK_REFUSED} on {to} uses HTTP while {from} uses HTTPS"
        ));
    }
    Ok(())
}

fn fetch_before(
    source: &Source,
    url: &str,
    accept: &str,
    deadline: Instant,
    scope: Scope,
    state: &mut Runtime,
) -> Result<Response> {
    state.last_error = None;
    // The status of this request only: none when it gets no answer.
    state.last_status = None;
    let home = net::parse_url(&source.url)?;
    let target = net::parse_url(url)?;
    if let Err(error) = reachable(&home, &target, scope) {
        state.last_error = Some("origin_rejected");
        return Err(error);
    }
    // Elsewhere, no credential: the request goes out as an anonymous one.
    let own = target.origin() == home.origin();
    for attempt in 0..2 {
        let mut headers = vec![("Accept".into(), accept.into())];
        match &source.options.authentication {
            _ if !own => {}
            Authentication::None => {}
            Authentication::Bearer { token_env } => {
                let value = secret(token_env)?;
                let core = value.trim_end_matches('=');
                if core.is_empty()
                    || !core.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
                    })
                {
                    return Err("Indexer: authentication unavailable".into());
                }
                headers.push(("Authorization".into(), format!("Bearer {value}")));
            }
            Authentication::Basic {
                username_env,
                password_env,
            } => {
                let user = secret(username_env)?;
                if user.contains(':') {
                    return Err("Indexer: authentication unavailable".into());
                }
                headers.push((
                    "Authorization".into(),
                    format!(
                        "Basic {}",
                        base64(format!("{user}:{}", secret(password_env)?).as_bytes())
                    ),
                ));
            }
            Authentication::Form(form) => {
                if state
                    .session
                    .as_ref()
                    .is_none_or(|s| s.expires <= Instant::now())
                {
                    state.session = None;
                    state.session = Some(session::login(
                        form,
                        &source.url,
                        deadline,
                        source_client(source)?,
                    )?);
                }
                // The cookie goes only where its path allows: a link outside
                // it, such as a download with its own key, is asked without.
                if let Ok(cookie) = state
                    .session
                    .as_ref()
                    .ok_or("Indexer: missing session")?
                    .header(url)
                {
                    headers.push(("Cookie".into(), cookie));
                }
            }
        }
        let timeout = remaining(deadline)?.min(Duration::from_secs(20));
        let started = Instant::now();
        let client = source_client(source)?
            .with_timeout(timeout)
            .with_max_body(8 * 1024 * 1024);
        // A link on another host is an ordinary download, sent without the
        // source's credentials: like any client, it follows that host's
        // redirects, still on the source's network and never from HTTPS to
        // plain HTTP. On the source's own origin a request stays on its
        // endpoint: a redirect there, such as to a login page, is refused.
        let client = if scope == Scope::Link && !own {
            client
        } else {
            client.without_redirects()
        };
        let response = client.request("GET", url, &headers, &[]).map_err(|error| {
            crate::debug!("Indexer request failed ({}): {error}", source.name);
            let (phase, cause) = net::failure_codes(&error);
            state.last_failure = Some(Failure {
                phase,
                cause,
                after_ms: millis(started.elapsed()),
                timeout_ms: millis(timeout),
                at: crate::store::now(),
            });
            NETWORK_FAILED
        })?;
        remaining(deadline)?;
        state.last_status = Some(response.status);
        // A link elsewhere was sent without credentials: its 401 says
        // nothing about the source's, so it is a plain rejection below.
        if response.status == 401
            && own
            && attempt == 0
            && matches!(source.options.authentication, Authentication::Form(_))
        {
            state.session = None;
            continue;
        }
        if response.status == 401 && own {
            state.session = None;
            state.last_error = Some("authentication_rejected");
            return Err(AUTHENTICATION_REJECTED.into());
        }
        if response.status == 429 {
            let seconds = response
                .headers
                .get("retry-after")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(60)
                .clamp(1, 3600);
            state.blocked_until = Some(Instant::now() + Duration::from_secs(seconds));
            state.last_error = Some("rate_limited");
            return Err("Indexer: source rate limit reached".into());
        }
        // A timeout or server error passes: the same request may work later.
        if response.status == 408 || (500..600).contains(&response.status) {
            state.last_error = Some("source_unavailable");
            return Err(SOURCE_UNAVAILABLE.into());
        }
        if !(200..300).contains(&response.status) {
            state.last_error = Some("response_rejected");
            return Err(RESPONSE_REJECTED.into());
        }
        return Ok(response);
    }
    Err(AUTHENTICATION_REJECTED.into())
}
/// Whether the indexer with this stable ID may start downloads. An unknown
/// ID may not.
pub(crate) fn downloads_from(sources: &[Source], id: &str) -> bool {
    sources
        .iter()
        .any(|source| source.options.id.as_deref() == Some(id) && source.options.downloads)
}
/// Remaining 429 cooldown of a source, if any. A busy source reports none.
pub(crate) fn cooldown(source: &Source) -> Option<Duration> {
    source.options.runtime.try_lock().ok()?.cooldown()
}
pub(crate) fn parsed(source: &Source, ok: bool) {
    if let Ok(mut s) = source.options.runtime.try_lock() {
        s.last_parse = Some(ok);
        if !ok {
            s.last_error = Some("parse_rejected")
        }
    }
}
pub fn report(sources: &[Source]) -> Value {
    let mut v = Value::object();
    v.insert(
        "sources",
        Value::Array(
            sources
                .iter()
                .map(|source| {
                    let mut v = Value::object();
                    v.insert("name", crate::integrations::report_text(&source.name, 128));
                    v.insert("kind", source.kind.clone());
                    v.insert("protection", source.options.protection.name());
                    v.insert(
                        "protection_ready",
                        source
                            .options
                            .protection
                            .check(source.options.network.as_ref())
                            .is_ok(),
                    );
                    v.insert("enabled", source.options.effective_enabled());
                    v.insert("downloads", source.options.downloads);
                    v.insert("id", source.options.identity(source));
                    v.insert("authentication", source.options.authentication.mode());
                    v.insert("min_interval_ms", source.options.min_interval_ms as u32);
                    if let Ok(s) = source.options.runtime.try_lock() {
                        v.insert("busy", false);
                        v.insert("requests", s.requests.to_string());
                        v.insert("successes", s.successes.to_string());
                        v.insert("failures", s.failures.to_string());
                        v.insert(
                            "last_success_at",
                            match s.last_success_at {
                                0 => Value::Null,
                                at => at.to_string().into(),
                            },
                        );
                        v.insert("consecutive_failures", s.consecutive_failures);
                        v.insert(
                            "cooldown_secs",
                            s.cooldown().map_or(Value::Null, |wait| {
                                let secs = wait.as_millis().div_ceil(1000);
                                u32::try_from(secs).unwrap_or(u32::MAX).into()
                            }),
                        );
                        v.insert(
                            "last_status",
                            s.last_status.map_or(Value::Null, |n| u32::from(n).into()),
                        );
                        v.insert("last_error", s.last_error.map_or(Value::Null, Value::from));
                        v.insert("last_parse", s.last_parse.map_or(Value::Null, Value::from));
                        v.insert(
                            "last_failure",
                            s.last_failure.map_or(Value::Null, Failure::json),
                        );
                        v.insert(
                            "session_active",
                            !source.options.reset_pending.load(Ordering::Acquire)
                                && s.session
                                    .as_ref()
                                    .is_some_and(|s| s.expires > Instant::now()),
                        );
                    } else {
                        v.insert("busy", true);
                    }
                    v
                })
                .collect(),
        ),
    );
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(fields: &str) -> Result<Options> {
        let text = format!(r#"{{"kind":"torznab","url":"http://127.0.0.1/api"{fields}}}"#);
        let value = crate::json::parse(&text).unwrap();
        Options::from_json(&value, "http://127.0.0.1/api")
    }

    #[test]
    fn downloads_are_on_by_default_and_off_keeps_the_source_for_cross_seeding() {
        let default = options("").unwrap();
        assert!(default.downloads && default.acquires());
        assert!(options(r#","downloads":true"#).unwrap().downloads);
        let off =
            options(r#","downloads":false,"watch":{"enabled":true},"cross_seed":{"enabled":true}"#)
                .unwrap();
        // Never asked for anything new, its feed included; still enabled,
        // so cross-seed discovery reads and searches it.
        assert!(!off.downloads && !off.acquires() && !off.watched());
        assert!(off.effective_enabled() && off.cross_seed.enabled);
        // Useless without cross-seed discovery, but harmless: accepted.
        assert!(!options(r#","downloads":false"#).unwrap().downloads);
        for bad in [
            r#","downloads":"no""#,
            r#","downloads":0"#,
            r#","downloads":null"#,
        ] {
            assert!(options(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_status_of_each_indexer_says_whether_it_downloads() {
        let source = |id: &str, downloads: bool| Source {
            options: Options {
                id: Some(id.into()),
                downloads,
                ..Options::default()
            },
            name: id.into(),
            kind: "torznab".into(),
            url: "http://127.0.0.1:1/api".into(),
            api_key_env: "MYNOU_ABSENT_SEEDING_STATUS_KEY".into(),
        };
        let sources = [source("seeding", false), source("downloading", true)];
        let status = report(&sources);
        let rows = status.get("sources").and_then(Value::as_array).unwrap();
        let downloads: Vec<_> = rows
            .iter()
            .map(|row| row.get("downloads").and_then(Value::as_bool))
            .collect();
        assert_eq!(downloads, [Some(false), Some(true)]);
        for row in rows {
            assert_eq!(row.get("enabled"), Some(&Value::Bool(true)));
        }
        assert!(!downloads_from(&sources, "seeding"));
        assert!(downloads_from(&sources, "downloading"));
        assert!(!downloads_from(&sources, "unknown"));
    }

    #[test]
    fn a_failure_line_names_the_request_and_why_in_codes_only() {
        let mut state = Runtime {
            last_status: Some(404),
            ..Runtime::default()
        };
        assert_eq!(
            failure_line(RESPONSE_REJECTED, "fixture", Scope::Link, &state),
            "Indexer: response rejected (fixture, download link): HTTP 404"
        );
        assert_eq!(
            failure_line(RESPONSE_REJECTED, "fixture", Scope::Source, &state),
            "Indexer: response rejected (fixture): HTTP 404"
        );
        // A timeout and each server error share one refusal: the line tells
        // them apart.
        state.last_status = Some(503);
        assert_eq!(
            failure_line(SOURCE_UNAVAILABLE, "fixture", Scope::Link, &state),
            "Indexer: source unavailable (fixture, download link): HTTP 503"
        );
        state.last_status = None;
        state.last_failure = Some(Failure {
            phase: "headers",
            cause: "redirect_refused",
            after_ms: 152,
            timeout_ms: 20_000,
            at: 0,
        });
        assert_eq!(
            failure_line(NETWORK_FAILED, "fixture", Scope::Link, &state),
            "Indexer: network request failed (fixture, download link): \
             headers redirect_refused after 152 ms of 20000 ms"
        );
        // Another refusal has no detail: an earlier failure is not its own.
        assert_eq!(
            failure_line("Indexer: source is busy", "fixture", Scope::Source, &state),
            "Indexer: source is busy (fixture)"
        );
    }

    /// A loopback site that answers each connection with the next of
    /// `replies`, and keeps the request heads it got.
    fn site(replies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = heads.clone();
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                seen.lock().unwrap().push(head);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (url, heads)
    }

    fn answer(status: u16, headers: &str, body: &str) -> String {
        let length = body.len();
        format!(
            "HTTP/1.1 {status} Fixture\r\n{headers}Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        )
    }

    fn tracker(url: &str, min_interval_ms: u64) -> Source {
        Source {
            options: Options {
                min_interval_ms,
                ..Options::default()
            },
            name: "fixture".into(),
            kind: "torznab".into(),
            url: format!("{url}/api"),
            api_key_env: "MYNOU_ABSENT_REQUEST_LINK_KEY".into(),
        }
    }

    /// The source's row of the indexer status.
    fn health(source: &Source) -> Value {
        let status = report(std::slice::from_ref(source));
        status.get("sources").and_then(Value::as_array).unwrap()[0].clone()
    }

    fn counted(row: &Value, field: &str) -> Option<String> {
        row.get(field).and_then(Value::as_str).map(str::to_owned)
    }

    #[test]
    fn a_requests_link_refused_with_a_status_fails_in_its_source_health_with_that_status() {
        let never = AtomicBool::new(false);
        for (status, code) in [
            (403, "response_rejected"),
            (404, "response_rejected"),
            (503, "source_unavailable"),
        ] {
            let (url, heads) = site(vec![answer(status, "", "<html>denied</html>")]);
            let source = tracker(&url, 0);
            let link = format!("{url}/download/7?passkey=fixture-passkey");
            let error = request_metainfo(&source, &link, None, &never).unwrap_err();
            // The status only: neither the link, with its key, nor the body.
            assert_eq!(
                error,
                format!("Metadata download was rejected (HTTP {status})")
            );
            assert_eq!(crate::torrent::rejected_status(&error), Some(status));
            let row = health(&source);
            assert_eq!(counted(&row, "requests").as_deref(), Some("1"));
            assert_eq!(counted(&row, "successes").as_deref(), Some("0"));
            assert_eq!(counted(&row, "failures").as_deref(), Some("1"));
            assert_eq!(
                row.get("consecutive_failures").and_then(Value::as_u64),
                Some(1)
            );
            assert_eq!(
                row.get("last_status").and_then(Value::as_u64),
                Some(u64::from(status))
            );
            assert_eq!(row.get("last_error").and_then(Value::as_str), Some(code));
            // Asked as cross-seed asks: for metainfo, on the link itself.
            let head = heads.lock().unwrap()[0].to_ascii_lowercase();
            assert!(head.starts_with("get /download/7?passkey=fixture-passkey http/1.1\r\n"));
            assert!(head.contains("\r\naccept: application/x-bittorrent"));
        }
        // No answer at all keeps the network failure's own error.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let source = tracker(&url, 0);
        let error =
            request_metainfo(&source, &format!("{url}/download/7"), None, &never).unwrap_err();
        assert_eq!(error, NETWORK_FAILED);
        assert_eq!(crate::torrent::rejected_status(&error), None);
        let row = health(&source);
        assert_eq!(counted(&row, "failures").as_deref(), Some("1"));
        assert_eq!(row.get("last_status"), Some(&Value::Null));
        assert_ne!(row.get("last_failure"), Some(&Value::Null));
    }

    #[test]
    fn a_429_on_a_requests_link_sets_the_cooldown_it_does_not_wait_out() {
        let (url, heads) = site(vec![answer(429, "Retry-After: 120\r\n", "")]);
        let source = tracker(&url, 0);
        let link = format!("{url}/download/7");
        let never = AtomicBool::new(false);
        let error = request_metainfo(&source, &link, None, &never).unwrap_err();
        assert_eq!(error, "Indexer: source rate limit reached");
        assert_eq!(crate::torrent::rejected_status(&error), None);
        let wait = cooldown(&source).unwrap();
        assert!(
            wait > Duration::from_secs(110) && wait <= Duration::from_secs(120),
            "{wait:?}"
        );
        let row = health(&source);
        assert_eq!(counted(&row, "failures").as_deref(), Some("1"));
        assert_eq!(row.get("last_status").and_then(Value::as_u64), Some(429));
        assert_eq!(
            row.get("last_error").and_then(Value::as_str),
            Some("rate_limited")
        );
        assert_eq!(row.get("cooldown_secs").and_then(Value::as_u64), Some(120));
        // Asked again, it is refused at once, without a request.
        let started = Instant::now();
        let again = request_metainfo(&source, &link, None, &never).unwrap_err();
        assert_eq!(again, "Indexer: source rate limit reached");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(heads.lock().unwrap().len(), 1);
        assert_eq!(counted(&health(&source), "requests").as_deref(), Some("1"));
    }

    #[test]
    fn a_requests_link_waits_its_turn_on_a_paced_or_busy_source() {
        // Not parsed here: the torrent client reads it.
        let body = "d4:infoe";
        let (url, heads) = site(vec![answer(200, "", body); 3]);
        let link = format!("{url}/download/7");
        let never = AtomicBool::new(false);
        let paced = tracker(&url, 400);
        let started = Instant::now();
        assert_eq!(
            request_metainfo(&paced, &link, None, &never).unwrap(),
            body.as_bytes()
        );
        // Another request is refused within the minimum interval...
        let soon = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            fetch_link(&paced, &link, ACCEPT_METAINFO, soon).unwrap_err(),
            ("Indexer: source rate limit reached".to_owned(), None)
        );
        // ...while a request's link waits for it to pass, unless Mynou stops.
        let stopping = AtomicBool::new(true);
        assert_eq!(
            request_metainfo(&paced, &link, None, &stopping).unwrap_err(),
            "Indexer: source rate limit reached"
        );
        assert_eq!(
            request_metainfo(&paced, &link, None, &never).unwrap(),
            body.as_bytes()
        );
        assert!(started.elapsed() >= Duration::from_millis(400));
        let row = health(&paced);
        assert_eq!(counted(&row, "requests").as_deref(), Some("2"));
        assert_eq!(counted(&row, "successes").as_deref(), Some("2"));
        assert_eq!(counted(&row, "failures").as_deref(), Some("0"));
        // Another request holds the source a moment: the link waits for it.
        let busy = tracker(&url, 0);
        let held = busy.options.runtime.lock().unwrap();
        assert_eq!(
            fetch_link(&busy, &link, ACCEPT_METAINFO, soon).unwrap_err(),
            ("Indexer: source is busy".to_owned(), None)
        );
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| request_metainfo(&busy, &link, None, &never));
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
            assert_eq!(waiting.join().unwrap().unwrap(), body.as_bytes());
        });
        assert_eq!(heads.lock().unwrap().len(), 3);
    }

    #[test]
    fn only_an_answer_that_refused_a_request_gives_its_status() {
        let answered = |status| Runtime {
            last_status: Some(status),
            ..Runtime::default()
        };
        assert_eq!(refusal(RESPONSE_REJECTED, &answered(404)), Some(404));
        assert_eq!(refusal(SOURCE_UNAVAILABLE, &answered(502)), Some(502));
        assert_eq!(refusal(AUTHENTICATION_REJECTED, &answered(401)), Some(401));
        // A cooldown says more than its status; a request that failed
        // otherwise was not refused by the answer it got.
        let limited = "Indexer: source rate limit reached";
        assert_eq!(refusal(limited, &answered(429)), None);
        let changed = "Indexer: source policy changed during the request";
        assert_eq!(refusal(changed, &answered(404)), None);
        assert_eq!(refusal(NETWORK_FAILED, &Runtime::default()), None);
    }
}
