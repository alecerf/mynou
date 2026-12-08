//! Durable per-title release profiles in `profiles.idx`, for #338.
//!
//! A binding names the selection profile of one movie or one tracked series by
//! its TMDB identity. It stores only the profile name: the profile itself comes
//! from the current configuration, so an unknown name fails selection instead
//! of silently selecting a default. Precedence is the title binding, then the
//! requester's captured profile, then the global movie or episode profile.
//!
//! The store has its own lock, taken last: callers may hold requester or job
//! locks while reading a binding, and nothing else is locked while it is held.
use crate::{
    Result,
    config::Config,
    crypto::random_bytes,
    engine::{Engine, lock},
    inventory::{Change, Index, Key, MAX_PAGE_ROWS, Query},
    json::{self, Value},
    numbering::only,
    requesters::Capture,
    selection::Profile,
    store::{Request, reject_symlinks, sync_directory},
};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Bindings retained in one store; see docs/limits.md.
pub const MAX_BINDINGS: u64 = 100_000;
const INDEX: &str = "profiles.idx";
const STAGING: &str = "profiles.idx.staging";
const FORMAT: &[u8] = b"mynou-title-profiles/1";
const HEADER: Key = [0; 64];
const T_BINDING: u8 = 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Movie,
    Series,
}

/// The catalog identity a binding applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Title {
    pub kind: Kind,
    pub tmdb_id: u64,
}

impl Title {
    /// Movies bind by their own identity; episodes and season packs by their series.
    pub fn of(request: &Request) -> Option<Self> {
        let kind = match request.kind.as_str() {
            "movie" => Kind::Movie,
            "episode" | "series" => Kind::Series,
            _ => return None,
        };
        request
            .tmdb_id
            .filter(|id| valid_tmdb(*id))
            .map(|tmdb_id| Self { kind, tmdb_id })
    }
    pub fn from_json(v: &Value) -> Result<Self> {
        let kind = match v.get("kind").and_then(Value::as_str) {
            Some("movie") => Kind::Movie,
            Some("series") => Kind::Series,
            _ => return Err("Title profile: kind must be movie or series".into()),
        };
        let tmdb_id = v
            .get("tmdb_id")
            .and_then(Value::as_u64)
            .filter(|id| valid_tmdb(*id))
            .ok_or("Title profile: invalid TMDB identity")?;
        Ok(Self { kind, tmdb_id })
    }
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            Kind::Movie => "movie",
            Kind::Series => "series",
        }
    }
    fn insert(&self, v: &mut Value) {
        v.insert("kind", self.kind_name());
        v.insert("tmdb_id", Value::Number(self.tmdb_id as f64));
    }
    fn key(&self) -> Key {
        let mut key = [0; 64];
        key[0] = T_BINDING;
        key[1] = match self.kind {
            Kind::Movie => 1,
            Kind::Series => 2,
        };
        key[2..10].copy_from_slice(&self.tmdb_id.to_be_bytes());
        key
    }
    fn from_key(key: &Key) -> Result<Self> {
        let kind = match (key[0], key[1]) {
            (T_BINDING, 1) => Kind::Movie,
            (T_BINDING, 2) => Kind::Series,
            _ => return Err("Title profile storage: invalid binding key".into()),
        };
        let mut id = [0; 8];
        id.copy_from_slice(&key[2..10]);
        let tmdb_id = u64::from_be_bytes(id);
        if !valid_tmdb(tmdb_id) || key[10..].iter().any(|b| *b != 0) {
            return Err("Title profile storage: invalid binding key".into());
        }
        Ok(Self { kind, tmdb_id })
    }
}

fn valid_tmdb(id: u64) -> bool {
    id != 0 && id <= 9_007_199_254_740_991
}

fn valid_name(name: &str) -> bool {
    crate::selection::validate_profile_name(name).is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub title: Title,
    pub profile: String,
    /// `operator`: set by an explicit change.
    pub origin: String,
    pub updated_at: u64,
}

impl Binding {
    pub fn to_json(&self) -> Value {
        let mut v = Value::object();
        self.title.insert(&mut v);
        v.insert("profile", self.profile.clone());
        v.insert("origin", self.origin.clone());
        v.insert("updated_at", self.updated_at.to_string());
        v
    }
    fn from_json(v: &Value) -> Result<Self> {
        only(v, &["kind", "tmdb_id", "profile", "origin", "updated_at"])
            .map_err(|_| "Title profile storage: unknown binding field")?;
        let binding = Self {
            title: Title::from_json(v)?,
            profile: v
                .get("profile")
                .and_then(Value::as_str)
                .filter(|name| valid_name(name))
                .ok_or("Title profile storage: invalid profile name")?
                .into(),
            origin: v
                .get("origin")
                .and_then(Value::as_str)
                .filter(|o| *o == "operator")
                .ok_or("Title profile storage: invalid origin")?
                .into(),
            updated_at: v
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(|t| t.parse().ok())
                .ok_or("Title profile storage: invalid timestamp")?,
        };
        Ok(binding)
    }
}

/// The selected profile for a request kind under a binding and requester capture.
pub(crate) fn resolve<'a>(
    config: &'a Config,
    kind: &str,
    capture: Option<&'a Capture>,
    binding: Option<&'a str>,
) -> Result<(&'a str, &'a Profile)> {
    let Some(name) = binding else {
        return match capture {
            Some(c) => Ok((&c.profile_name, &c.profile)),
            None => config
                .selection
                .profile(if kind == "series" { "episode" } else { kind }),
        };
    };
    config
        .selection
        .profiles
        .get_key_value(name)
        .map(|(name, profile)| (name.as_str(), profile))
        .ok_or_else(|| format!("Selection: unknown profile {name}"))
}

/// Points a request kind's profile slot at the bound name.
pub fn bind(config: &mut Config, kind: &str, name: &str) {
    if kind == "movie" {
        config.selection.movie_profile = name.into();
    } else {
        config.selection.episode_profile = name.into();
    }
}

pub struct TitleProfiles {
    directory: PathBuf,
    index: Option<Index>,
    read_only: bool,
}

fn exists(path: &Path) -> Result<bool> {
    reject_symlinks(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("Title profile storage: cannot inspect storage path".into()),
    }
}

impl TitleProfiles {
    /// Opens `profiles.idx` when present; the first write creates it.
    pub fn open(directory: &Path, read_only: bool) -> Result<Self> {
        let index = if exists(&directory.join(INDEX))? {
            let mut index = Index::open(&directory.join(INDEX), read_only)?;
            if index.get(&HEADER)?.as_deref() != Some(FORMAT) {
                return Err("Title profile storage: unsupported format".into());
            }
            Some(index)
        } else {
            None
        };
        Ok(Self {
            directory: directory.to_owned(),
            index,
            read_only,
        })
    }

    pub fn get(&mut self, title: &Title) -> Result<Option<Binding>> {
        let Some(index) = &mut self.index else {
            return Ok(None);
        };
        index
            .get(&title.key())?
            .map(|bytes| decode(title, &bytes))
            .transpose()
    }

    /// Changes on every commit; zero before the store exists.
    pub fn sequence(&self) -> Result<u64> {
        self.index.as_ref().map_or(Ok(0), Index::sequence)
    }

    pub fn count(&self) -> Result<u64> {
        self.index
            .as_ref()
            .map_or(Ok(0), |index| Ok(index.len()?.saturating_sub(1)))
    }

    /// Bindings in kind and TMDB order after the exclusive cursor.
    pub fn page(
        &mut self,
        after: Option<&Title>,
        limit: usize,
    ) -> Result<(Vec<Binding>, Option<Title>)> {
        if limit == 0 || limit > MAX_PAGE_ROWS {
            return Err("Title profile: page limit must be between 1 and 200".into());
        }
        let Some(index) = &mut self.index else {
            return Ok((Vec::new(), None));
        };
        let mut start = [0; 64];
        start[0] = T_BINDING;
        let mut end = [0; 64];
        end[0] = T_BINDING + 1;
        let page = index.page(&Query {
            start,
            end: Some(end),
            after: after.map(Title::key),
            limit,
            sequence: None,
        })?;
        let rows = page
            .entries
            .iter()
            .map(|(key, bytes)| decode(&Title::from_key(key)?, bytes))
            .collect::<Result<Vec<_>>>()?;
        let next = page.next.as_ref().map(Title::from_key).transpose()?;
        Ok((rows, next))
    }

    /// Replaces or removes bindings in one recoverable commit.
    pub(crate) fn commit(&mut self, changes: &[(Title, Option<Binding>)]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut added = 0_u64;
        let mut removed = 0_u64;
        let mut batch = Vec::with_capacity(changes.len());
        for (title, binding) in changes {
            let present = self.get(title)?.is_some();
            match binding {
                Some(binding) => {
                    added += u64::from(!present);
                    batch.push(Change::Put(
                        title.key(),
                        json::stringify(&binding.to_json()).into_bytes(),
                    ));
                }
                None if present => {
                    removed += 1;
                    batch.push(Change::Delete(title.key()));
                }
                None => {}
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        if (self.count()? + added).saturating_sub(removed) > MAX_BINDINGS {
            return Err(format!(
                "Title profile: more than {MAX_BINDINGS} bindings; nothing was saved"
            ));
        }
        self.writable()?.commit(batch)?;
        Ok(())
    }

    fn writable(&mut self) -> Result<&mut Index> {
        if self.read_only {
            return Err("Title profile storage is open read-only; the change was not saved".into());
        }
        if self.index.is_none() {
            self.index = Some(self.create()?);
        }
        self.index
            .as_mut()
            .ok_or_else(|| "Title profile storage is unavailable".into())
    }

    /// Publishes a complete new index atomically; unfinished attempts are kept.
    fn create(&self) -> Result<Index> {
        let staging = self.directory.join(STAGING);
        if exists(&staging)? {
            let preserved = self.directory.join(format!(
                "profiles.idx.abandoned-{}",
                crate::requesters::digest(&random_bytes::<16>()?)
            ));
            fs::rename(&staging, &preserved)
                .map_err(|_| "Title profile storage: cannot preserve unfinished staging data")?;
        }
        let mut index = Index::create(&staging)?;
        index.commit(vec![Change::Put(HEADER, FORMAT.to_vec())])?;
        drop(index);
        if exists(&self.directory.join(INDEX))? {
            return Err("Title profile storage: index appeared before promotion".into());
        }
        fs::rename(&staging, self.directory.join(INDEX))
            .map_err(|error| crate::store::storage_io("Title profile storage", "write", &error))?;
        sync_directory(&self.directory)
            .map_err(|error| crate::store::storage_sync("Title profile storage", &error))?;
        Index::open(&self.directory.join(INDEX), false)
    }
}

fn decode(title: &Title, bytes: &[u8]) -> Result<Binding> {
    let binding = Binding::from_json(&json::parse(
        std::str::from_utf8(bytes).map_err(|_| "Title profile storage: invalid UTF-8")?,
    )?)?;
    if binding.title != *title {
        return Err("Title profile storage: binding differs from its key".into());
    }
    Ok(binding)
}

/// Titles one control changes at most.
pub const MAX_CONTROL_TITLES: usize = 200;

/// One reviewed change: preview first, then apply the returned `plan_id`.
/// It names one title (`kind` and `tmdb_id`) or several (`titles`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlRequest {
    pub action: String,
    pub titles: Vec<Title>,
    pub profile: Option<String>,
    pub apply: bool,
    pub plan_id: Option<String>,
}

impl ControlRequest {
    pub fn from_json(v: &Value) -> Result<Self> {
        only(
            v,
            &[
                "action", "kind", "tmdb_id", "titles", "profile", "apply", "plan_id",
            ],
        )
        .map_err(|_| "Title profile: unknown control field")?;
        let action = v
            .get("action")
            .and_then(Value::as_str)
            .ok_or("Title profile: missing action")?
            .to_owned();
        let one = v.get("kind").is_some() || v.get("tmdb_id").is_some();
        let titles = match v.get("titles") {
            None if one => vec![Title::from_json(v)?],
            None => Vec::new(),
            Some(_) if one => {
                return Err("Title profile: give kind and tmdb_id, or titles".into());
            }
            Some(list) => {
                let list = list
                    .as_array()
                    .filter(|list| (1..=MAX_CONTROL_TITLES).contains(&list.len()))
                    .ok_or("Title profile: titles must hold 1 to 200 titles")?;
                let mut titles = Vec::with_capacity(list.len());
                for item in list {
                    only(item, &["kind", "tmdb_id"])
                        .map_err(|_| "Title profile: a title holds kind and tmdb_id only")?;
                    let title = Title::from_json(item)?;
                    if titles.contains(&title) {
                        return Err("Title profile: the same title is listed twice".into());
                    }
                    titles.push(title);
                }
                titles
            }
        };
        let profile = match v.get("profile") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) if valid_name(name) => Some(name.clone()),
            Some(_) => return Err("Title profile: invalid profile name".into()),
        };
        let apply = match v.get("apply") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or("Title profile: apply must be a boolean")?,
        };
        let plan_id = match v.get("plan_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id))
                if id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                Some(id.clone())
            }
            Some(_) => return Err("Title profile: invalid plan ID".into()),
        };
        let request = Self {
            action,
            titles,
            profile,
            apply,
            plan_id,
        };
        let named = !request.titles.is_empty();
        let valid = match request.action.as_str() {
            "set" => named && request.profile.is_some(),
            "clear" => named && request.profile.is_none(),
            _ => false,
        };
        if !valid || request.apply != request.plan_id.is_some() {
            return Err("Title profile: invalid control scope or guard".into());
        }
        Ok(request)
    }
    pub fn to_json(&self) -> Value {
        let mut v = Value::object();
        v.insert("action", self.action.clone());
        // One title keeps the shape, and so the plan, it always had.
        if let [title] = self.titles.as_slice() {
            title.insert(&mut v);
        } else if !self.titles.is_empty() {
            let titles = self.titles.iter().map(|title| {
                let mut item = Value::object();
                title.insert(&mut item);
                item
            });
            v.insert("titles", Value::Array(titles.collect()));
        }
        if let Some(profile) = &self.profile {
            v.insert("profile", profile.clone());
        }
        v.insert("apply", self.apply);
        if let Some(id) = &self.plan_id {
            v.insert("plan_id", id.clone());
        }
        v
    }
}

/// The change a request proposes; an unknown profile is refused.
fn plan(config: &Config, request: &ControlRequest) -> Result<Vec<(Title, Option<String>)>> {
    match request.action.as_str() {
        "set" => {
            let name = request.profile.clone().unwrap_or_default();
            if !config.selection.profiles.contains_key(&name) {
                return Err("Title profile: the selected profile is not configured".into());
            }
            Ok(request
                .titles
                .iter()
                .map(|title| (*title, Some(name.clone())))
                .collect())
        }
        "clear" => Ok(request.titles.iter().map(|title| (*title, None)).collect()),
        _ => Ok(Vec::new()),
    }
}

impl Engine {
    /// The binding that applies to a request, if it has a catalog identity.
    pub(crate) fn title_binding(&self, request: &Request) -> Result<Option<String>> {
        let Some(title) = Title::of(request) else {
            return Ok(None);
        };
        Ok(lock(&self.title_profiles)?.get(&title)?.map(|b| b.profile))
    }

    /// A configuration whose kind profile follows the request's title binding.
    pub(crate) fn configuration_for_request(&self, request: &Request) -> Result<Config> {
        let mut config = Config::clone(&self.config());
        if let Some(name) = self.title_binding(request)? {
            bind(&mut config, &request.kind, &name);
        }
        Ok(config)
    }

    pub fn title_profiles(&self, after: Option<&Title>, limit: usize) -> Result<Value> {
        list(
            &self.config(),
            &mut *lock(&self.title_profiles)?,
            after,
            limit,
        )
    }

    pub fn title_profile_control(&self, request: &ControlRequest) -> Result<Value> {
        if request.apply && self.read_only {
            return Err("Read-only preview cannot change title profiles".into());
        }
        control(&self.config(), &mut *lock(&self.title_profiles)?, request)
    }

    /// Gives one title its profile, as chosen when it is added: the preview
    /// and its application happen under one lock, so nothing can change between.
    pub fn bind_title_profile(&self, title: &Request, profile: &str) -> Result<()> {
        if self.read_only {
            return Err("Read-only preview cannot change title profiles".into());
        }
        let title = Title::of(title).ok_or("A quality profile needs the title's TMDB identity")?;
        let mut v = Value::object();
        v.insert("action", "set");
        title.insert(&mut v);
        v.insert("profile", profile);
        let mut request = ControlRequest::from_json(&v)?;
        let mut store = lock(&self.title_profiles)?;
        let plan = control(&self.config(), &mut store, &request)?;
        request.apply = true;
        request.plan_id = plan
            .get("plan_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        control(&self.config(), &mut store, &request).map(drop)
    }

    /// Search preview under the title binding of the request, without recording it.
    pub fn search_preview(
        &self,
        request: &Request,
        page: &crate::integrations::SearchPage,
    ) -> Result<Value> {
        self.search_preview_with(request, page, None)
    }
}

/// Search preview with an explicit binding; it records nothing.
pub fn preview(
    config: &Config,
    request: &Request,
    binding: Option<String>,
    page: &crate::integrations::SearchPage,
) -> Result<Value> {
    let mut config = config.clone();
    if let Some(name) = &binding {
        bind(&mut config, &request.kind, name);
    }
    let mut report = crate::integrations::search_report_page(&config, request, page)?;
    report.insert("title_profile", binding.map_or(Value::Null, Value::String));
    Ok(report)
}

/// The binding of a request read from a store opened without the service.
pub fn stored_binding(config: &Config, request: &Request) -> Result<Option<String>> {
    let Some(title) = Title::of(request) else {
        return Ok(None);
    };
    Ok(TitleProfiles::open(&config.store_dir, true)?
        .get(&title)?
        .map(|b| b.profile))
}

pub fn list(
    config: &Config,
    store: &mut TitleProfiles,
    after: Option<&Title>,
    limit: usize,
) -> Result<Value> {
    let (rows, next) = store.page(after, limit)?;
    let mut v = Value::object();
    v.insert("total", Value::Number(store.count()? as f64));
    v.insert("sequence", store.sequence()?.to_string());
    v.insert("movie_profile", config.selection.movie_profile.clone());
    v.insert("episode_profile", config.selection.episode_profile.clone());
    v.insert(
        "bindings",
        Value::Array(
            rows.iter()
                .map(|b| {
                    let mut v = b.to_json();
                    v.insert(
                        "resolved",
                        config.selection.profiles.contains_key(&b.profile),
                    );
                    v
                })
                .collect(),
        ),
    );
    v.insert(
        "next",
        next.map_or(Value::Null, |t| {
            Value::String(format!("{}:{}", t.kind_name(), t.tmdb_id))
        }),
    );
    Ok(v)
}

/// Previews a reviewed change, or applies it when the plan is unchanged.
pub fn control(
    config: &Config,
    store: &mut TitleProfiles,
    request: &ControlRequest,
) -> Result<Value> {
    let planned = plan(config, request)?;
    let at = crate::store::now();
    let origin = "operator";
    let mut changes = Vec::new();
    let mut rows = Vec::new();
    let mut counts = [0_u64; 4];
    for (title, proposed) in &planned {
        let current = store.get(title)?.map(|b| b.profile);
        let action = match (&current, proposed) {
            (a, b) if a == b => "unchanged",
            (None, Some(_)) => "bind",
            (Some(_), Some(_)) => "rebind",
            _ => "clear",
        };
        counts[match action {
            "unchanged" => 0,
            "bind" => 1,
            "rebind" => 2,
            _ => 3,
        }] += 1;
        let mut row = Value::object();
        title.insert(&mut row);
        row.insert(
            "current",
            current.clone().map_or(Value::Null, Value::String),
        );
        row.insert(
            "proposed",
            proposed.clone().map_or(Value::Null, Value::String),
        );
        row.insert("action", action);
        if rows.len() < MAX_PAGE_ROWS {
            rows.push(row);
        }
        if action != "unchanged" {
            changes.push((
                *title,
                proposed.as_ref().map(|profile| Binding {
                    title: *title,
                    profile: profile.clone(),
                    origin: origin.into(),
                    updated_at: at,
                }),
            ));
        }
    }
    // The guard covers the request, the stored bindings and the profiles it names.
    let mut guard = request.to_json();
    guard.insert("apply", false);
    guard.insert("plan_id", Value::Null);
    guard.insert("sequence", store.sequence()?.to_string());
    guard.insert("selection", config.selection.to_json());
    let plan_id = crate::requesters::digest(json::stringify(&guard).as_bytes());
    if request.apply {
        if request.plan_id.as_deref() != Some(&plan_id) {
            return Err("Title profile: plan changed; preview again before applying".into());
        }
        store.commit(&changes)?;
    }
    let mut v = Value::object();
    v.insert("action", request.action.clone());
    v.insert("apply", request.apply);
    v.insert("applied", request.apply && !changes.is_empty());
    v.insert("plan_id", plan_id);
    for (name, count) in ["unchanged", "bind", "rebind", "clear"].iter().zip(counts) {
        v.insert(*name, Value::Number(count as f64));
    }
    v.insert("changes", Value::Array(rows));
    v.insert(
        "effect",
        "Applies to work that has not selected a release and to later upgrade checks; \
             selected, downloading and imported releases are kept.",
    );
    Ok(v)
}

/// Parses `after=kind:tmdb_id&limit=N`; a page holds 100 bindings by default.
pub fn page(query: &str) -> Result<(Option<Title>, usize)> {
    let mut after = None;
    let mut limit = 100;
    for field in query.split('&').filter(|f| !f.is_empty()) {
        match field.split_once('=') {
            Some(("after", text)) if after.is_none() => {
                // Clients percent-encode the cursor, `:` included.
                let text = crate::torrent::url_decode(text)
                    .map_err(|_| "Title profile: invalid cursor")?;
                let (kind, id) = text
                    .split_once(':')
                    .ok_or("Title profile: invalid cursor")?;
                let mut v = Value::object();
                v.insert("kind", kind);
                v.insert(
                    "tmdb_id",
                    Value::Number(
                        id.parse::<u64>()
                            .map_err(|_| "Title profile: invalid cursor")?
                            as f64,
                    ),
                );
                after = Some(Title::from_json(&v)?);
            }
            Some(("limit", text)) => {
                limit = text
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=MAX_PAGE_ROWS).contains(n))
                    .ok_or("Title profile: page limit must be between 1 and 200")?;
            }
            _ => return Err("Title profile: invalid page query".into()),
        }
    }
    Ok((after, limit))
}

#[cfg(test)]
mod tests;
