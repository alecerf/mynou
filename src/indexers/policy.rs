//! Private checked source policy. Cookies and credential values are never persisted.
use super::{Authentication, Options, Source};
use crate::{
    Result,
    config::Config,
    engine::{Engine, lock},
    json::{self, Value},
    requesters::{digest, valid_digest, valid_id},
    store,
};
use std::{
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
mod storage;
fn text(v: &Value, k: &str) -> Result<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("Indexer policy: invalid {k}"))
}
fn num(v: &Value, k: &str) -> Result<u64> {
    v.get(k)
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .ok_or_else(|| format!("Indexer policy: invalid {k}"))
}
impl Options {
    fn auth_binding(&self) -> Value {
        match &self.authentication {
            Authentication::None => Value::Null,
            Authentication::Basic {
                username_env,
                password_env,
            } => Value::Array(vec![
                "basic".into(),
                username_env.clone().into(),
                password_env.clone().into(),
            ]),
            Authentication::Bearer { token_env } => {
                Value::Array(vec!["bearer".into(), token_env.clone().into()])
            }
            Authentication::Form(f) => Value::Array(vec![
                "form".into(),
                f.login_url.clone().into(),
                f.username_env.clone().into(),
                f.password_env.clone().into(),
                f.username_field.clone().into(),
                f.password_field.clone().into(),
                f.cookie_name.clone().into(),
                f.max_age_secs.to_string().into(),
            ]),
        }
    }
    pub(super) fn binding(&self, source: &Source) -> String {
        let mut parts = vec![
            source.name.clone().into(),
            source.kind.clone().into(),
            source.url.clone().into(),
            source.api_key_env.clone().into(),
            self.min_interval_ms.to_string().into(),
            self.auth_binding(),
        ];
        // Only a mapped source binds its mapping, so earlier bindings stay valid.
        if !self.mapping.canonical().is_empty() {
            parts.push(self.mapping.canonical().into());
        }
        digest(json::stringify(&Value::Array(parts)).as_bytes())
    }
    pub(super) fn identity(&self, source: &Source) -> String {
        self.id.clone().unwrap_or_else(|| self.binding(source))
    }
    pub(crate) fn effective_enabled(&self) -> bool {
        if self.policy_initialized.load(Ordering::Acquire) {
            self.policy_enabled.load(Ordering::Acquire)
        } else {
            self.enabled
        }
    }
    fn publish(&self, r: &Record) {
        if r.action == "reset_session" {
            self.reset_pending.store(true, Ordering::Release);
        }
        self.policy_enabled.store(r.enabled, Ordering::Release);
        self.generation.store(r.revision, Ordering::Release);
        self.policy_initialized.store(true, Ordering::Release);
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    id: String,
    binding: String,
    enabled: bool,
    /// The `enabled` setting this policy last applied. Policies stored before
    /// it was recorded have none.
    configured: Option<bool>,
    revision: u64,
    action: String,
    at: u64,
}
impl Record {
    fn to_json(&self) -> Value {
        let mut v = Value::object();
        v.insert("id", self.id.clone());
        v.insert("binding", self.binding.clone());
        v.insert("enabled", self.enabled);
        if let Some(configured) = self.configured {
            v.insert("configured", configured);
        }
        v.insert("revision", self.revision.to_string());
        v.insert("action", self.action.clone());
        v.insert("at", self.at.to_string());
        v
    }
    fn from_json(v: &Value) -> Result<Self> {
        crate::numbering::only(
            v,
            &[
                "id",
                "binding",
                "enabled",
                "configured",
                "revision",
                "action",
                "at",
            ],
        )?;
        let r = Self {
            id: text(v, "id")?,
            binding: text(v, "binding")?,
            enabled: v
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("Indexer policy: invalid enabled")?,
            configured: match v.get("configured") {
                None => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => return Err("Indexer policy: invalid configured".into()),
            },
            revision: num(v, "revision")?,
            action: text(v, "action")?,
            at: num(v, "at")?,
        };
        if !valid_id(&r.id)
            || !valid_digest(&r.binding)
            || r.revision == 0
            || !matches!(
                r.action.as_str(),
                "initial" | "enable" | "pause" | "reset_session" | "probe"
            )
        {
            return Err("Indexer policy: invalid record".into());
        }
        Ok(r)
    }
}
/// The policy a source's `enabled` setting calls for, when it differs from the
/// stored one. A new source starts from the setting. Afterwards the setting
/// wins only when it changed since the policy last applied it, so an operator
/// pause or enable outlives restarts until the setting itself changes.
fn settled(stored: Option<&Record>, source: &Source, at: u64) -> Result<Option<Record>> {
    let wanted = source.options.enabled;
    let Some(row) = stored else {
        return Ok(Some(Record {
            id: source.options.identity(source),
            binding: source.options.binding(source),
            enabled: wanted,
            configured: Some(wanted),
            revision: 1,
            action: "initial".into(),
            at,
        }));
    };
    if row.configured == Some(wanted) {
        return Ok(None);
    }
    // A policy stored before the setting was recorded last applied its own state.
    let applied = row.configured.unwrap_or(row.enabled);
    let mut next = row.clone();
    next.configured = Some(wanted);
    if applied != wanted && row.enabled != wanted {
        next.enabled = wanted;
        next.revision = row
            .revision
            .checked_add(1)
            .ok_or("Indexer policy: revision overflow")?;
        next.action = if wanted { "enable" } else { "pause" }.into();
        next.at = at;
    }
    Ok(Some(next))
}
pub(crate) struct SourceStore {
    storage: storage::Storage,
    read_only: bool,
}
impl SourceStore {
    pub(crate) fn storage(&self) -> crate::json::Value {
        self.storage.report()
    }
    pub(crate) fn backlog(&self) -> Value {
        self.storage.backlog()
    }
    fn row(&mut self, id: &str) -> Result<Record> {
        self.storage
            .row(id)?
            .ok_or_else(|| "Indexer policy: source not configured".into())
    }
    pub(crate) fn authorization(&mut self, id: &str) -> Result<(bool, u64)> {
        let row = self.row(id)?;
        Ok((row.enabled, row.revision))
    }
    pub(crate) fn open(dir: &Path, config: &Config, read_only: bool) -> Result<Self> {
        let mut store = Self {
            storage: storage::Storage::open(dir, read_only)?,
            read_only,
        };
        let mut configured = std::collections::BTreeSet::new();
        for source in &config.sources {
            let id = source.options.identity(source);
            if !configured.insert(id.clone()) {
                return Err("Indexer policy: duplicate configured source ID".into());
            }
            if store
                .storage
                .row(&id)?
                .is_some_and(|r| r.binding != source.options.binding(source))
            {
                return Err("Indexer policy: source binding changed; use a new stable ID".into());
            }
        }
        Ok(store)
    }
    fn configured(&mut self, source: &Source) -> Result<Record> {
        let id = source.options.identity(source);
        if !self.read_only {
            return self.row(&id);
        }
        // A read-only engine reports the policy a writable start would apply.
        let stored = self.storage.row(&id)?;
        match settled(stored.as_ref(), source, 0)? {
            Some(row) => Ok(row),
            None => stored.ok_or_else(|| "Indexer policy: source not configured".into()),
        }
    }
    pub(crate) fn initialize(&mut self, config: &Config) -> Result<()> {
        self.storage.initialize()?;
        if self.read_only {
            return Ok(());
        }
        for source in &config.sources {
            let id = source.options.identity(source);
            let stored = self.storage.row(&id)?;
            if let Some(row) = settled(stored.as_ref(), source, store::now())? {
                self.storage.commit(row)?;
            }
            source.options.publish(&self.row(&id)?);
        }
        Ok(())
    }
    /// Applies a changed `enabled` setting of a running source as a start
    /// would: the setting wins only when it changed since the policy last
    /// applied it. The new state when the policy changed.
    pub(crate) fn settle_configured(&mut self, source: &Source) -> Result<Option<bool>> {
        if self.read_only {
            return Ok(None);
        }
        let id = source.options.identity(source);
        let stored = self.storage.row(&id)?;
        let Some(row) = settled(stored.as_ref(), source, store::now())? else {
            return Ok(None);
        };
        let changed = stored
            .as_ref()
            .is_none_or(|stored| stored.enabled != row.enabled);
        self.storage.commit(row.clone())?;
        source.options.publish(&row);
        Ok(changed.then_some(row.enabled))
    }
    fn guard(&mut self, row: &Record, action: &str) -> Result<String> {
        let (identity, sequence) = self.storage.guard()?;
        let mut scope = row.to_json();
        scope.insert("action", action);
        scope.insert("store", digest(&identity));
        scope.insert("sequence", sequence.to_string());
        Ok(digest(json::stringify(&scope).as_bytes()))
    }
}
#[derive(Clone, Debug)]
pub struct ControlRequest {
    pub action: String,
    pub apply: bool,
    pub plan_id: Option<String>,
}
impl ControlRequest {
    pub fn from_json(v: &Value) -> Result<Self> {
        crate::numbering::only(v, &["action", "apply", "plan_id"])?;
        let q = Self {
            action: text(v, "action")?,
            apply: match v.get("apply") {
                None => false,
                Some(Value::Bool(b)) => *b,
                _ => return Err("Indexer policy: invalid apply flag".into()),
            },
            plan_id: match v.get("plan_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                _ => return Err("Indexer policy: invalid guard".into()),
            },
        };
        q.validate()?;
        Ok(q)
    }
    pub fn validate(&self) -> Result<()> {
        if !matches!(
            self.action.as_str(),
            "enable" | "pause" | "reset_session" | "probe"
        ) || self.plan_id.as_ref().is_some_and(|s| !valid_digest(s))
            || (self.apply && self.plan_id.is_none())
        {
            return Err("Indexer policy: invalid guarded control".into());
        }
        Ok(())
    }
    pub fn to_json(&self) -> Value {
        let mut v = Value::object();
        v.insert("action", self.action.clone());
        v.insert("apply", self.apply);
        v.insert(
            "plan_id",
            self.plan_id.clone().map_or(Value::Null, Value::from),
        );
        v
    }
}
impl Engine {
    pub fn indexers(&self) -> Result<Value> {
        let mut s = lock(&self.indexer_store)?;
        let config = self.config();
        let mut report = super::report(&config.sources);
        if let Some(Value::Array(rows)) = report.get_mut("sources") {
            for v in rows {
                let id = text(v, "id")?;
                let source = config
                    .sources
                    .iter()
                    .find(|source| source.options.identity(source) == id)
                    .ok_or("Indexer policy: source not configured")?;
                let r = s.configured(source)?;
                v.insert("enabled", r.enabled);
                v.insert("policy_revision", r.revision.to_string());
                v.insert("last_action", r.action.clone());
            }
        }
        Ok(report)
    }
    pub fn indexer_control(&self, id: &str, q: &ControlRequest) -> Result<Value> {
        q.validate()?;
        if !valid_id(id) {
            return Err("Indexer policy: invalid source ID".into());
        }
        let config = self.config();
        let source = config
            .sources
            .iter()
            .find(|s| s.options.identity(s) == id)
            .ok_or("Indexer policy: source not configured")?;
        let mut store = lock(&self.indexer_store)?;
        let r = store.configured(source)?;
        if (q.action == "enable" && r.enabled)
            || (q.action == "pause" && !r.enabled)
            || (q.action == "probe" && !r.enabled)
        {
            return Err("Indexer policy: action does not apply to the current state".into());
        }
        let guard = store.guard(&r, &q.action)?;
        let mut report = Value::object();
        report.insert("id", id);
        report.insert("name", crate::integrations::report_text(&source.name, 128));
        report.insert("action", q.action.clone());
        report.insert("plan_id", guard.clone());
        report.insert("applied", false);
        report.insert("enabled", r.enabled);
        if !q.apply {
            return Ok(report);
        }
        if self.read_only || self.stopped.load(Ordering::Acquire) {
            return Err("Indexer policy: application requires the running service".into());
        }
        if q.plan_id.as_deref() != Some(&guard) {
            return Err("Indexer policy: review is stale; preview again".into());
        }
        let mut row = r;
        row.revision = row
            .revision
            .checked_add(1)
            .ok_or("Indexer policy: revision overflow")?;
        row.action = q.action.clone();
        row.at = crate::store::now();
        if q.action == "enable" {
            row.enabled = true
        }
        if q.action == "pause" {
            row.enabled = false
        }
        if let Err(error) = store.storage.commit(row.clone()) {
            // A failed persistence response can mean the control committed. Fence
            // configured runtime callers too; only reopen may restore policy.
            for configured in &config.sources {
                configured
                    .options
                    .policy_enabled
                    .store(false, Ordering::Release);
                configured
                    .options
                    .generation
                    .fetch_xor(u64::MAX, Ordering::AcqRel);
                configured
                    .options
                    .policy_initialized
                    .store(true, Ordering::Release);
            }
            return Err(error);
        }
        source.options.publish(&row);
        if q.action == "pause" {
            lock(&self.feed_store)?.suspend(id)?;
        }
        drop(store);
        report.insert("applied", true);
        report.insert("enabled", row.enabled);
        if q.action == "probe" {
            let request = crate::store::Request {
                kind: "movie".into(),
                title: "Mynou source health probe".into(),
                year: 0,
                season: 0,
                episode: 0,
                tmdb_id: None,
                runtime_minutes: None,
                source_numbering: None,
                original_language: None,
                source_path: None,
                source_url: None,
            };
            let ok = crate::integrations::probe_source(
                source,
                &request,
                Instant::now() + Duration::from_secs(5),
            );
            report.insert("probe_success", ok);
        }
        Ok(report)
    }
}
