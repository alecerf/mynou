//! Exclusions in `exclusions.idx`: films, series, seasons and episodes Mynou
//! never acquires, whoever asks for them.
//!
//! An exclusion names a catalog identity: a film or a series by its TMDB
//! identity, a season or an episode of a series by its catalog numbering. A
//! series covers every season and episode, those not aired yet included; a
//! season covers its episodes. Every way in is held back: friends'
//! watchlists, followed series, the owner's own requests, season packs,
//! upgrades, feeds and IRC. An exclusion never deletes, moves or pauses
//! anything: a request that has not started is cancelled, one that already
//! drives a transfer is held where it is and never imported, and lifting the
//! exclusion brings both back.
//!
//! The store has its own lock, taken last, like title profiles: callers may
//! hold requester or job locks while they ask whether a request is excluded.
//! Every exclusion is also kept in memory, since workers ask on every claim.
use crate::{
    Result,
    crypto::random_bytes,
    engine::{Engine, lock},
    inventory::{Change, Index, Key, MAX_PAGE_ROWS, Query},
    json::{self, Value},
    numbering::only,
    requesters::LedgerRead,
    store::{Job, Request, reject_symlinks, sync_directory},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Exclusions retained in one store.
pub const MAX_EXCLUSIONS: u64 = 100_000;
/// Titles one control request may add or lift.
pub const MAX_ITEMS: usize = 200;
/// Every refusal of an excluded title starts with this; the API answers 409.
pub const REFUSED: &str = "Excluded:";
/// The last error of a request an exclusion cancelled. Lifting the
/// exclusion requeues exactly these requests.
pub const CANCELLED: &str = "Excluded: cancelled until the exclusion is lifted";
const INDEX: &str = "exclusions.idx";
const STAGING: &str = "exclusions.idx.staging";
const FORMAT: &[u8] = b"mynou-exclusions/1";
const HEADER: Key = [0; 64];
/// Present from a change until every request reflects it.
const UNSETTLED: Key = marker(1);
const T_EXCLUSION: u8 = 0x10;
const MAX_TITLE: usize = 512;
const MAX_SEASON: u32 = 9999;
const MAX_EPISODE: u32 = 99_999;
const ADD_FIELDS: (&[&str], &str) = (
    &["kind", "tmdb_id", "season", "episode", "title", "year"],
    "Exclusion: an item to add holds kind, tmdb_id, season, episode, title and year only",
);
const LIFT_FIELDS: (&[&str], &str) = (
    &["kind", "tmdb_id", "season", "episode"],
    "Exclusion: an item to lift holds kind, tmdb_id, season and episode only",
);

const fn marker(table: u8) -> Key {
    let mut key = [0; 64];
    key[0] = table;
    key
}

/// Whether an error is the refusal of an excluded title.
pub fn refused(error: &str) -> bool {
    error.starts_with(REFUSED)
}

/// The HTTP status of a failed API call: 409 for an excluded title.
pub fn status(error: &str) -> u16 {
    if refused(error) { 409 } else { 400 }
}

fn valid_tmdb(id: u64) -> bool {
    id != 0 && id <= 9_007_199_254_740_991
}

/// What an exclusion covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Movie,
    Series,
    Season,
    Episode,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Season => "season",
            Self::Episode => "episode",
        }
    }
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "movie" => Self::Movie,
            "series" => Self::Series,
            "season" => Self::Season,
            "episode" => Self::Episode,
            _ => return None,
        })
    }
    fn article(self) -> &'static str {
        match self {
            Self::Movie => "a movie",
            Self::Series => "a series",
            Self::Season => "a season",
            Self::Episode => "an episode",
        }
    }
}

/// The catalog identity an exclusion names. A film or a series has neither
/// season nor episode; a season has its number, 0 for the specials; an
/// episode has both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Scope {
    pub kind: Kind,
    pub tmdb_id: u64,
    pub season: u32,
    pub episode: u32,
}

impl Scope {
    pub fn movie(tmdb_id: u64) -> Self {
        Self {
            kind: Kind::Movie,
            tmdb_id,
            season: 0,
            episode: 0,
        }
    }
    pub fn series(tmdb_id: u64) -> Self {
        Self {
            kind: Kind::Series,
            tmdb_id,
            season: 0,
            episode: 0,
        }
    }
    pub fn season(tmdb_id: u64, season: u32) -> Self {
        Self {
            kind: Kind::Season,
            tmdb_id,
            season,
            episode: 0,
        }
    }
    pub fn episode(tmdb_id: u64, season: u32, episode: u32) -> Self {
        Self {
            kind: Kind::Episode,
            tmdb_id,
            season,
            episode,
        }
    }

    /// The exclusions that would cover a request, widest first: its film, or
    /// its series, season and episode. Episodes and season packs carry the
    /// TMDB identity of their series. A request without one is never covered.
    pub fn covering(request: &Request) -> Vec<Self> {
        let Some(id) = request.tmdb_id.filter(|id| valid_tmdb(*id)) else {
            return Vec::new();
        };
        match request.kind.as_str() {
            "movie" => vec![Self::movie(id)],
            "episode" => vec![
                Self::series(id),
                Self::season(id, request.season),
                Self::episode(id, request.season, request.episode),
            ],
            "series" if request.season != 0 => {
                vec![Self::series(id), Self::season(id, request.season)]
            }
            "series" => vec![Self::series(id)],
            _ => Vec::new(),
        }
    }

    fn validate(&self) -> Result<()> {
        let numbers = match self.kind {
            Kind::Movie | Kind::Series => self.season == 0 && self.episode == 0,
            Kind::Season => self.season <= MAX_SEASON && self.episode == 0,
            Kind::Episode => self.season <= MAX_SEASON && (1..=MAX_EPISODE).contains(&self.episode),
        };
        if valid_tmdb(self.tmdb_id) && numbers {
            Ok(())
        } else {
            Err("Exclusion: invalid title".into())
        }
    }

    /// Reads `kind`, `tmdb_id`, `season` and `episode`; the caller decides
    /// which other fields the object may hold. A season or an episode number
    /// on a kind that has none is refused, as is a missing one.
    pub fn from_json(v: &Value) -> Result<Self> {
        let kind = v
            .get("kind")
            .and_then(Value::as_str)
            .and_then(Kind::parse)
            .ok_or("Exclusion: kind must be movie, series, season or episode")?;
        let tmdb_id = v
            .get("tmdb_id")
            .and_then(Value::as_u64)
            .filter(|id| valid_tmdb(*id))
            .ok_or("Exclusion: tmdb_id must be a positive TMDB identity")?;
        let season = match (kind, v.get("season")) {
            (Kind::Movie | Kind::Series, None) => 0,
            (Kind::Movie | Kind::Series, Some(_)) => {
                return Err(format!("Exclusion: {} takes no season", kind.article()));
            }
            (_, None) => {
                return Err(format!(
                    "Exclusion: {} needs its season number",
                    kind.article()
                ));
            }
            (_, Some(number)) => number
                .as_u64()
                .filter(|n| *n <= u64::from(MAX_SEASON))
                .ok_or("Exclusion: season must be a number from 0 to 9999")?
                as u32,
        };
        let episode = match (kind, v.get("episode")) {
            (Kind::Episode, None) => {
                return Err("Exclusion: an episode needs its episode number".into());
            }
            (Kind::Episode, Some(number)) => number
                .as_u64()
                .filter(|n| (1..=u64::from(MAX_EPISODE)).contains(n))
                .ok_or("Exclusion: episode must be a number from 1 to 99999")?
                as u32,
            (_, None) => 0,
            (_, Some(_)) => {
                return Err(format!(
                    "Exclusion: only an episode takes an episode number, not {}",
                    kind.article()
                ));
            }
        };
        let scope = Self {
            kind,
            tmdb_id,
            season,
            episode,
        };
        scope.validate()?;
        Ok(scope)
    }

    fn insert(&self, v: &mut Value) {
        v.insert("kind", self.kind.name());
        v.insert("tmdb_id", Value::Number(self.tmdb_id as f64));
        if matches!(self.kind, Kind::Season | Kind::Episode) {
            v.insert("season", self.season);
        }
        if self.kind == Kind::Episode {
            v.insert("episode", self.episode);
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = Value::object();
        self.insert(&mut v);
        v
    }

    /// Films first, then each series with its seasons and episodes.
    fn key(&self) -> Key {
        let mut key = [0; 64];
        key[0] = T_EXCLUSION;
        key[1] = if self.kind == Kind::Movie { 1 } else { 2 };
        key[2..10].copy_from_slice(&self.tmdb_id.to_be_bytes());
        key[10] = match self.kind {
            Kind::Movie | Kind::Series => 0,
            Kind::Season => 1,
            Kind::Episode => 2,
        };
        key[11..15].copy_from_slice(&self.season.to_be_bytes());
        key[15..19].copy_from_slice(&self.episode.to_be_bytes());
        key
    }

    fn from_key(key: &Key) -> Result<Self> {
        let invalid = || "Exclusion storage: invalid key".to_owned();
        if key[0] != T_EXCLUSION || key[19..].iter().any(|byte| *byte != 0) {
            return Err(invalid());
        }
        let kind = match (key[1], key[10]) {
            (1, 0) => Kind::Movie,
            (2, 0) => Kind::Series,
            (2, 1) => Kind::Season,
            (2, 2) => Kind::Episode,
            _ => return Err(invalid()),
        };
        let scope = Self {
            kind,
            tmdb_id: u64::from_be_bytes(key[2..10].try_into().map_err(|_| invalid())?),
            season: u32::from_be_bytes(key[11..15].try_into().map_err(|_| invalid())?),
            episode: u32::from_be_bytes(key[15..19].try_into().map_err(|_| invalid())?),
        };
        scope.validate().map_err(|_| invalid())?;
        Ok(scope)
    }

    /// `kind:tmdb_id`, with `:season` and `:episode` where they apply: the
    /// cursor of a page.
    pub fn cursor(&self) -> String {
        match self.kind {
            Kind::Movie | Kind::Series => format!("{}:{}", self.kind.name(), self.tmdb_id),
            Kind::Season => format!("season:{}:{}", self.tmdb_id, self.season),
            Kind::Episode => format!("episode:{}:{}:{}", self.tmdb_id, self.season, self.episode),
        }
    }

    fn parse_cursor(text: &str) -> Result<Self> {
        let invalid = || "Exclusion: invalid page cursor".to_owned();
        let parts: Vec<_> = text.split(':').collect();
        let number = |part: &str| -> Result<u64> {
            if part.is_empty() || part.len() > 16 || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            part.parse().map_err(|_| invalid())
        };
        let kind = Kind::parse(parts[0]).ok_or_else(invalid)?;
        let expected = match kind {
            Kind::Movie | Kind::Series => 2,
            Kind::Season => 3,
            Kind::Episode => 4,
        };
        if parts.len() != expected {
            return Err(invalid());
        }
        let small =
            |part: &str| -> Result<u32> { u32::try_from(number(part)?).map_err(|_| invalid()) };
        let scope = Self {
            kind,
            tmdb_id: number(parts[1])?,
            season: if expected > 2 { small(parts[2])? } else { 0 },
            episode: if expected > 3 { small(parts[3])? } else { 0 },
        };
        scope.validate().map_err(|_| invalid())?;
        Ok(scope)
    }
}

/// A short text without control characters, trimmed, at most 512 bytes.
fn clean_title(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    let text = text.trim();
    text[..text.floor_char_boundary(MAX_TITLE)]
        .trim()
        .to_owned()
}

fn valid_title(text: &str) -> bool {
    text.len() <= MAX_TITLE && !text.chars().any(char::is_control) && text.trim() == text
}

/// One exclusion: what it covers, the title it was shown with, and when it
/// was added. The title is for people only; matching uses the identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exclusion {
    pub scope: Scope,
    pub title: String,
    pub year: u32,
    pub created_at: u64,
}

impl Exclusion {
    pub fn to_json(&self) -> Value {
        let mut v = self.scope.to_json();
        v.insert("title", self.title.clone());
        v.insert("year", self.year);
        v.insert("created_at", self.created_at.to_string());
        v
    }

    fn from_json(v: &Value) -> Result<Self> {
        only(
            v,
            &[
                "kind",
                "tmdb_id",
                "season",
                "episode",
                "title",
                "year",
                "created_at",
            ],
        )
        .map_err(|_| "Exclusion storage: unknown field")?;
        Ok(Self {
            scope: Scope::from_json(v).map_err(|_| "Exclusion storage: invalid title")?,
            title: v
                .get("title")
                .and_then(Value::as_str)
                .filter(|title| valid_title(title))
                .ok_or("Exclusion storage: invalid title text")?
                .into(),
            year: v
                .get("year")
                .and_then(Value::as_u64)
                .filter(|year| *year <= 9999)
                .ok_or("Exclusion storage: invalid year")? as u32,
            created_at: v
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|text| text.parse().ok())
                .ok_or("Exclusion storage: invalid timestamp")?,
        })
    }

    /// How people read what is excluded, such as `season 2 of Some Show`.
    pub fn describe(&self) -> String {
        let name = if self.title.is_empty() {
            format!("TMDB {}", self.scope.tmdb_id)
        } else {
            self.title.clone()
        };
        match self.scope.kind {
            Kind::Movie => format!("the film {name}"),
            Kind::Series => format!("the series {name}"),
            Kind::Season if self.scope.season == 0 => format!("the specials of {name}"),
            Kind::Season => format!("season {} of {name}", self.scope.season),
            Kind::Episode => format!("{name} S{:02}E{:02}", self.scope.season, self.scope.episode),
        }
    }
}

/// The refusal of an owner's request for an excluded title.
pub(crate) fn refusal(exclusion: &Exclusion) -> String {
    format!(
        "{REFUSED} {} is on the exclusion list; lift its exclusion to get it",
        exclusion.describe()
    )
}

/// Every exclusion, as requests are checked against them. Cloning shares it.
#[derive(Clone, Debug, Default)]
pub struct Set(Arc<BTreeMap<Scope, Exclusion>>);

impl Set {
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn get(&self, scope: &Scope) -> Option<&Exclusion> {
        self.0.get(scope)
    }
    /// Every exclusion, films first, then series, seasons and episodes.
    pub fn iter(&self) -> impl Iterator<Item = &Exclusion> {
        self.0.values()
    }
    /// The exclusion that covers a request, the widest first.
    pub fn covering(&self, request: &Request) -> Option<&Exclusion> {
        if self.0.is_empty() {
            return None;
        }
        Scope::covering(request)
            .iter()
            .find_map(|scope| self.0.get(scope))
    }
    /// The exclusion that covers a job: its own request, and for a file that
    /// holds several episodes, any one of them, since the file is imported
    /// whole.
    pub fn job(&self, job: &Job) -> Option<&Exclusion> {
        if self.0.is_empty() {
            return None;
        }
        if let Some(found) = self.covering(&job.request) {
            return Some(found);
        }
        let file = job.shared_file.as_ref()?;
        (file.first_episode..=file.last_episode).find_map(|episode| {
            [
                Scope::series(file.tmdb_id),
                Scope::season(file.tmdb_id, file.season),
                Scope::episode(file.tmdb_id, file.season, episode),
            ]
            .iter()
            .find_map(|scope| self.0.get(scope))
        })
    }
}

/// Whether a request already drives a transfer, or replaces a file shared
/// with other episodes: an exclusion leaves it, and its transfer, where they
/// are, and it is never claimed while excluded.
pub(crate) fn holds_transfer(job: &Job) -> bool {
    job.download_id.is_some()
        || job.shared_file.is_some()
        || job.irc_origin.is_some()
        || job.shared_upgrade.is_some()
}

/// A request an exclusion cancelled, which lifting it brings back.
fn lifted(job: &Job) -> bool {
    job.state == "cancelled" && job.last_error.as_deref() == Some(CANCELLED)
}

fn exists(path: &Path) -> Result<bool> {
    reject_symlinks(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("Exclusion storage: cannot inspect storage path".into()),
    }
}

/// Rows of every exclusion, or of one film or series with its seasons and
/// episodes.
fn range(title: Option<&Scope>, after: Option<Key>, limit: usize) -> Query {
    let (start, end) = match title {
        Some(title) => {
            let start = title.key();
            let mut end = start;
            end[2..10].copy_from_slice(&(title.tmdb_id + 1).to_be_bytes());
            (start, end)
        }
        None => (marker(T_EXCLUSION), marker(T_EXCLUSION + 1)),
    };
    Query {
        start,
        end: Some(end),
        after,
        limit,
        sequence: None,
    }
}

fn decode(scope: &Scope, bytes: &[u8]) -> Result<Exclusion> {
    let exclusion = Exclusion::from_json(&json::parse(
        std::str::from_utf8(bytes).map_err(|_| "Exclusion storage: invalid UTF-8")?,
    )?)?;
    if exclusion.scope != *scope {
        return Err("Exclusion storage: exclusion differs from its key".into());
    }
    Ok(exclusion)
}

pub struct Exclusions {
    directory: PathBuf,
    index: Option<Index>,
    read_only: bool,
    set: Set,
    unsettled: bool,
}

impl Exclusions {
    /// Opens `exclusions.idx` when present and reads every exclusion; the
    /// first change creates it.
    pub fn open(directory: &Path, read_only: bool) -> Result<Self> {
        let mut store = Self {
            directory: directory.to_owned(),
            index: None,
            read_only,
            set: Set::default(),
            unsettled: false,
        };
        if !exists(&directory.join(INDEX))? {
            return Ok(store);
        }
        let mut index = Index::open(&directory.join(INDEX), read_only)?;
        if index.get(&HEADER)?.as_deref() != Some(FORMAT) {
            return Err("Exclusion storage: unsupported format".into());
        }
        store.unsettled = index.get(&UNSETTLED)?.is_some();
        let mut all = BTreeMap::new();
        let mut after = None;
        loop {
            let page = index.page(&range(None, after, MAX_PAGE_ROWS))?;
            for (key, bytes) in &page.entries {
                let scope = Scope::from_key(key)?;
                all.insert(scope, decode(&scope, bytes)?);
            }
            if all.len() as u64 > MAX_EXCLUSIONS {
                return Err("Exclusion storage: more exclusions than one store holds".into());
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        store.set = Set(Arc::new(all));
        store.index = Some(index);
        Ok(store)
    }

    /// Every exclusion, shared.
    pub fn set(&self) -> Set {
        self.set.clone()
    }

    /// Changes on every commit; zero before the store exists.
    pub fn sequence(&self) -> Result<u64> {
        self.index.as_ref().map_or(Ok(0), Index::sequence)
    }

    pub fn count(&self) -> u64 {
        self.set.len() as u64
    }

    /// Whether some request may not reflect the exclusions yet.
    pub fn unsettled(&self) -> bool {
        self.unsettled
    }

    /// Exclusions in key order after the exclusive cursor: every one, or
    /// those of one film or series (`title`, a movie or series scope).
    pub fn page(
        &mut self,
        title: Option<&Scope>,
        after: Option<&Scope>,
        limit: usize,
    ) -> Result<(Vec<Exclusion>, Option<Scope>)> {
        if limit == 0 || limit > MAX_PAGE_ROWS {
            return Err("Exclusion: page limit must be between 1 and 200".into());
        }
        let Some(index) = &mut self.index else {
            return Ok((Vec::new(), None));
        };
        let page = index.page(&range(title, after.map(Scope::key), limit))?;
        let rows = page
            .entries
            .iter()
            .map(|(key, bytes)| decode(&Scope::from_key(key)?, bytes))
            .collect::<Result<Vec<_>>>()?;
        let next = page.next.as_ref().map(Scope::from_key).transpose()?;
        Ok((rows, next))
    }

    /// Adds or lifts exclusions in one recoverable commit, which also marks
    /// the requests as not reflecting them yet.
    pub(crate) fn commit(&mut self, changes: &[(Scope, Option<Exclusion>)]) -> Result<()> {
        let mut next = (*self.set.0).clone();
        let mut batch = Vec::with_capacity(changes.len() + 1);
        for (scope, exclusion) in changes {
            match exclusion {
                Some(exclusion) => {
                    exclusion.scope.validate()?;
                    if !valid_title(&exclusion.title) || exclusion.year > 9999 {
                        return Err("Exclusion: invalid title text".into());
                    }
                    next.insert(*scope, exclusion.clone());
                    batch.push(Change::Put(
                        scope.key(),
                        json::stringify(&exclusion.to_json()).into_bytes(),
                    ));
                }
                None => {
                    if next.remove(scope).is_some() {
                        batch.push(Change::Delete(scope.key()));
                    }
                }
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        if next.len() as u64 > MAX_EXCLUSIONS {
            return Err(format!(
                "Exclusion: more than {MAX_EXCLUSIONS} exclusions; nothing was saved"
            ));
        }
        batch.push(Change::PutInline(UNSETTLED, Vec::new()));
        self.writable()?.commit(batch)?;
        self.set = Set(Arc::new(next));
        self.unsettled = true;
        Ok(())
    }

    /// Records that every request reflects the exclusions as they were at
    /// `sequence`. A change since then keeps the store unsettled.
    pub(crate) fn settled(&mut self, sequence: u64) -> Result<bool> {
        if !self.unsettled {
            return Ok(true);
        }
        if self.read_only || self.sequence()? != sequence {
            return Ok(false);
        }
        self.writable()?.commit(vec![Change::Delete(UNSETTLED)])?;
        self.unsettled = false;
        Ok(true)
    }

    fn writable(&mut self) -> Result<&mut Index> {
        if self.read_only {
            return Err("Exclusion storage is open read-only; the change was not saved".into());
        }
        if self.index.is_none() {
            self.index = Some(self.create()?);
        }
        self.index
            .as_mut()
            .ok_or_else(|| "Exclusion storage is unavailable".into())
    }

    /// Publishes a complete new index atomically; unfinished attempts are kept.
    fn create(&self) -> Result<Index> {
        let staging = self.directory.join(STAGING);
        if exists(&staging)? {
            let preserved = self.directory.join(format!(
                "exclusions.idx.abandoned-{}",
                crate::requesters::digest(&random_bytes::<16>()?)
            ));
            fs::rename(&staging, &preserved)
                .map_err(|_| "Exclusion storage: cannot preserve unfinished staging data")?;
        }
        let mut index = Index::create(&staging)?;
        index.commit(vec![Change::Put(HEADER, FORMAT.to_vec())])?;
        drop(index);
        if exists(&self.directory.join(INDEX))? {
            return Err("Exclusion storage: index appeared before promotion".into());
        }
        fs::rename(&staging, self.directory.join(INDEX))
            .map_err(|error| crate::store::storage_io("Exclusion storage", "write", &error))?;
        sync_directory(&self.directory)
            .map_err(|error| crate::store::storage_sync("Exclusion storage", &error))?;
        Index::open(&self.directory.join(INDEX), false)
    }
}

/// `after=CURSOR&limit=N&kind=movie|series&tmdb_id=N`: a page of every
/// exclusion, or of one film or one series with its seasons and episodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageQuery {
    pub title: Option<Scope>,
    pub after: Option<Scope>,
    pub limit: usize,
}

impl PageQuery {
    pub fn parse(query: &str) -> Result<Self> {
        if query.len() > 2048 {
            return Err("Exclusion: page query is too large".into());
        }
        let mut page = Self {
            title: None,
            after: None,
            limit: 100,
        };
        let mut kind = None;
        let mut tmdb_id = None;
        let mut seen = BTreeSet::new();
        for field in query.split('&').filter(|field| !field.is_empty()) {
            let (name, value) = field
                .split_once('=')
                .ok_or("Exclusion: invalid page query")?;
            if !seen.insert(name) {
                return Err("Exclusion: duplicate page field".into());
            }
            match name {
                "after" => {
                    // Clients percent-encode the cursor, `:` included.
                    let text = crate::torrent::url_decode(value)
                        .map_err(|_| "Exclusion: invalid page cursor")?;
                    page.after = Some(Scope::parse_cursor(&text)?);
                }
                "limit" => {
                    page.limit = value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=MAX_PAGE_ROWS).contains(n) && !value.starts_with('0'))
                        .ok_or("Exclusion: page limit must be between 1 and 200")?;
                }
                "kind" => {
                    kind = Some(match value {
                        "movie" => Kind::Movie,
                        "series" => Kind::Series,
                        _ => return Err("Exclusion: kind must be movie or series".into()),
                    });
                }
                "tmdb_id" => {
                    tmdb_id = Some(
                        value
                            .parse::<u64>()
                            .ok()
                            .filter(|id| valid_tmdb(*id) && !value.starts_with('0'))
                            .ok_or("Exclusion: tmdb_id must be a positive TMDB identity")?,
                    );
                }
                _ => return Err("Exclusion: unknown page field".into()),
            }
        }
        page.title = match (kind, tmdb_id) {
            (Some(kind), Some(tmdb_id)) => Some(Scope {
                kind,
                tmdb_id,
                season: 0,
                episode: 0,
            }),
            (None, None) => None,
            _ => return Err("Exclusion: give kind and tmdb_id together".into()),
        };
        Ok(page)
    }
}

/// One title to exclude, or whose exclusion to lift.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub scope: Scope,
    /// How the title is shown; Mynou fills it from what it knows when absent.
    pub title: Option<String>,
    pub year: Option<u32>,
}

/// `{"action": "add" | "remove", "items": [...]}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlRequest {
    pub add: bool,
    pub items: Vec<Item>,
}

impl ControlRequest {
    pub fn from_json(v: &Value) -> Result<Self> {
        if v.as_object().is_none() {
            return Err("Exclusion: the request must be a JSON object".into());
        }
        only(v, &["action", "items"])
            .map_err(|_| "Exclusion: a control request holds action and items only")?;
        let add = match v.get("action").and_then(Value::as_str) {
            Some("add") => true,
            Some("remove") => false,
            _ => return Err("Exclusion: action must be add or remove".into()),
        };
        let list = v
            .get("items")
            .and_then(Value::as_array)
            .ok_or("Exclusion: items must be a list of titles")?;
        if list.is_empty() || list.len() > MAX_ITEMS {
            return Err(format!(
                "Exclusion: items must hold 1 to {MAX_ITEMS} titles"
            ));
        }
        let mut seen = BTreeSet::new();
        let mut items = Vec::with_capacity(list.len());
        for item in list {
            if item.as_object().is_none() {
                return Err("Exclusion: each item must be a JSON object".into());
            }
            let (fields, message) = if add { ADD_FIELDS } else { LIFT_FIELDS };
            only(item, fields).map_err(|_| message)?;
            let scope = Scope::from_json(item)?;
            if !seen.insert(scope) {
                return Err("Exclusion: the same title is listed twice".into());
            }
            let title = match item.get("title") {
                None => None,
                Some(Value::String(text))
                    if !text.trim().is_empty()
                        && text.len() <= MAX_TITLE
                        && !text.chars().any(char::is_control) =>
                {
                    Some(text.trim().to_owned())
                }
                Some(_) => {
                    return Err("Exclusion: title must be a text of 1 to 512 bytes".into());
                }
            };
            let year = match item.get("year") {
                None => None,
                Some(year) => Some(
                    year.as_u64()
                        .filter(|year| *year <= 9999)
                        .ok_or("Exclusion: year must be a number from 0 to 9999")?
                        as u32,
                ),
            };
            items.push(Item { scope, title, year });
        }
        Ok(Self { add, items })
    }
}

/// Per exclusion, how many friends' requests it holds back, and whose.
type Held = BTreeMap<Scope, (u64, BTreeSet<String>)>;

/// What bringing the requests in line with the exclusions did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Requests that had not started, now cancelled.
    pub cancelled: u64,
    /// Requests that drive a transfer, left as they are and never imported.
    pub held: u64,
    /// Requests an exclusion had cancelled, queued again.
    pub restored: u64,
    /// Requests being worked on right now; the next pass takes them.
    pub deferred: u64,
}

impl Settled {
    pub fn to_json(&self) -> Value {
        let mut v = Value::object();
        for (name, count) in [
            ("cancelled", self.cancelled),
            ("held", self.held),
            ("restored", self.restored),
            ("deferred", self.deferred),
        ] {
            v.insert(name, Value::Number(count as f64));
        }
        v
    }
}

impl Engine {
    /// Every exclusion, for a pass that checks many requests.
    pub(crate) fn exclusion_set(&self) -> Result<Set> {
        Ok(lock(&self.exclusions)?.set())
    }

    /// The exclusion that covers a request, if any.
    pub(crate) fn excluded(&self, request: &Request) -> Result<Option<Exclusion>> {
        Ok(lock(&self.exclusions)?.set.covering(request).cloned())
    }

    /// Whether an exclusion covers a job, a shared file's other episodes included.
    pub(crate) fn excluded_job(&self, job: &Job) -> Result<bool> {
        Ok(lock(&self.exclusions)?.set.job(job).is_some())
    }

    /// Refuses an owner's request for an excluded title, with an error the
    /// API answers 409. Exclusion wins until it is lifted.
    pub(crate) fn refuse_excluded(&self, request: &Request) -> Result<()> {
        match self.excluded(request)? {
            Some(exclusion) => Err(refusal(&exclusion)),
            None => Ok(()),
        }
    }

    /// One page of exclusions, each with the friends' requests it holds back.
    pub fn exclusions(&self, query: &PageQuery) -> Result<Value> {
        let (rows, next, total, sequence) = {
            let mut store = lock(&self.exclusions)?;
            let (rows, next) =
                store.page(query.title.as_ref(), query.after.as_ref(), query.limit)?;
            (rows, next, store.count(), store.sequence()?)
        };
        let held = self.held_demands(&rows)?;
        let mut v = Value::object();
        v.insert("total", Value::Number(total as f64));
        v.insert("sequence", sequence.to_string());
        let mut listed = Vec::with_capacity(rows.len());
        for exclusion in &rows {
            let mut row = exclusion.to_json();
            row.insert("label", exclusion.describe());
            let (count, accounts) = held.get(&exclusion.scope).cloned().unwrap_or_default();
            row.insert("requests", Value::Number(count as f64));
            let accounts = accounts.into_iter().map(Value::String).collect();
            row.insert("requesters", Value::Array(accounts));
            listed.push(row);
        }
        v.insert("exclusions", Value::Array(listed));
        v.insert(
            "next",
            next.map_or(Value::Null, |scope| Value::String(scope.cursor())),
        );
        Ok(v)
    }

    /// Friends' requests each exclusion of `rows` holds back, and whose:
    /// every retained demand is read once, a page at a time.
    fn held_demands(&self, rows: &[Exclusion]) -> Result<Held> {
        let mut held: Held = rows
            .iter()
            .map(|exclusion| (exclusion.scope, (0, BTreeSet::new())))
            .collect();
        if held.is_empty() {
            return Ok(held);
        }
        let mut after = None;
        loop {
            let (page, next) = lock(&self.requester_store)?.demands_page(after, MAX_PAGE_ROWS)?;
            for demand in page {
                if demand.state == "removed" {
                    continue;
                }
                for scope in Scope::covering(&demand.request) {
                    if let Some((count, accounts)) = held.get_mut(&scope) {
                        *count += 1;
                        accounts.insert(demand.account_id.clone());
                    }
                }
            }
            match next {
                Some(key) => after = Some(key),
                None => break,
            }
        }
        Ok(held)
    }

    /// Adds or lifts exclusions at once, then brings the requests in line.
    pub fn exclusion_control(&self, request: &ControlRequest) -> Result<Value> {
        if self.read_only {
            return Err("Read-only preview cannot change exclusions".into());
        }
        let now = crate::store::now();
        // A title the request leaves out is read from what Mynou knows of it,
        // before the exclusion lock: the series and request stores come first.
        let mut known = BTreeMap::new();
        if request.add {
            for item in request.items.iter().filter(|item| item.title.is_none()) {
                known.insert(item.scope, self.known_title(&item.scope)?);
            }
        }
        let (rows, changed) = {
            let mut store = lock(&self.exclusions)?;
            let mut changes = Vec::new();
            let mut rows = Vec::with_capacity(request.items.len());
            for item in &request.items {
                let current = store.set.get(&item.scope).cloned();
                let (result, mut row) = match (request.add, current) {
                    (true, Some(existing)) => ("unchanged", existing.to_json()),
                    (true, None) => {
                        let (title, year) = match &item.title {
                            Some(title) => (title.clone(), item.year.unwrap_or(0)),
                            None => match known.remove(&item.scope).flatten() {
                                Some((title, year)) => (title, item.year.unwrap_or(year)),
                                None => (String::new(), item.year.unwrap_or(0)),
                            },
                        };
                        let exclusion = Exclusion {
                            scope: item.scope,
                            title,
                            year,
                            created_at: now,
                        };
                        let row = exclusion.to_json();
                        changes.push((item.scope, Some(exclusion)));
                        ("added", row)
                    }
                    (false, Some(existing)) => {
                        changes.push((item.scope, None));
                        ("removed", existing.to_json())
                    }
                    (false, None) => ("absent", item.scope.to_json()),
                };
                row.insert("result", result);
                rows.push(row);
            }
            store.commit(&changes)?;
            (rows, changes.len())
        };
        let settled = if changed > 0 {
            self.settle_exclusions()?
        } else {
            Settled::default()
        };
        let mut v = Value::object();
        v.insert("action", if request.add { "add" } else { "remove" });
        v.insert("applied", changed > 0);
        v.insert("changed", Value::Number(changed as f64));
        v.insert("items", Value::Array(rows));
        v.insert("requests", settled.to_json());
        Ok(v)
    }

    /// The title and year Mynou already holds for an identity: a series it
    /// tracks, else a request of the film or the episode.
    fn known_title(&self, scope: &Scope) -> Result<Option<(String, u32)>> {
        let mut request = Request {
            kind: if scope.kind == Kind::Movie {
                "movie"
            } else {
                "series"
            }
            .into(),
            title: "Excluded title".into(),
            year: 0,
            season: 0,
            episode: 0,
            source_path: None,
            source_url: None,
            tmdb_id: Some(scope.tmdb_id),
            runtime_minutes: None,
            source_numbering: None,
            original_language: None,
        };
        if scope.kind != Kind::Movie {
            let tracked = lock(&self.series_store)?
                .matching(&request)
                .ok()
                .and_then(|found| found.into_iter().next());
            if let Some(record) = tracked {
                return Ok(Some((
                    clean_title(&record.plan.request.title),
                    record.plan.request.year,
                )));
            }
            if scope.kind != Kind::Episode {
                return Ok(None);
            }
            request.kind = "episode".into();
            request.season = scope.season;
            request.episode = scope.episode;
        }
        Ok(lock(&self.store)?
            .current_media_job(&request.media_key())?
            .map(|job| (clean_title(&job.request.title), job.request.year))
            .filter(|(title, _)| !title.is_empty()))
    }

    /// Brings every request in line with the exclusions. A request one
    /// covers that has not started is cancelled, as a friend's removed
    /// request is; one that drives a transfer is left where it is, and is
    /// never claimed, so never imported, while excluded. A request an
    /// exclusion cancelled is queued again once nothing covers it. Each page
    /// of requests is read under its own lock; nothing touches a file.
    pub(crate) fn settle_exclusions(&self) -> Result<Settled> {
        let _sweep = lock(&self.exclusion_sweep)?;
        let (set, sequence) = {
            let store = lock(&self.exclusions)?;
            (store.set(), store.sequence()?)
        };
        let mut settled = Settled::default();
        let mut after: Option<String> = None;
        loop {
            let page = lock(&self.store)?.page(after.as_deref(), MAX_PAGE_ROWS)?;
            for job in &page.jobs {
                let covered = set.job(job).is_some();
                if covered && !matches!(job.state.as_str(), "ready" | "cancelled") {
                    if holds_transfer(job) {
                        settled.held += 1;
                    } else if lock(&self.store)?.exclude(&job.id, CANCELLED)?.is_some() {
                        settled.cancelled += 1;
                    } else {
                        settled.deferred += 1;
                    }
                } else if !covered && lifted(job) && self.restore_excluded(&job.id)? {
                    settled.restored += 1;
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        // Friends' requests come back, or stay back, in the same pass.
        self.requester_reconcile()?;
        if settled.deferred == 0 {
            lock(&self.exclusions)?.settled(sequence)?;
        }
        Ok(settled)
    }

    /// Queues again a request an exclusion cancelled, unless another
    /// exclusion covers it or, for a friend's request, no demand wants it.
    fn restore_excluded(&self, id: &str) -> Result<bool> {
        let mut ledger = lock(&self.requester_store)?;
        let mut store = lock(&self.store)?;
        let Some(job) = store.get(id)? else {
            return Ok(false);
        };
        if !lifted(&job)
            || lock(&self.exclusions)?.set.job(&job).is_some()
            || (job.requester.is_some()
                && !crate::requesters::engine::interest(&*ledger, &job, &self.config())?)
        {
            return Ok(false);
        }
        let restored = match store.retry(id) {
            Ok(job) => job,
            Err(error) => {
                crate::warn!(
                    "{}: its exclusion was lifted, but it stays cancelled: {error} [job {id}]",
                    job.request.title
                );
                return Ok(false);
            }
        };
        // The friend's demand that followed it no longer reads cancelled.
        if let Some(provenance) = &restored.requester
            && let Some(mut demand) = ledger.demand(&provenance.demand_id)?
            && demand.job_id.as_deref() == Some(id)
            && demand.state != "removed"
            && demand.outcome == "cancelled"
        {
            demand.outcome = "active".into();
            let mut next = ledger.state.clone();
            next.demands.insert(demand.id.clone(), demand);
            ledger.save_patch(next)?;
        }
        Ok(true)
    }

    /// Settles the exclusions after a restart or an interrupted pass.
    pub(crate) fn settle_exclusions_if_needed(&self) {
        if self.read_only {
            return;
        }
        let unsettled = match lock(&self.exclusions) {
            Ok(store) => store.unsettled(),
            Err(error) => {
                crate::error!("Exclusions: {error}");
                return;
            }
        };
        if unsettled && let Err(error) = self.settle_exclusions() {
            crate::error!("Exclusions: {error}");
        }
    }
}

#[cfg(test)]
mod tests;
