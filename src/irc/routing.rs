//! Hash-pinned candidates attach only to existing, admitted canonical work.
use super::{AnnouncementStore, Record, hash, only, text, valid_id};
use crate::{
    Result,
    config::Config,
    engine::{Engine, lock},
    json::Value,
    numbering::{EpisodeNumber, SourceNumber},
    selection::tokens,
    store::{self, Job, RecordedRelease, Store},
    torrent::TorrentMetadata,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::Path,
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Immutable acquisition provenance; its private magnet is never a public report.
#[derive(Clone, Debug, PartialEq)]
pub struct Origin {
    pub announcement_id: String,
    pub job_id: String,
    pub source_id: String,
    pub binding: String,
    pub rule_id: String,
    pub fingerprint: String,
    pub media_key: String,
    pub torrent_id: String,
    pub torrent_aliases: Vec<String>,
    pub magnet: String,
    pub file: String,
    pub file_length: u64,
    pub release: RecordedRelease,
}

fn torrent_hash(s: &str) -> bool {
    [40, 64].contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !s.bytes().all(|b| b == b'0')
        && !(s.len() == 64 && s[..40].bytes().all(|b| b == b'0'))
}
fn job_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn xt(id: &str) -> String {
    format!(
        "urn:{}{id}",
        if id.len() == 40 { "btih:" } else { "btmh:1220" }
    )
}

/// Parse the restricted magnet without DNS, metadata traffic, or permissive extras.
pub(crate) fn validate_magnet(s: &str, expected: &str) -> Result<()> {
    if !torrent_hash(expected)
        || s.len() > 8192
        || !s.is_ascii()
        || s.bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err("IRC: invalid pinned magnet".into());
    }
    let query = s
        .strip_prefix("magnet:?")
        .ok_or("IRC: acquisition requires a pinned magnet")?;
    let mut identity = false;
    let mut trackers = BTreeSet::new();
    let mut peers = BTreeSet::new();
    for part in query.split('&') {
        let (key, encoded) = part
            .split_once('=')
            .ok_or("IRC: invalid magnet parameter")?;
        let value =
            crate::torrent::url_decode(encoded).map_err(|_| "IRC: invalid magnet escape")?;
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err("IRC: invalid magnet parameter value".into());
        }
        match key {
            "xt" if !identity && value == xt(expected) => identity = true,
            "tr" => {
                if !["https://", "http://", "udp://"]
                    .iter()
                    .any(|p| value.starts_with(p))
                {
                    return Err("IRC: invalid configured tracker scheme".into());
                }
                let parsed = if let Some(rest) = value.strip_prefix("udp://") {
                    crate::net::parse_url(&format!("https://{rest}"))
                } else {
                    crate::net::parse_url(&value)
                }
                .map_err(|_| "IRC: invalid configured tracker")?;
                if value.starts_with("http://")
                    && !parsed
                        .host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
                {
                    return Err("IRC: plaintext HTTP trackers require literal loopback".into());
                }
                if trackers.len() == 4 || !trackers.insert(value) {
                    return Err("IRC: too many or duplicate configured trackers".into());
                }
            }
            "x.pe" => {
                let address = value
                    .parse::<SocketAddr>()
                    .map_err(|_| "IRC: peers require literal IP addresses")?;
                if address.port() == 0
                    || address.ip().is_unspecified()
                    || address.ip().is_multicast()
                    || peers.len() == 8
                    || !peers.insert(address)
                {
                    return Err("IRC: invalid, duplicate or excessive configured peers".into());
                }
            }
            _ => return Err("IRC: unsupported or duplicate magnet parameter".into()),
        }
    }
    if !identity || (trackers.is_empty() && peers.is_empty()) {
        return Err("IRC: a pinned identity and configured discovery are required".into());
    }
    Ok(())
}

pub(crate) fn validate_template(s: &str) -> Result<()> {
    if s.matches("{xt}").count() != 1 || s.replace("{xt}", "").contains(['{', '}']) {
        return Err("IRC: magnet_template requires exactly one {xt} placeholder".into());
    }
    for id in ["1".repeat(40), "1".repeat(64)] {
        validate_magnet(&s.replace("{xt}", &xt(&id)), &id)?;
    }
    Ok(())
}
pub(crate) fn render_template(s: &str, id: &str) -> Result<String> {
    let magnet = s.replace("{xt}", &xt(id));
    validate_magnet(&magnet, id)?;
    Ok(magnet)
}

impl Origin {
    pub fn to_json(&self) -> Value {
        let mut v = Value::object();
        for (k, s) in [
            ("announcement_id", &self.announcement_id),
            ("job_id", &self.job_id),
            ("source_id", &self.source_id),
            ("binding", &self.binding),
            ("rule_id", &self.rule_id),
            ("fingerprint", &self.fingerprint),
            ("media_key", &self.media_key),
            ("torrent_id", &self.torrent_id),
            ("magnet", &self.magnet),
            ("file", &self.file),
        ] {
            v.insert(k, s.clone());
        }
        v.insert("file_length", self.file_length.to_string());
        v.insert(
            "torrent_aliases",
            Value::Array(
                self.torrent_aliases
                    .iter()
                    .cloned()
                    .map(Value::from)
                    .collect(),
            ),
        );
        v.insert("release", self.release.to_json());
        v
    }
    pub fn public_json(&self) -> Value {
        let mut v = self.to_json();
        if let Value::Object(m) = &mut v {
            for key in ["binding", "fingerprint", "magnet"] {
                m.remove(key);
            }
        }
        v.insert("file", crate::integrations::report_text(&self.file, 4096));
        let mut release = self.release.to_json();
        release.insert(
            "title",
            crate::integrations::report_text(&self.release.title, 2048),
        );
        v.insert("release", release);
        v
    }
    pub fn from_json(v: &Value) -> Result<Self> {
        only(
            v,
            &[
                "announcement_id",
                "job_id",
                "source_id",
                "binding",
                "rule_id",
                "fingerprint",
                "media_key",
                "torrent_id",
                "torrent_aliases",
                "magnet",
                "file",
                "file_length",
                "release",
            ],
        )?;
        let result = Self {
            announcement_id: text(v, "announcement_id")?,
            job_id: text(v, "job_id")?,
            source_id: text(v, "source_id")?,
            binding: text(v, "binding")?,
            rule_id: text(v, "rule_id")?,
            fingerprint: text(v, "fingerprint")?,
            media_key: text(v, "media_key")?,
            torrent_id: text(v, "torrent_id")?,
            magnet: text(v, "magnet")?,
            file: text(v, "file")?,
            torrent_aliases: v
                .get("torrent_aliases")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty() && a.len() <= 2)
                .ok_or("IRC: invalid torrent aliases")?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or("IRC: invalid torrent alias".into())
                })
                .collect::<Result<_>>()?,
            file_length: super::integer(v, "file_length")?,
            release: RecordedRelease::from_json(
                v.get("release").ok_or("IRC: missing routed release")?,
            )?,
        };
        result.validate()?;
        Ok(result)
    }
    pub fn validate(&self) -> Result<()> {
        if !hash(&self.announcement_id)
            || !job_id(&self.job_id)
            || !valid_id(&self.source_id)
            || !valid_id(&self.rule_id)
            || !hash(&self.binding)
            || !hash(&self.fingerprint)
            || self.media_key.is_empty()
            || self.media_key.len() > 2048
            || self.media_key.chars().any(char::is_control)
            || self.file_length == 0
            || !video(&self.file)
            || self.torrent_aliases.is_empty()
            || self.torrent_aliases.len() > 2
            || !self.torrent_aliases.contains(&self.torrent_id)
            || self.torrent_aliases.iter().any(|id| !torrent_hash(id))
            || self
                .torrent_aliases
                .iter()
                .map(String::len)
                .collect::<BTreeSet<_>>()
                .len()
                != self.torrent_aliases.len()
        {
            return Err("IRC: invalid acquisition provenance".into());
        }
        crate::pack::validate_file_path(&self.file)?;
        self.release.validate()?;
        if super::lookup::metainfo_path(&self.magnet, &self.torrent_id) {
            return Ok(());
        }
        validate_magnet(&self.magnet, &self.torrent_id)
    }
    pub fn validate_job(&self, job: &Job) -> Result<()> {
        self.validate()?;
        if job.id != self.job_id
            || job.request.media_key() != self.media_key
            || !matches!(job.request.kind.as_str(), "movie" | "episode")
            || job.request.source_path.is_some()
            || job.request.source_url.is_some()
            || job.upgrade_parent.is_some()
            || job.pack_file.is_some()
            || job.pack_origin.is_some()
            || job.shared_file.is_some()
            || job.shared_upgrade.is_some()
            || job.acquisition_url.as_deref() != Some(&self.magnet)
            || job.release.as_ref() != Some(&self.release)
            || job
                .download_id
                .as_ref()
                .is_some_and(|id| !self.torrent_aliases.contains(id))
            || job.files.len() > 1
            || job.imports.len() > 1
            || (!job.files.is_empty() && job.download_id.is_none())
            || (!job.imports.is_empty() && job.files.len() != 1)
            || !title_matches(&job.request, &self.release.title)
            || !title_matches(
                &job.request,
                Path::new(&self.file)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
            )
        {
            return Err("IRC: job differs from immutable verified candidate".into());
        }
        if let Some(file) = job.files.first() {
            let file = Path::new(file);
            let relative = Path::new(
                job.download_id
                    .as_deref()
                    .ok_or("IRC: missing native identity")?,
            )
            .join(&self.file);
            if !file.is_absolute()
                || !file.ends_with(relative)
                || file
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return Err("IRC: job files differ from the verified torrent path".into());
            }
        }
        Ok(())
    }
    pub(crate) fn validate_record(&self, r: &Record) -> Result<()> {
        if self.announcement_id != r.id
            || self.source_id != r.source_id
            || self.binding != r.binding
            || self.fingerprint != r.fingerprint
            || self.media_key != r.announcement.request.media_key()
            || self.torrent_id != r.announcement.info_hash
            || self.release.title != r.announcement.title
            || !r.evaluations.iter().any(|e| {
                e.rule_id == self.rule_id
                    && e.outcome == "matched"
                    && e.profile == self.release.profile
            })
            || super::outcome(&r.evaluations) != "matched"
        {
            return Err("IRC: acquisition differs from the original claim and rule".into());
        }
        self.validate()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Route {
    pub phase: String,
    pub origin: Origin,
    pub reserved_at: u64,
}
impl Route {
    pub(crate) fn to_json(&self) -> Value {
        let mut v = Value::object();
        v.insert("phase", self.phase.clone());
        v.insert("origin", self.origin.to_json());
        v.insert("reserved_at", self.reserved_at.to_string());
        v
    }
    pub(crate) fn public_json(&self) -> Value {
        let mut v = self.to_json();
        v.insert("origin", self.origin.public_json());
        v
    }
    pub(crate) fn from_json(v: &Value) -> Result<Self> {
        only(v, &["phase", "origin", "reserved_at"])?;
        let r = Self {
            phase: text(v, "phase")?,
            origin: Origin::from_json(v.get("origin").ok_or("IRC: missing reservation origin")?)?,
            reserved_at: super::integer(v, "reserved_at")?,
        };
        if !matches!(r.phase.as_str(), "reserved" | "routed" | "aborted") {
            return Err("IRC: invalid acquisition reservation".into());
        }
        Ok(r)
    }
}

fn unselected(job: &Job) -> bool {
    matches!(job.request.kind.as_str(), "movie" | "episode")
        && job.request.tmdb_id.is_some()
        && job.request.source_path.is_none()
        && job.request.source_url.is_none()
        && job.acquisition_url.is_none()
        && job.download_id.is_none()
        && job.release.is_none()
        && job.files.is_empty()
        && job.imports.is_empty()
        && job.upgrade_parent.is_none()
        && job.pack_file.is_none()
        && job.pack_origin.is_none()
        && job.shared_file.is_none()
        && job.shared_upgrade.is_none()
        && job.irc_origin.is_none()
}
/// Whether the routing scan runs: rules route some source's announcements.
pub(crate) fn enabled(config: &Config) -> bool {
    config.irc.sources.iter().any(|s| routes(config, s))
}
/// Whether rules route a source's announcements to downloads: an enabled grab
/// or request rule names it, and it is enabled, can acquire and its lookup
/// indexer, if any, downloads.
pub(crate) fn routes(config: &Config, source: &super::Source) -> bool {
    config.downloads_enabled
        && source.acquires(&config.sources)
        && config.irc.rules.iter().any(|r| {
            r.enabled && r.source == source.id && matches!(r.action.as_str(), "grab" | "request")
        })
}
/// Whether a source of type `release` acquires. It takes no rule and is not
/// routed: it hands each release to the feed watch of its indexer.
pub(crate) fn feeds_releases(config: &Config, source: &super::Source) -> bool {
    let Some(format) = &source.announcement_release else {
        return false;
    };
    config.downloads_enabled
        && source.enabled
        && config.sources.iter().any(|indexer| {
            indexer.options.id.as_deref() == Some(format.indexer.as_str())
                && indexer.options.watched()
        })
}
/// How a source's announcements reach downloads: through rules and the
/// routing scan, through the feed watch of an indexer, or not at all.
pub(crate) fn acquisition(config: &Config, source: &super::Source) -> &'static str {
    if routes(config, source) {
        "rules"
    } else if feeds_releases(config, source) {
        "feed_watch"
    } else {
        "none"
    }
}
/// The routing scan's backlog, with the release sources that acquire through
/// the feed watch instead, and why the scan is off when it is.
pub(crate) fn describe(config: &Config, mut value: Value) -> Value {
    let feed_watch = config
        .irc
        .sources
        .iter()
        .filter(|source| feeds_releases(config, source))
        .count();
    value.insert("feed_watch_sources", feed_watch.to_string());
    let reason = if config.irc.sources.is_empty() {
        "No IRC source is set up"
    } else if !config.downloads_enabled {
        "Downloads are off"
    } else if feed_watch > 0 {
        "No grab or request rule routes announcements: release sources hand \
         theirs to the feed watch of their indexer instead"
    } else {
        "No enabled grab or request rule names an enabled source that can acquire"
    };
    if value.get("state").and_then(Value::as_str) == Some("disabled") {
        value.insert("reason", reason);
    }
    value
}
/// A queued job, or a wanted one that is not a film still to come out.
pub(crate) fn eligible(job: &Job) -> bool {
    (job.state == "queued" || crate::wanted::routable(job, crate::store::now()))
        && job.lease_id.is_none()
        && job.lease_until == 0
        && unselected(job)
}

pub(crate) fn waits_for_candidate(
    config: &Config,
    job: &Job,
    requesters: &impl crate::requesters::LedgerRead,
    binding: Option<&str>,
) -> Result<bool> {
    // Plex jobs retain their ordinary availability check before waiting.
    Ok(!config.plex.enabled
        && eligible(job)
        && selection_from_irc(config, job, requesters, binding)?)
}
/// `binding` is the job's title profile, which takes precedence over its capture.
pub(crate) fn selection_from_irc(
    config: &Config,
    job: &Job,
    requesters: &impl crate::requesters::LedgerRead,
    binding: Option<&str>,
) -> Result<bool> {
    if !unselected(job) || !enabled(config) {
        return Ok(false);
    }
    let Ok((name, profile)) = admitted_profile(config, job, binding) else {
        return Ok(false);
    };
    for rule in &config.irc.rules {
        if rule.enabled
            && matches!(rule.action.as_str(), "grab" | "request")
            && rule.kind == job.request.kind
            && rule.profile == name
            && config.selection.profiles.get(name) == Some(profile)
            && config
                .irc
                .sources
                .iter()
                .any(|source| source.id == rule.source && source.acquires(&config.sources))
            && selected_interest(config, rule, job, requesters)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn selected_interest(
    config: &Config,
    rule: &super::Rule,
    job: &Job,
    state: &impl crate::requesters::LedgerRead,
) -> Result<bool> {
    let Some(id) = &rule.requester else {
        return Ok(true);
    };
    let Some(record) = state.accounts().get(id) else {
        return Ok(false);
    };
    if !crate::requesters::bound(config, record) {
        return Ok(false);
    }
    let Some(provenance) = &job.requester else {
        return Ok(false);
    };
    let demand_id = crate::requesters::Demand::identity(id, &job.request);
    Ok(state.demand(&demand_id)?.is_some_and(|d| {
        &d.account_id == id
            && matches!(d.state.as_str(), "reserved" | "active" | "ready")
            && d.job_id.as_deref() == Some(job.id.as_str())
            && d.capture == provenance.capture
            && (rule.action != "request"
                || d.origins.iter().any(|o| {
                    super::admission::split_origin(o)
                        .is_some_and(|(source, _)| source == rule.source)
                }))
    }))
}

fn admitted_profile<'a>(
    config: &'a Config,
    job: &'a Job,
    binding: Option<&'a str>,
) -> Result<(&'a str, &'a crate::selection::Profile)> {
    crate::profiles::resolve(
        config,
        &job.request.kind,
        job.requester.as_ref().map(|p| &p.capture),
        binding,
    )
}

fn video(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| {
            ["mp4", "m4v", "mov", "mkv", "webm", "avi"]
                .iter()
                .any(|ext| s.eq_ignore_ascii_case(ext))
        })
}
pub(crate) fn title_matches(request: &crate::store::Request, label: &str) -> bool {
    let t = tokens(label);
    let name = tokens(&request.title);
    if name.is_empty() || !t.starts_with(&name) {
        return false;
    }
    let mut suffix = &t[name.len()..];
    if request.year != 0 {
        // Episode labels often omit the series year; a different year still fails.
        match suffix.first().and_then(|s| s.parse::<u32>().ok()) {
            Some(year) if year == request.year => suffix = &suffix[1..],
            Some(year) if request.kind != "movie" && !(1888..=2200).contains(&year) => {}
            None if request.kind != "movie" => {}
            _ => return false,
        }
    }
    if request.kind == "movie" {
        !suffix.iter().any(|s| {
            crate::numbering::episode_marker(s).is_some()
                || (s.starts_with('s') && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        })
    } else {
        let number = request
            .source_numbering
            .unwrap_or(SourceNumber::SeasonEpisode(EpisodeNumber {
                season: request.season,
                episode: request.episode,
            }));
        (0..suffix.len())
            .filter(|&at| number.matches(suffix, at))
            .count()
            == 1
            && !(0..suffix.len())
                .any(|at| crate::numbering::conflicting_marker(number, suffix, at, request.year))
    }
}

fn choose_file(job: &Job, metadata: &TorrentMetadata) -> Result<(String, u64)> {
    let mut files = metadata
        .files
        .iter()
        .filter(|f| !f.padding && f.length != 0 && video(&f.path));
    let file = files.next().ok_or("IRC: verified metadata has no video")?;
    if files.next().is_some()
        || !title_matches(
            &job.request,
            Path::new(&file.path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(""),
        )
    {
        return Err(
            "IRC: metadata is a pack, ambiguous, or differs from the admitted source labels".into(),
        );
    }
    crate::pack::validate_file_path(&file.path)?;
    Ok((file.path.clone(), file.length))
}

/// Validate both directions before any native workers can resume.
fn recovered_record(mut r: Record, jobs: &mut impl crate::store::RecoveryJobs) -> Result<Record> {
    if let Some(route) = &r.route {
        let job = jobs
            .get(&route.origin.job_id)?
            .ok_or("IRC: reserved job is missing")?;
        if route.phase == "aborted" {
            if job
                .irc_origin
                .as_ref()
                .is_some_and(|o| o.announcement_id == r.id)
            {
                return Err("IRC: aborted reservation has an acquisition".into());
            }
            return Ok(r);
        }
        if let Some(origin) = &job.irc_origin {
            if origin != &route.origin
                && route.phase == "reserved"
                && origin.announcement_id != r.id
            {
                r.route
                    .as_mut()
                    .ok_or("IRC: missing recovery reservation")?
                    .phase = "aborted".into();
                return Ok(r);
            }
            if origin != &route.origin {
                return Err("IRC: job and durable reservation disagree".into());
            }
            origin.validate_job(&job)?;
            if route.phase == "reserved" {
                r.route
                    .as_mut()
                    .ok_or("IRC: missing recovery reservation")?
                    .phase = "routed".into();
            }
        } else if route.phase == "reserved" {
            // Interrupted admission is never replayed into another acquisition.
            r.route
                .as_mut()
                .ok_or("IRC: missing recovery reservation")?
                .phase = "aborted".into();
        } else if route.phase == "routed" {
            return Err("IRC: routed job has lost its immutable origin".into());
        }
    }
    Record::from_json(&r.to_json())?;
    Ok(r)
}
/// One page of route recovery: the rows read and the next cursor.
pub(crate) fn recover_page(
    store: &mut AnnouncementStore,
    jobs: &mut impl crate::store::RecoveryJobs,
    apply: bool,
    stage: u8,
    after: Option<crate::inventory::Key>,
) -> Result<(usize, Option<crate::inventory::Key>)> {
    if stage == 0 {
        let (rows, next) = store.page(4, after, 200)?;
        let read = rows.len();
        let mut changed = Vec::new();
        for r in rows {
            let recovered = recovered_record(r.clone(), jobs)?;
            if recovered != r {
                changed.push(recovered);
            }
        }
        if apply && !changed.is_empty() {
            store.save_rows(&changed)?;
        }
        return Ok((read, next));
    }
    if stage != 1 {
        return Err("IRC: unknown route recovery stage".into());
    }
    // Only jobs that carry an IRC origin are read.
    let (page, next) = jobs.irc_origin_page(after, 200)?;
    let read = page.len();
    for job in page {
        let Some(origin) = &job.irc_origin else {
            continue;
        };
        origin.validate_job(&job)?;
        let route = store
            .get(&origin.announcement_id)?
            .and_then(|r| r.route)
            .ok_or("IRC: acquisition has no durable announcement reservation")?;
        jobs.check_irc_ownership(&job)?;
        if &route.origin != origin || route.phase == "aborted" {
            return Err("IRC: acquisition provenance or physical ownership conflicts".into());
        }
    }
    Ok((read, next))
}

/// Transient backoff memory; selection never depends on how full it is.
pub(crate) const RETRY_ENTRIES: usize = 200;
const RETRY_SECS: u32 = 30;
const RETRY_DELAY: Duration = Duration::from_secs(RETRY_SECS as u64);

#[derive(Default)]
pub(crate) struct Runtime {
    outcomes: BTreeMap<String, String>,
    retry: BTreeMap<String, Instant>,
    retry_dropped: u64,
    cursor: Option<crate::inventory::Key>,
}
impl Runtime {
    /// Read one pending page from the cursor, wrapping once when it is past the
    /// end, and select the first routable row that is not backing off. The
    /// cursor moves past that row, or past the whole page when every row waits,
    /// so each pending row is reached within a bounded number of turns.
    pub(super) fn select(
        &mut self,
        ledger: &AnnouncementStore,
        now: Instant,
        routable: impl Fn(&Record) -> bool,
    ) -> Result<Option<Record>> {
        let (mut rows, mut next) = ledger.page(3, self.cursor, 200)?;
        if rows.is_empty() && self.cursor.is_some() {
            (rows, next) = ledger.page(3, None, 200)?;
        }
        self.retry.retain(|_, at| now < *at);
        let record = rows
            .into_iter()
            .find(|r| !self.retry.contains_key(&r.id) && routable(r));
        self.cursor = record
            .as_ref()
            .map(super::index::pending_cursor)
            .transpose()?
            .or(next);
        Ok(record)
    }
    /// Remember a transient failure. A full table drops the entry closest to
    /// expiry, which only shortens that announcement's backoff.
    pub(super) fn back_off(&mut self, id: String, now: Instant) {
        self.retry.retain(|_, at| now < *at);
        if self.retry.len() >= RETRY_ENTRIES
            && !self.retry.contains_key(&id)
            && let Some(oldest) = self
                .retry
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
        {
            self.retry.remove(&oldest);
            self.retry_dropped = self.retry_dropped.saturating_add(1);
        }
        self.retry.insert(id, now + RETRY_DELAY);
    }
    #[cfg(test)]
    pub(super) fn dropped(&self) -> u64 {
        self.retry_dropped
    }
    #[cfg(test)]
    pub(super) fn backing_off(&self, id: &str, now: Instant) -> bool {
        self.retry.get(id).is_some_and(|at| now < *at)
    }
    pub(crate) fn annotate(&self, record: &Record) -> Value {
        let mut v = record.public_json();
        v.insert(
            "routing_outcome",
            record
                .route
                .as_ref()
                .map(|r| r.phase.as_str())
                .or_else(|| self.outcomes.get(&record.id).map(String::as_str))
                .unwrap_or("not_attempted"),
        );
        v
    }
}

fn matched_rule<'a>(config: &'a Config, r: &Record, fingerprint: &str) -> Result<&'a super::Rule> {
    if !matches!(r.decision.as_str(), "pending" | "requested")
        || r.route.is_some()
        || super::outcome(&r.evaluations) != "matched"
        || r.fingerprint != fingerprint
    {
        return Err("IRC: claim is reviewed, stale, reserved or has conflicting rules".into());
    }
    let source = config.irc.source(&r.source_id)?;
    if source.binding() != r.binding || !source.acquires(&config.sources) {
        return Err("IRC: acquisition source is disabled or changed".into());
    }
    let evaluation = r
        .evaluations
        .iter()
        .find(|e| e.outcome == "matched")
        .ok_or("IRC: unmatched claim")?;
    config
        .irc
        .rules
        .iter()
        .find(|rule| {
            rule.id == evaluation.rule_id
                && rule.enabled
                && ((rule.action == "grab" && r.admission.is_none() && r.decision == "pending")
                    || (rule.action == "request"
                        && r.decision == "requested"
                        && r.admission.as_ref().is_some_and(|a| {
                            a.phase == "committed"
                                && a.rule_id == rule.id
                                && rule.requester.as_deref() == Some(a.account_id.as_str())
                        })))
        })
        .ok_or("IRC: matched rule does not authorize acquisition".into())
}

fn candidate(
    config: &Config,
    r: &Record,
    rule: &super::Rule,
    jobs: &mut Store,
    requesters: &impl crate::requesters::LedgerRead,
    binding: &impl Fn(&crate::store::Request) -> Result<Option<String>>,
) -> Result<Job> {
    let matches = jobs.irc_candidates(&r.announcement.request)?;
    if matches.count == 0 && matches.available {
        return Err("IRC: admitted media is already available".into());
    }
    if matches.count != 1 || matches.blocked {
        return Err("IRC: waiting for one eligible admitted job without existing ownership".into());
    }
    let job = matches.job.ok_or("IRC: missing eligible admitted job")?;
    if !crate::requesters::engine::interest(requesters, &job, config)? {
        return Err("IRC: acquisition has no admitted demand".into());
    }
    if !selected_interest(config, rule, &job, requesters)? {
        return Err("IRC: selected requester has no compatible admitted demand".into());
    }
    if rule.action == "request" {
        let a = r
            .admission
            .as_ref()
            .ok_or("IRC: request acquisition has no committed origin")?;
        if !requesters
            .demand(&a.demand_id)?
            .is_some_and(|d| d.origins.contains(&format!("irc:{}:{}", r.source_id, r.id)))
            || a.request.source_numbering != job.request.source_numbering
        {
            return Err("IRC: request acquisition has no committed origin".into());
        }
    }
    if tokens(&job.request.title) != tokens(&r.announcement.request.title)
        || job.request.year != r.announcement.request.year
        || !title_matches(&job.request, &r.announcement.title)
    {
        return Err("IRC: claim differs from the admitted canonical title or source labels".into());
    }
    let bound = binding(&job.request)?;
    let (name, profile) = admitted_profile(config, &job, bound.as_deref())?;
    if name != rule.profile
        || config.selection.profiles.get(name) != Some(profile)
        || !profile
            .assess_for(
                &r.announcement.title,
                &job.request.title,
                job.request.original_language.as_deref(),
            )
            .accepted
    {
        return Err("IRC: candidate differs from the admitted profile".into());
    }
    Ok(job)
}

impl Engine {
    /// One bounded automatic pass. Configuration authorizes grabs; this creates no demand.
    pub fn irc_route_pending(&self) -> Result<Value> {
        if self.read_only || !self.config.downloads_enabled || self.stopped.load(Ordering::Acquire)
        {
            return Err("IRC: automatic routing requires writable enabled downloads".into());
        }
        let _pass = lock(&self.irc_route_lock)?;
        let fingerprint = self.config.irc.fingerprint(&self.config.selection);
        let now = Instant::now();
        let record = {
            let ledger = lock(&self.irc_store)?;
            // One bounded scheduling page per turn, wrapping on the next turn.
            lock(&self.irc_route_runtime)?.select(&ledger, now, |r| {
                matched_rule(&self.config, r, &fingerprint).is_ok()
            })?
        };
        let mut report = Value::object();
        report.insert("routed", false);
        let Some(record) = record else {
            report.insert("outcome", "idle");
            if !self.stopped.load(Ordering::Acquire) {
                lock(&self.irc_store)?.finish_backlog_pass(crate::store::now())?;
            }
            return Ok(report);
        };
        report.insert("announcement_id", record.id.clone());
        let result = self.route_announcement(&record, &fingerprint);
        let mut runtime = lock(&self.irc_route_runtime)?;
        // Keep only one page of transient retry reports; durable history lives on disk.
        if runtime.outcomes.len() >= 200 {
            runtime.outcomes.clear();
        }
        let outcome = match result.as_ref().map(|(_, routed)| *routed) {
            Ok(true) => "routed",
            Ok(false) => "already_available",
            Err(e) => match e.as_str() {
                "IRC: admitted media is already available" => "already_available",
                "IRC: waiting for one eligible admitted job without existing ownership" => {
                    "waiting_for_admitted_job"
                }
                "IRC: acquisition has no admitted demand" => "admission_required",
                "IRC: admitted request is excluded" => "excluded",
                "IRC: selected requester has no compatible admitted demand" => "requester_mismatch",
                "IRC: request acquisition has no committed origin" => "requester_mismatch",
                "IRC: claim differs from the admitted canonical title or source labels" => {
                    "claim_mismatch"
                }
                "IRC: candidate differs from the admitted profile" => "profile_mismatch",
                "IRC: metadata file violates the admitted profile size limits" => {
                    "profile_size_rejected"
                }
                "IRC: metadata unavailable or unauthenticated" => "metadata_unavailable",
                "IRC: metadata file rejected" => "metadata_rejected",
                "IRC: availability could not be verified" => "availability_unavailable",
                "IRC: admission changed or stopped"
                | "IRC: admitted job changed during metadata inspection" => "admission_changed",
                _ => "admission_or_storage_rejected",
            },
        };
        runtime.outcomes.insert(record.id.clone(), outcome.into());
        runtime.back_off(record.id, Instant::now());
        report.insert("outcome", outcome);
        if let Ok((job, routed)) = &result {
            report.insert("routed", *routed);
            report.insert("job_id", job.id.clone());
        }
        drop(runtime);
        if result.is_ok() && !self.stopped.load(Ordering::Acquire) {
            lock(&self.irc_store)?.finish_backlog_pass(crate::store::now())?;
        }
        // Protocol and discovery errors may contain credentials; reports use fixed outcomes.
        Ok(report)
    }
    fn route_announcement(&self, record: &Record, fingerprint: &str) -> Result<(Job, bool)> {
        let rule = matched_rule(&self.config, record, fingerprint)?;
        let job = {
            let requesters = lock(&self.requester_store)?;
            let mut jobs = lock(&self.store)?;
            candidate(&self.config, record, rule, &mut jobs, &*requesters, &|r| {
                self.title_binding(r)
            })?
        };
        // Exclusion wins over an announcement, as over any other release.
        if self.excluded_job(&job)? {
            return Err("IRC: admitted request is excluded".into());
        }
        let source = self.config.irc.source(&record.source_id)?;
        drop(self.source_publication(source.protection)?);
        let deadline = Instant::now() + Duration::from_secs(10);
        let cfg = self.configuration_for(&job)?;
        let already_available = cfg.plex.enabled
            && crate::integrations::available_before(
                &cfg,
                &job.request,
                job.requester.is_some(),
                deadline,
            )
            .map_err(|_| "IRC: availability could not be verified")?;
        if already_available {
            let _publication = self.source_publication(source.protection)?;
            let ledger = lock(&self.irc_store)?;
            let current = ledger
                .get(&record.id)?
                .ok_or("IRC: missing availability claim")?;
            if &current != record || self.stopped.load(Ordering::Acquire) {
                return Err("IRC: admission changed or stopped".into());
            }
            let requesters = lock(&self.requester_store)?;
            let mut jobs = lock(&self.store)?;
            if candidate(
                &self.config,
                &current,
                rule,
                &mut jobs,
                &*requesters,
                &|r| self.title_binding(r),
            )? != job
            {
                return Err("IRC: admitted job changed during metadata inspection".into());
            }
            let mut fulfilled = job;
            fulfilled.state = "ready".into();
            fulfilled.progress = 1.0;
            fulfilled.next_attempt_at = 0;
            jobs.update(fulfilled.clone())?;
            drop(jobs);
            drop(requesters);
            drop(ledger);
            self.requester_reconcile()?;
            return Ok((fulfilled, false));
        }
        let magnet = match &source.announcement_lookup {
            Some(lookup) => self.irc_metainfo(lookup, &record.announcement, deadline)?,
            None => render_template(
                source
                    .magnet_template
                    .as_deref()
                    .ok_or("IRC: missing magnet template")?,
                &record.announcement.info_hash,
            )?,
        };
        self.torrent_publication()?;
        // Metadata I/O happens before admission and outside every persistent-store lock.
        let metadata = crate::torrent::inspect_metadata(&*self.torrent_network, &magnet, deadline)
            .map_err(|_| "IRC: metadata unavailable or unauthenticated")?;
        if metadata.id != record.announcement.info_hash {
            return Err("IRC: metadata identity differs".into());
        }
        let (file, file_length) =
            choose_file(&job, &metadata).map_err(|_| "IRC: metadata file rejected")?;
        let bound = self.title_binding(&job.request)?;
        let (_, profile) = admitted_profile(&self.config, &job, bound.as_deref())?;
        // Check the verified size before reserving ownership.
        if !profile
            .assess_with_runtime(
                &record.announcement.title,
                &job.request.title,
                Some(file_length),
                Some(1),
                job.request.runtime_minutes,
                job.request.original_language.as_deref(),
            )
            .accepted
        {
            return Err("IRC: metadata file violates the admitted profile size limits".into());
        }
        let origin = Origin {
            announcement_id: record.id.clone(),
            job_id: job.id.clone(),
            source_id: record.source_id.clone(),
            binding: record.binding.clone(),
            rule_id: rule.id.clone(),
            fingerprint: record.fingerprint.clone(),
            media_key: job.request.media_key(),
            torrent_id: metadata.id,
            torrent_aliases: metadata.aliases,
            magnet,
            file,
            file_length,
            release: RecordedRelease {
                source_id: source
                    .announcement_lookup
                    .as_ref()
                    .map(|lookup| lookup.indexer.clone()),
                size_bytes: Some(file_length),
                title: record.announcement.title.clone(),
                profile: rule.profile.clone(),
            },
        };
        let _publication = self.torrent_publication()?;
        let mut ledger = lock(&self.irc_store)?;
        let current = ledger.get(&record.id)?.ok_or("IRC: missing claim")?;
        if &current != record || self.stopped.load(Ordering::Acquire) {
            return Err("IRC: admission changed or stopped".into());
        }
        let current_rule = matched_rule(&self.config, &current, fingerprint)?;
        let requesters = lock(&self.requester_store)?;
        let mut jobs = lock(&self.store)?;
        let current_job = candidate(
            &self.config,
            &current,
            current_rule,
            &mut jobs,
            &*requesters,
            &|r| self.title_binding(r),
        )?;
        if current_job != job {
            return Err("IRC: admitted job changed during metadata inspection".into());
        }
        origin.validate_record(&current)?;
        jobs.check_irc_origin(&origin)?;
        let mut row = current;
        row.route = Some(Route {
            phase: "reserved".into(),
            origin: origin.clone(),
            reserved_at: store::now(),
        });
        row.revision = row
            .revision
            .checked_add(1)
            .ok_or("IRC: row revision overflow")?;
        ledger.save_rows(std::slice::from_ref(&row))?;
        // A crash between these checked writes leaves a recoverable, non-replayable intent.
        let job = jobs.attach_irc_origin(origin)?;
        row.route
            .as_mut()
            .ok_or("IRC: missing committed reservation")?
            .phase = "routed".into();
        ledger.save_rows(std::slice::from_ref(&row))?;
        Ok((job, true))
    }
    pub(crate) fn irc_routing_json(&self) -> Result<Value> {
        let mut runtime = lock(&self.irc_route_runtime)?;
        let now = Instant::now();
        runtime.retry.retain(|_, at| now < *at);
        let mut v = Value::object();
        v.insert("retry_secs", RETRY_SECS);
        v.insert("retry_entries", runtime.retry.len() as u32);
        v.insert("retry_limit", RETRY_ENTRIES as u32);
        v.insert("retry_dropped", runtime.retry_dropped.to_string());
        v.insert(
            "outcomes",
            Value::Object(
                runtime
                    .outcomes
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::from(v.clone())))
                    .collect(),
            ),
        );
        Ok(v)
    }
}

pub(crate) fn start(engine: &Arc<Engine>, handles: &mut Vec<JoinHandle<()>>) {
    if !enabled(&engine.config) {
        return;
    }
    let engine = engine.clone();
    handles.push(thread::spawn(move || {
        while !engine.stopped.load(Ordering::Acquire) {
            let _ = engine.irc_route_pending();
            engine.wait(1000);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bencode::{self, Value as B},
        config,
        pack::tunnel_tests::Directory,
        store::Request,
    };
    use std::{fs, os::unix::fs::DirBuilderExt};

    /// A lookup source that a grab rule routes, and a release source on the
    /// watched indexer that the lookup also uses.
    const SOURCES: &str = r##"{
        "sources":[
            {"id":"lookup","url":"irc://127.0.0.1:1","enabled":true,
                "channel":"#announces","sender":"bot!user@fixture",
                "announcement_format":{"type":"bracketed","lookup_indexer":"fixture",
                    "details_prefix":"https://tracker.example/torrents/",
                    "categories":{"Films":"movie"}}},
            {"id":"release","url":"irc://127.0.0.1:1","enabled":true,
                "channel":"#releases","sender":"bot!user@fixture",
                "announcement_format":{"type":"release","indexer":"fixture",
                    "pattern":"New: {title} https://tracker.example/details/{id}",
                    "download_url":"https://tracker.example/download/{id}?key={key}",
                    "secrets":{"key_env":"MYNOU_TEST_SECRET_A"}}}
        ],
        "rules":[{"id":"movies","source":"lookup","enabled":true,"kind":"movie",
            "profile":"any","action":"grab"}]
    }"##;
    const WATCHED: &str = r#"[{
        "id":"fixture","name":"fixture","kind":"torznab","url":"http://127.0.0.1:1/api",
        "api_key_env":"MYNOU_ABSENT_IRC_SIZE_FIXTURE_KEY","watch":{"enabled":true}
    }]"#;

    #[test]
    fn each_source_reports_how_its_announcements_acquire() {
        let directory = Directory::new();
        let mut settings = config::default_json();
        let selection = crate::selection::SelectionConfig::default().to_json();
        settings.insert("selection", selection);
        settings.insert("irc", crate::json::parse(SOURCES).unwrap());
        settings.insert("indexers", crate::json::parse(WATCHED).unwrap());
        let mut cfg = config::from_json(&settings, &directory.0).unwrap();
        let scan = |cfg: &Config| {
            let off = crate::inventory::backlog::inactive("disabled", "irc_routing_scan", None);
            let value = describe(cfg, off);
            let count = value.get("feed_watch_sources").and_then(Value::as_str);
            let reason = value.get("reason").and_then(Value::as_str);
            (count.unwrap().to_owned(), reason.unwrap().to_owned())
        };
        let ways = |cfg: &Config| -> Vec<&'static str> {
            let sources = cfg.irc.sources.iter();
            sources.map(|source| acquisition(cfg, source)).collect()
        };
        assert_eq!(ways(&cfg), ["rules", "feed_watch"]);
        assert!(enabled(&cfg));

        // Without its rule, the lookup source acquires nothing, and the
        // routing scan is off while the release source still acquires.
        cfg.irc.rules[0].enabled = false;
        assert_eq!(ways(&cfg), ["none", "feed_watch"]);
        assert!(!enabled(&cfg));
        let (count, reason) = scan(&cfg);
        assert_eq!(count, "1");
        assert!(reason.contains("feed watch"), "{reason}");

        cfg.irc.sources[1].enabled = false;
        let (count, reason) = scan(&cfg);
        assert_eq!(count, "0");
        assert!(reason.starts_with("No enabled grab"), "{reason}");

        cfg.irc.sources[1].enabled = true;
        cfg.downloads_enabled = false;
        assert_eq!(ways(&cfg), ["none", "none"]);
        let (count, reason) = scan(&cfg);
        assert_eq!(count, "0");
        assert_eq!(reason, "Downloads are off");

        cfg.irc.sources.clear();
        assert_eq!(scan(&cfg).1, "No IRC source is set up");
    }

    #[test]
    fn routing_rechecks_profile_cap_against_verified_file_length() {
        for (length, cap, hourly_cap, runtime, expected) in [
            (1_000_001, Some(1), None, None, "profile_size_rejected"),
            (1_000_000, Some(1), None, None, "routed"),
            (1_000_001, None, None, None, "routed"),
            (1_000_001, None, Some(1), Some(60), "profile_size_rejected"),
            (1_000_000, None, Some(1), Some(60), "routed"),
            (2_000_000, None, Some(1), Some(120), "routed"),
            (2_000_001, None, Some(1), Some(120), "profile_size_rejected"),
            (2_000_001, None, Some(1), None, "routed"),
        ] {
            let directory = Directory::new();
            let mut settings = config::default_json();
            settings.insert(
                "selection",
                crate::selection::SelectionConfig::default().to_json(),
            );
            settings.insert("irc", crate::json::parse(r##"{
                "sources":[{"id":"local","url":"irc://127.0.0.1:1","enabled":true,
                    "channel":"#announces","sender":"bot!user@fixture",
                    "announcement_format":{"type":"bracketed","lookup_indexer":"fixture",
                        "details_prefix":"https://tracker.example/torrents/","categories":{"Films":"movie"}}}],
                "rules":[{"id":"movies","source":"local","enabled":true,"kind":"movie","profile":"any","action":"grab"}]
            }"##).unwrap());
            settings.insert(
                "indexers",
                crate::json::parse(
                    r#"[{
                "id":"fixture","name":"fixture","kind":"torznab","url":"http://127.0.0.1:1/api",
                "api_key_env":"MYNOU_ABSENT_IRC_SIZE_FIXTURE_KEY"
            }]"#,
                )
                .unwrap(),
            );
            let mut cfg = config::from_json(&settings, &directory.0).unwrap();
            cfg.selection.profiles.get_mut("any").unwrap().max_size_mb = cap;
            cfg.selection
                .profiles
                .get_mut("any")
                .unwrap()
                .max_mb_per_hour = hourly_cap;
            let engine = Engine::open_for_management(cfg).unwrap();
            let job = engine
                .submit(Request {
                    kind: "movie".into(),
                    title: "Fixture Movie".into(),
                    year: 2024,
                    season: 0,
                    episode: 0,
                    tmdb_id: Some(7),
                    runtime_minutes: runtime,
                    source_numbering: None,
                    original_language: None,
                    source_path: None,
                    source_url: None,
                })
                .unwrap()
                .remove(0);
            let name = "Fixture.Movie.2024.1080p.mp4";
            let info = B::Dict(BTreeMap::from([
                (b"name".to_vec(), B::Bytes(name.as_bytes().to_vec())),
                (b"length".to_vec(), B::Int(length)),
                (b"piece length".to_vec(), B::Int(1_048_576)),
                (
                    b"pieces".to_vec(),
                    B::Bytes(vec![
                        1;
                        usize::try_from((length + 1_048_575) / 1_048_576)
                            .unwrap()
                            * 20
                    ]),
                ),
            ]));
            let hash: String = crate::crypto::sha1(&bencode::encode(&info))
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let metainfo = bencode::encode(&B::Dict(BTreeMap::from([(b"info".to_vec(), info)])));
            let cache = engine
                .config
                .store_dir
                .join(crate::irc::lookup::METAINFO_DIR);
            fs::DirBuilder::new().mode(0o700).create(&cache).unwrap();
            fs::write(cache.join(format!("{hash}.torrent")), metainfo).unwrap();
            let mut claim = crate::json::parse(
                r#"{
                "title":"Fixture.Movie.2024.1080p","media_title":"Fixture Movie",
                "kind":"movie","year":2024,"tmdb_id":"7"
            }"#,
            )
            .unwrap();
            claim.insert("info_hash", hash);
            let received = engine
                .irc_receive("local", "bot!user@fixture", "#announces", &claim)
                .unwrap();
            let report = engine.irc_route_pending().unwrap();
            assert_eq!(
                report.get("outcome").and_then(Value::as_str),
                Some(expected)
            );
            let current = lock(&engine.store).unwrap().get(&job.id).unwrap().unwrap();
            let ledger = lock(&engine.irc_store).unwrap();
            let record = ledger
                .get(received.get("id").unwrap().as_str().unwrap())
                .unwrap()
                .unwrap();
            if expected == "routed" {
                assert_eq!(
                    current.irc_origin.as_ref().unwrap().file_length,
                    length as u64
                );
                assert_eq!(record.route.unwrap().phase, "routed");
            } else {
                assert!(current.irc_origin.is_none() && current.download_id.is_none());
                assert!(
                    record.route.is_none(),
                    "oversized files must not be reserved"
                );
            }
        }
    }

    #[test]
    fn an_indexer_kept_for_seeding_is_never_looked_up_or_grabbed_from() {
        let directory = Directory::new();
        let mut settings = config::default_json();
        settings.insert(
            "selection",
            crate::selection::SelectionConfig::default().to_json(),
        );
        settings.insert("irc", crate::json::parse(r##"{
            "sources":[{"id":"local","url":"irc://127.0.0.1:1","enabled":true,
                "channel":"#announces","sender":"bot!user@fixture",
                "announcement_format":{"type":"bracketed","lookup_indexer":"fixture",
                    "details_prefix":"https://indexer.example/details/","categories":{"Films":"movie"}}}],
            "rules":[{"id":"movies","source":"local","enabled":true,"kind":"movie","profile":"any","action":"grab"}]
        }"##).unwrap());
        settings.insert(
            "indexers",
            crate::json::parse(
                r#"[{
            "id":"fixture","name":"fixture","kind":"torznab","url":"http://127.0.0.1:1/api",
            "api_key_env":"MYNOU_ABSENT_IRC_SEEDING_FIXTURE_KEY","downloads":false,
            "watch":{"enabled":true},"cross_seed":{"enabled":true}
        }]"#,
            )
            .unwrap(),
        );
        let cfg = config::from_json(&settings, &directory.0).unwrap();
        let irc = cfg.irc.source("local").unwrap().clone();
        assert!(!irc.acquires(&cfg.sources) && !enabled(&cfg));
        // The same source acquires again once its indexer downloads.
        let mut downloading = cfg.clone();
        downloading.sources[0].options.downloads = true;
        assert!(irc.acquires(&downloading.sources) && enabled(&downloading));

        let engine = Engine::open_for_management(cfg).unwrap();
        // A lookup candidate is dropped: the indexer is not even searched.
        let candidate = crate::irc::Candidate {
            title: "Fixture.Movie.2024.1080p".into(),
            kind: "movie".into(),
            number: None,
            torrent_id: "42".into(),
        };
        let queued = engine.irc_queue_candidate(&irc, candidate).unwrap();
        assert_eq!(queued.get("queued"), Some(&Value::Bool(false)));
        assert_eq!(queued.get("ignored"), Some(&Value::Bool(true)));
        let resolved = engine.irc_resolve_pending().unwrap();
        assert_eq!(resolved.get("outcome"), Some(&Value::from("idle")));
        // Nor does a release announced for its feed reach a job.
        let release = crate::integrations::Release {
            title: "Fixture.Movie.2024.1080p".into(),
            url: "http://127.0.0.1:1/download/42".into(),
            seeders: 1,
            size: None,
            freeleech: None,
        };
        let entry = crate::integrations::FeedEntry {
            id: crate::integrations::entry_identity(None, &release),
            release,
        };
        assert_eq!(engine.feed_announce("fixture", entry).unwrap(), "ignored");
        // An announcement already recorded for a waiting job is not routed.
        let job = engine
            .submit(Request {
                kind: "movie".into(),
                title: "Fixture Movie".into(),
                year: 2024,
                season: 0,
                episode: 0,
                tmdb_id: Some(7),
                runtime_minutes: None,
                source_numbering: None,
                original_language: None,
                source_path: None,
                source_url: None,
            })
            .unwrap()
            .remove(0);
        let mut claim = crate::json::parse(
            r#"{
            "title":"Fixture.Movie.2024.1080p","media_title":"Fixture Movie",
            "kind":"movie","year":2024,"tmdb_id":"7"
        }"#,
        )
        .unwrap();
        claim.insert("info_hash", "ab".repeat(20));
        engine
            .irc_receive("local", "bot!user@fixture", "#announces", &claim)
            .unwrap();
        let report = engine.irc_route_pending().unwrap();
        assert_eq!(report.get("outcome"), Some(&Value::from("idle")));
        let current = lock(&engine.store).unwrap().get(&job.id).unwrap().unwrap();
        assert!(current.irc_origin.is_none() && current.download_id.is_none());
    }
}
