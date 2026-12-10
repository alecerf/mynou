//! Opt-in automatic cross-seed discovery. Feeds and the searches for every
//! complete transfer of the seeding set only nominate candidates. With a
//! cross-seed folder set, a candidate whose every file is one of its source's
//! is hard-linked there and added as a torrent over files on disk, which seeds
//! only once its check finds every piece; without one, it is registered
//! through the manual cross-seed path, which verifies every piece from the
//! source's files before any announce. The entries of scanned download folders
//! that no transfer holds are searched by name, and added where they are when
//! a release's files match them exactly. A candidate whose `.torrent` its
//! indexer refuses with HTTP 403 is fetched again every [`RETRY_EVERY`].
//! Discovery never copies or writes media and creates no import.
pub(crate) mod store;
#[cfg(test)]
mod tests;

use crate::{
    Result,
    config::Source,
    engine::{
        Engine, lock,
        schedule::{self, State as ScheduleState, Task},
    },
    integrations::{self, Offer},
    json::Value,
    torrent::{CandidateLayout, CrossSeedRequest, LINK_OTHER_DISK, LINK_TAKEN, ReuseSource},
};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    ffi::OsStr,
    fs,
    path::Path,
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use store::{Batch, Outcome, Provenance, Retry};

/// Completed transfers compared in one pass.
const MAX_CATALOG: usize = 50_000;
/// Candidate metainfo downloads per source and pass.
const MAX_FETCHES: usize = 8;
/// Searches per source and pass.
const MAX_SEARCHES: usize = 1;
/// Feed entries kept for one transfer until it can be compared with them.
const MAX_KEPT: usize = 50;
/// An offer this close to a transfer's payload size, with its title, year and
/// numbering, may be the same release renamed: its layout and pieces decide.
const RENAMED_SIZE_PERCENT: u64 = 5;
/// Why an indexer refuses one download, while it still answers.
const REFUSED_DOWNLOADS: &[&str] = &["Indexer: invalid download", "Indexer: response rejected"];
/// Whether an error refuses one download while the indexer still answers.
fn refused_download(error: &str) -> bool {
    REFUSED_DOWNLOADS.contains(&error) || error.starts_with(crate::indexers::LINK_REFUSED)
}
/// Why a candidate is skipped: it lacks a file, and its indexer is kept for
/// seeding and cross-seeding only.
const DOWNLOADS_OFF: &str = "downloads_off";
/// Entries of one scanned folder listed at most.
const MAX_SCANNED: usize = 10_000;
/// Files of one scanned entry counted at most; a larger entry is left out.
const MAX_ENTRY_FILES: usize = 10_000;
const PASS_INTERVAL: Duration = Duration::from_secs(60);
const REQUEST_BUDGET: Duration = Duration::from_secs(30);
const FAILURE_RETRY: Duration = Duration::from_secs(300);
/// How long a query a source refused is not sent to it again, nor a link
/// that refused a download for good fetched: the same request would be
/// refused the same way.
const REFUSED_RETRY: Duration = Duration::from_secs(86_400);
/// Refused queries remembered at most, all sources together, and as many
/// refused links. Each one cost a request, so only an unusual run of forced
/// passes comes near it.
const MAX_REFUSALS: usize = 4_096;
/// Search failures that refuse one query while the source still answers.
const REFUSED_SEARCHES: &[&str] = &["response_rejected", "parse_rejected"];
/// The status with which an indexer refuses a `.torrent` only for now: a
/// private tracker may refuse a fresh upload's to automated clients for some
/// hours. A candidate it refuses is fetched again rather than given up.
const RETRY_STATUS: u16 = 403;
/// How long after each refusal with [`RETRY_STATUS`] a candidate is fetched
/// again, for as long as its indexer answers so: six hours.
const RETRY_EVERY: u64 = 6 * 3_600;
/// Candidates waiting to be fetched again at most, all indexers together:
/// at most 512 downloads a day. Past it, a 403 gives a new candidate up as
/// any other refusal does.
const MAX_RETRIES: usize = 128;
/// The outcome reason of a candidate refused with [`RETRY_STATUS`] and
/// fetched again later; its result is `deferred`.
const RETRY_REASON: &str = "link_refused_retry";
const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "avi", "m4v", "ts", "m2ts", "wmv", "mov"];

/// Volatile schedule and last report; the durable state is in the store.
#[derive(Default)]
pub(crate) struct Runtime {
    next_feed: BTreeMap<String, Instant>,
    /// When a source whose last search failed may search again.
    next_search: BTreeMap<String, Instant>,
    /// When a source that failed while fetching a candidate again may be
    /// asked for the waiting ones again.
    next_retry: BTreeMap<String, Instant>,
    /// Until when each source's refused queries are not sent again, by
    /// their text: the same request is refused the same way, whichever
    /// transfer or search asks for it.
    refusals: BTreeMap<(String, String), Instant>,
    /// Until when each source's links that refused a download for good are
    /// not fetched again, by their SHA-1: a link carries its key, so it is
    /// never kept itself.
    links: BTreeMap<(String, [u8; 20]), Instant>,
    next_scan: Option<Instant>,
    /// When each source's feed was last read, and how that went.
    last_feed: BTreeMap<String, (u64, &'static str)>,
    /// When the scanned folders were last listed.
    last_scan_at: Option<u64>,
    /// The scanned folders' entries that no transfer held when listed.
    scanned: Vec<Scanned>,
    last_pass_at: Option<u64>,
    last_report: Option<Value>,
}
impl Runtime {
    /// Whether `indexer` refused `query` too recently to be asked again.
    fn refuses(&self, indexer: &str, query: &str, now: Instant) -> bool {
        let key = (indexer.to_owned(), query.to_owned());
        self.refusals.get(&key).is_some_and(|until| *until > now)
    }

    /// Keeps `query`, which `indexer` refused, from it for a while. Past
    /// [`MAX_REFUSALS`], the refusal that ends first is forgotten.
    fn refuse(&mut self, indexer: &str, query: &str, now: Instant) {
        let key = (indexer.to_owned(), query.to_owned());
        hold(&mut self.refusals, key, now);
    }

    /// Whether `indexer`'s link `url` refused a download for good too
    /// recently to be fetched again.
    fn refuses_link(&self, indexer: &str, url: &str, now: Instant) -> bool {
        let key = (indexer.to_owned(), crate::crypto::sha1(url.as_bytes()));
        self.links.get(&key).is_some_and(|until| *until > now)
    }

    /// Keeps `url`, a link of `indexer` that refused a download for good,
    /// from being fetched for a while. Past [`MAX_REFUSALS`] such links, the
    /// one whose wait ends first is forgotten.
    fn refuse_link(&mut self, indexer: &str, url: &str, now: Instant) {
        let key = (indexer.to_owned(), crate::crypto::sha1(url.as_bytes()));
        hold(&mut self.links, key, now);
    }
}

/// Holds `key` back for [`REFUSED_RETRY`] from `now`. Past [`MAX_REFUSALS`],
/// the key whose wait ends first is forgotten.
fn hold<K: Ord + Clone>(held: &mut BTreeMap<K, Instant>, key: K, now: Instant) {
    held.retain(|_, until| *until > now);
    if !held.contains_key(&key) && held.len() >= MAX_REFUSALS {
        let first = held
            .iter()
            .min_by_key(|(_, until)| **until)
            .map(|(key, _)| key.clone());
        if let Some(first) = first {
            held.remove(&first);
        }
    }
    held.insert(key, now + REFUSED_RETRY);
}

/// An entry of a scanned folder: a file or a folder named like a release.
#[derive(Clone, Debug)]
struct Scanned {
    /// The scanned folder, relative to the download folder.
    folder: String,
    name: String,
    /// Its bytes: the file's length, or its folder's files together.
    total: u64,
}

/// The bytes of a scanned entry's regular files. An entry holding a link or
/// a special file, or too many files, has none: it is left out.
fn entry_size(path: &Path) -> Option<u64> {
    let mut total = 0_u64;
    let mut files = 0_usize;
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path).ok()?;
        if metadata.is_file() {
            files += 1;
            total = total.saturating_add(metadata.len());
        } else if metadata.is_dir() {
            for entry in fs::read_dir(&path).ok()? {
                pending.push(entry.ok()?.path());
            }
        } else {
            return None;
        }
        if files + pending.len() > MAX_ENTRY_FILES {
            return None;
        }
    }
    Some(total)
}

/// Whether each file of the layout is in `base` with its length, as a
/// regular file, below the entry `name`: the release exactly as it is on disk.
fn on_disk(base: &Path, name: &str, layout: &CandidateLayout) -> bool {
    layout.files.iter().all(|(path, length)| {
        let first = path.components().next().map(|part| part.as_os_str());
        first == Some(OsStr::new(name))
            && fs::symlink_metadata(base.join(path))
                .is_ok_and(|file| file.is_file() && file.len() == *length)
    })
}

/// One requested pass.
#[derive(Clone, Debug, Default)]
pub struct Run {
    /// Evaluate and report without registering or remembering anything.
    pub dry_run: bool,
    /// Ignore the feed schedule and search cooldowns (rate limits still apply).
    /// A query a source refused is still not sent to it again.
    pub force: bool,
    pub indexer: Option<String>,
    /// Search only for this completed transfer.
    pub transfer: Option<String>,
}
impl Run {
    pub fn from_json(value: &Value) -> Result<Self> {
        crate::numbering::only(value, &["dry_run", "force", "indexer", "transfer"])?;
        let flag = |key: &str| match value.get(key) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            _ => Err(format!("{key} must be a boolean")),
        };
        let text = |key: &str| match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if !s.is_empty() && s.len() <= 128 => Ok(Some(s.clone())),
            _ => Err(format!("{key} must be a non-empty string")),
        };
        let transfer = text("transfer")?.map(|id| id.to_ascii_lowercase());
        if transfer.as_ref().is_some_and(|id| {
            ![40, 64].contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return Err("transfer must be a native transfer ID".into());
        }
        Ok(Self {
            dry_run: flag("dry_run")?,
            force: flag("force")?,
            indexer: text("indexer")?,
            transfer,
        })
    }
}

/// Lowercase alphanumeric words of a release or torrent name, without a
/// trailing video extension, so separators and case never decide a match.
pub(crate) fn normalize(name: &str) -> String {
    strip_video_extension(name.trim())
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The series words, season and, for a single episode, episode of a release
/// or torrent name; `None` when it names no season or several.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Numbered {
    pub(crate) series: String,
    pub(crate) season: u32,
    pub(crate) episode: Option<u32>,
}

fn season_word(word: &str) -> Option<u32> {
    let digits = word.strip_prefix('s')?;
    (!digits.is_empty() && digits.len() <= 4 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// A word that numbers an episode or a season.
fn numbering_word(word: &str) -> bool {
    crate::numbering::episode_marker(word).is_some()
        || season_word(word).is_some()
        || word
            .strip_prefix('e')
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        || (word.starts_with('s')
            && word.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
            && word.contains('e'))
}

/// Words of a name, in their original case, and where its numbering starts.
fn numbered_words(name: &str) -> Option<(Vec<&str>, usize, Numbered)> {
    let stem = strip_video_extension(name.trim());
    let original: Vec<&str> = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let words = crate::selection::tokens(stem);
    if words.len() != original.len() {
        return None;
    }
    let at = words
        .iter()
        .position(|word| numbering_word(word) || matches!(word.as_str(), "season" | "saison"))?;
    let (season, episode, consumed) =
        if let Some(number) = crate::numbering::episode_marker(&words[at]) {
            (number.season, Some(number.episode), 1)
        } else if let Some(season) = season_word(&words[at]) {
            (season, None, 1)
        } else {
            (
                crate::numbering::decimal_token(words.get(at + 1)?)?,
                None,
                2,
            )
        };
    // Another number after it: several episodes or seasons.
    if words[at + consumed..]
        .iter()
        .any(|word| numbering_word(word) || matches!(word.as_str(), "season" | "saison"))
    {
        return None;
    }
    let mut series = &words[..at];
    // A year is often left out of one name and kept in another.
    if series.len() > 1
        && series
            .last()
            .and_then(|word| crate::numbering::decimal_token(word))
            .is_some_and(|year| (1888..=2200).contains(&year))
    {
        series = &series[..series.len() - 1];
    }
    if series.is_empty() {
        return None;
    }
    Some((
        original,
        at,
        Numbered {
            series: series.join(" "),
            season,
            episode,
        },
    ))
}

pub(crate) fn numbered(name: &str) -> Option<Numbered> {
    numbered_words(name).map(|(_, _, numbered)| numbered)
}

/// A text search for every release of a season pack's season, its single
/// episodes included: the pack's title words and `S01`.
pub(crate) fn season_query(name: &str) -> Option<String> {
    let (words, at, numbered) = numbered_words(name)?;
    if numbered.episode.is_some() {
        return None;
    }
    Some(format!("{} S{:02}", words[..at].join(" "), numbered.season))
}

/// What another source keeps when it renames a release: the title words
/// before the year, numbering or resolution, the year and the numbering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Titled {
    pub(crate) title: String,
    pub(crate) year: Option<u32>,
    pub(crate) season: Option<u32>,
    pub(crate) episode: Option<u32>,
}

fn year_word(word: &str) -> Option<u32> {
    if word.len() != 4 {
        return None;
    }
    crate::numbering::decimal_token(word).filter(|year| (1888..=2200).contains(year))
}

/// `720p`, `1080i` or `2160p`.
fn resolution_word(word: &str) -> bool {
    let Some(digits) = word.strip_suffix(['p', 'i']) else {
        return false;
    };
    (3..=4).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

/// A word that numbers an episode or a season, or announces a season.
fn numbering_or_season(word: &str) -> bool {
    numbering_word(word) || matches!(word, "season" | "saison")
}

/// A word that ends a title: a year, a numbering or a resolution.
fn ends_title(word: &str) -> bool {
    year_word(word).is_some() || numbering_or_season(word) || resolution_word(word)
}

/// Words of a name, in their original case, where its title ends, and its
/// title; `None` when it names several episodes or seasons.
fn titled_words(name: &str) -> Option<(Vec<&str>, usize, Titled)> {
    let stem = strip_video_extension(name.trim());
    let original: Vec<&str> = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let words = crate::selection::tokens(stem);
    if words.len() != original.len() {
        return None;
    }
    // The first word always belongs to the title, even a number.
    let end = (1..words.len()).find(|&at| ends_title(&words[at]))?;
    let number = if words.iter().any(|word| numbering_or_season(word)) {
        Some(numbered(name)?)
    } else {
        None
    };
    let titled = Titled {
        title: words[..end].join(" "),
        year: year_word(&words[end]),
        season: number.as_ref().map(|n| n.season),
        episode: number.and_then(|n| n.episode),
    };
    Some((original, end, titled))
}

pub(crate) fn titled(name: &str) -> Option<Titled> {
    titled_words(name).map(|(_, _, titled)| titled)
}

/// A text search for the other names of a movie or a single episode: its
/// title with its year, or with its season and episode. A season pack has its
/// season query instead.
pub(crate) fn title_query(name: &str) -> Option<String> {
    let (words, end, titled) = titled_words(name)?;
    let title = words[..end].join(" ");
    let query = match (titled.season, titled.episode, titled.year) {
        (Some(season), Some(episode), _) => format!("{title} S{season:02}E{episode:02}"),
        (None, None, Some(_)) => format!("{title} {}", words[end]),
        _ => return None,
    };
    (normalize(&query) != normalize(name)).then_some(query)
}

/// A text search for a name as it is: its words, in their order and case.
/// Dots, underscores, brackets, quotes and the other ASCII punctuation only
/// separate words, since a search engine may read them as its own syntax and
/// refuse the query. A hyphen stays inside a word, as in `WEB-DL`, but never
/// starts or ends one: in front, it would exclude the word. `None` when no
/// word is left.
pub(crate) fn name_query(name: &str) -> Option<String> {
    let separates = |c: char| c.is_whitespace() || (c.is_ascii_punctuation() && c != '-');
    let words: Vec<&str> = strip_video_extension(name.trim())
        .split(separates)
        .map(|word| word.trim_matches('-'))
        .filter(|word| !word.is_empty())
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// `query` cut to at most `max` characters between two words, keeping its
/// leading words: the title, then the year or numbering, and so on. A search
/// for fewer words only finds more releases, which matching still sorts by
/// title, numbering, size and layout. `None` when even the first word is
/// longer; without a bound, the query as it is.
pub(crate) fn shortened(mut query: String, max: Option<usize>) -> Option<String> {
    let Some((cut, _)) = max.and_then(|max| query.char_indices().nth(max)) else {
        return Some(query);
    };
    let end = if query[cut..].starts_with(char::is_whitespace) {
        cut
    } else {
        query[..cut].rfind(char::is_whitespace)?
    };
    let end = query[..end].trim_end().len();
    query.truncate(end);
    (!query.is_empty()).then_some(query)
}

/// What a search key's query is made of, as the log names it.
fn query_kind(key: &str) -> &'static str {
    if key.starts_with("scan/") {
        "scanned entry"
    } else if key.ends_with("#season") {
        "season"
    } else if key.ends_with("#title") {
        "title"
    } else {
        "name"
    }
}

/// The log line of a search the source refused: the query as sent, how long
/// it is and what it was made from; never the request's URL, which holds the
/// source's API key.
fn refusal_line(indexer: &str, code: &str, key: &str, query: &str) -> String {
    let (kind, length) = (query_kind(key), query.chars().count());
    format!(
        "Cross-seed search refused ({indexer}, {code}): \
         {kind} query {query:?}, {length} characters"
    )
}

/// Whether two names may be one release: the same title and numbering, and
/// the same year when both state one.
pub(crate) fn resembles(a: &Titled, b: &Titled) -> bool {
    a.title == b.title
        && a.season == b.season
        && a.episode == b.episode
        && (a.year.is_none() || b.year.is_none() || a.year == b.year)
}

/// Whether an advertised size is close enough to a payload size.
pub(crate) fn near(size: u64, total: u64) -> bool {
    size.abs_diff(total).saturating_mul(100) <= total.saturating_mul(RENAMED_SIZE_PERCENT)
}

fn strip_video_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, extension))
            if VIDEO_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known)) =>
        {
            stem
        }
        _ => name,
    }
}

/// Original source indices for each candidate file, in candidate order, or
/// `None` for a missing small file to download. Equal lengths are required;
/// file names, then paths below the root, break ties. Anything still
/// ambiguous is refused rather than guessed. Video is never missing, at least
/// one file is reused and the missing files hold at most `limit` bytes.
pub(crate) fn map_files(
    source: &ReuseSource,
    candidate: &CandidateLayout,
    limit: u64,
) -> std::result::Result<Vec<Option<usize>>, &'static str> {
    let below_root = |path: &Path| path.components().skip(1).collect::<std::path::PathBuf>();
    let mut used = BTreeSet::new();
    let mut mapping = Vec::with_capacity(candidate.files.len());
    let mut missing = 0_u64;
    for (path, length) in &candidate.files {
        let sized: Vec<_> = source
            .files
            .iter()
            .filter(|file| file.2 == *length && !used.contains(&file.0))
            .collect();
        let pick = match sized.as_slice() {
            [] if crate::torrent::downloadable_extra(path) => {
                missing = missing.saturating_add(*length);
                mapping.push(None);
                continue;
            }
            [] => return Err("layout_mismatch"),
            [only] => *only,
            _ => {
                let named: Vec<_> = sized
                    .iter()
                    .filter(|file| file.1.file_name() == path.file_name())
                    .collect();
                match named.as_slice() {
                    [only] => **only,
                    _ => {
                        let placed: Vec<_> = sized
                            .iter()
                            .filter(|file| below_root(&file.1) == below_root(path))
                            .collect();
                        match placed.as_slice() {
                            [only] => **only,
                            _ => return Err("ambiguous_layout"),
                        }
                    }
                }
            }
        };
        used.insert(pick.0);
        mapping.push(Some(pick.0));
    }
    if !mapping.iter().any(Option::is_some) {
        return Err("layout_mismatch");
    }
    if missing > limit {
        return Err("too_much_missing");
    }
    Ok(mapping)
}

/// [`map_files`] for a source that never downloads: every file of the
/// candidate must be one of the source's, so nothing is left to download.
pub(crate) fn map_every_file(
    source: &ReuseSource,
    candidate: &CandidateLayout,
) -> std::result::Result<Vec<Option<usize>>, &'static str> {
    let mapping = map_files(source, candidate, u64::MAX)?;
    if mapping.contains(&None) {
        return Err(DOWNLOADS_OFF);
    }
    Ok(mapping)
}

/// A transfer known by its title.
struct TitledSource {
    /// Its normalized name, a key of [`Catalog::by_name`].
    name: String,
    id: String,
    titled: Titled,
}

/// Completed transfers grouped by normalized name.
struct Catalog {
    by_name: BTreeMap<String, Vec<ReuseSource>>,
    /// Season packs by series words and season: their normalized names and IDs.
    packs: BTreeMap<(String, u32), Vec<(String, String)>>,
    /// Transfers by title words, for releases another source renamed.
    by_title: BTreeMap<String, Vec<TitledSource>>,
    /// Newest first, so recent completions are searched before older ones.
    order: Vec<(String, String)>,
    truncated: bool,
    /// Scanned entries no transfer held, searched after the transfers.
    scanned: Vec<Scanned>,
}
impl Catalog {
    fn get(&self, name: &str, id: &str) -> Option<&ReuseSource> {
        self.by_name
            .get(name)
            .and_then(|group| group.iter().find(|s| s.id == id))
    }
}

#[derive(Default)]
struct Tally {
    offers: u32,
    unmatched: u32,
    deferred: u32,
    fetched: u32,
    added: u32,
    skipped: u32,
    rejected: u32,
    would_add: u32,
    searches: u32,
    /// Waiting candidates whose time had come, taken up in this pass.
    retried: u32,
}
impl Tally {
    fn to_json(&self) -> Value {
        let mut v = Value::object();
        for (k, n) in [
            ("offers", self.offers),
            ("unmatched", self.unmatched),
            ("deferred", self.deferred),
            ("metainfo_fetched", self.fetched),
            ("added", self.added),
            ("skipped", self.skipped),
            ("rejected", self.rejected),
            ("would_add", self.would_add),
            ("searches", self.searches),
            ("retried", self.retried),
        ] {
            v.insert(k, n);
        }
        v
    }
}

/// What happened to one offer.
enum Verdict {
    /// Not a candidate of any completed transfer; remembered silently.
    Unmatched,
    /// Retry in a later pass, once this transfer can be compared with it.
    Deferred(Option<String>),
    /// Stop this source for the pass; the offer is retried later.
    SourceFailed,
    /// Its link waits to be fetched again: settled without a request.
    Waiting,
    /// Its indexer refused its metainfo, with the status of the answer if
    /// one came; `retry` is what waits if it is fetched again.
    Refused {
        status: Option<u16>,
        retry: Box<Retry>,
    },
    Done {
        result: &'static str,
        reason: &'static str,
        source: Option<String>,
        candidate: Option<String>,
    },
}

struct Context<'a> {
    source: &'a Source,
    indexer: String,
    trigger: &'static str,
    run: &'a Run,
    fetches: usize,
    searches: usize,
    last_request: Option<Instant>,
    /// Candidates added or proposed in this pass, so repeats cost nothing.
    nominated: BTreeSet<String>,
    /// Keys of feed entries kept in this pass, compared from the next one.
    kept: BTreeSet<String>,
    /// The SHA-1 of this source's links that wait to be fetched again: no
    /// other offer fetches one meanwhile.
    waiting: BTreeSet<[u8; 20]>,
    /// Candidates waiting to be fetched again, all sources together, those
    /// of this pass included.
    retry_total: usize,
    /// The waiting candidate fetched again now.
    retrying: Option<Retry>,
}

/// Why a candidate's metainfo was not downloaded.
enum Unfetched {
    /// The source failed: it is left alone for the pass.
    Failed,
    /// The link waits to be fetched again: nothing is asked meanwhile.
    Waiting,
    /// The source refused this download, with the status of its answer if
    /// one came.
    Refused(Option<u16>),
}

/// What waits if `offer`, refused now, is fetched again: found by `cx`'s
/// trigger, for the transfer `only` or the scanned entry `scanned`, matching
/// `source` when refused.
fn retry_of(
    cx: &Context,
    offer: &Offer,
    only: Option<&str>,
    scanned: Option<&Scanned>,
    source: Option<&str>,
) -> Box<Retry> {
    let now = crate::store::now();
    Box::new(Retry {
        indexer: cx.indexer.clone(),
        offer: offer.clone(),
        trigger: cx.trigger.to_owned(),
        only: only.map(str::to_owned),
        scanned: scanned.map(|entry| (entry.folder.clone(), entry.name.clone(), entry.total)),
        source_transfer_id: source.map(str::to_owned),
        attempts: 1,
        first_at: now,
        next_at: now.saturating_add(RETRY_EVERY),
    })
}

/// The log line of a candidate that stops waiting after its indexer refused
/// it with [`RETRY_STATUS`] `attempts` times: how it ended, never its link.
fn retry_line(indexer: &str, ended: &str, detail: &str, attempts: u32) -> String {
    let downloads = if attempts == 1 {
        "download"
    } else {
        "downloads"
    };
    format!(
        "Cross-seed candidate {ended} ({indexer}, {detail}) after {attempts} {downloads} \
         refused with HTTP {RETRY_STATUS}"
    )
}

/// A refused metainfo download. A [`RETRY_STATUS`] makes the candidate wait
/// to be fetched again [`RETRY_EVERY`] later, as long as fewer than
/// [`MAX_RETRIES`] wait or it already did; any other refusal gives it up as
/// before, and so does a 403 past the bound.
fn refused(cx: &mut Context, status: Option<u16>, mut retry: Retry, batch: &mut Batch) -> Verdict {
    let previous = cx.retrying.take();
    let again =
        status == Some(RETRY_STATUS) && (previous.is_some() || cx.retry_total < MAX_RETRIES);
    if let Some(previous) = &previous {
        retry.attempts = previous.attempts.saturating_add(1);
        retry.first_at = previous.first_at;
    }
    let source = retry.source_transfer_id.clone();
    if !cx.run.dry_run {
        let link = (cx.indexer.clone(), retry.offer.url.clone());
        if again {
            cx.retry_total += usize::from(previous.is_none());
            cx.waiting
                .insert(crate::crypto::sha1(retry.offer.url.as_bytes()));
            batch.retries.insert(link, Some(retry));
        } else if let Some(previous) = previous {
            batch.retries.insert(link, None);
            let detail = status.map_or_else(|| "refused".to_owned(), |code| format!("HTTP {code}"));
            let line = retry_line(&cx.indexer, "given up", &detail, previous.attempts);
            crate::info!("{line}");
        }
    }
    let (result, reason) = if again {
        ("deferred", RETRY_REASON)
    } else {
        ("rejected", "metainfo_unavailable")
    };
    Verdict::Done {
        result,
        reason,
        source,
        candidate: None,
    }
}

/// Keep deferred offers and the unexamined tail after a source failure.
fn unfinished_offers(
    offers: Vec<Offer>,
    mut evaluate: impl FnMut(&Offer) -> Option<bool>,
) -> (Vec<Offer>, bool) {
    let mut pending = Vec::new();
    let mut offers = offers.into_iter();
    while let Some(offer) = offers.next() {
        match evaluate(&offer) {
            Some(true) => {}
            Some(false) => pending.push(offer),
            None => {
                pending.push(offer);
                pending.extend(offers);
                return (pending, true);
            }
        }
    }
    (pending, false)
}

impl Engine {
    /// Keeps cross-seeding from fetching `url`, a link of the indexer
    /// `indexer` that refused a request's download for good, for a while.
    pub(crate) fn set_aside_link(&self, indexer: &str, url: &str) {
        if let Ok(mut runtime) = lock(&self.cross_seed_runtime) {
            runtime.refuse_link(indexer, url, Instant::now());
        }
    }

    fn cross_seed_sources<'a>(
        config: &'a crate::config::Config,
        only: Option<&str>,
    ) -> Vec<(String, &'a Source)> {
        let mut sources: Vec<_> = config
            .sources
            .iter()
            .filter(|source| source.options.cross_seed.enabled)
            .map(|source| (source.options.identity(source), source))
            .filter(|(id, _)| only.is_none_or(|only| only == id))
            .collect();
        sources.sort_by(|a, b| a.0.cmp(&b.0));
        sources
    }

    fn cross_seed_catalog(&self, transfer: Option<&str>) -> Result<Catalog> {
        let client = self.native_client()?;
        let mut catalog = Catalog {
            by_name: BTreeMap::new(),
            packs: BTreeMap::new(),
            by_title: BTreeMap::new(),
            order: Vec::new(),
            truncated: false,
            scanned: Vec::new(),
        };
        let mut after = None;
        let mut count = 0_usize;
        loop {
            let (page, next) = client.reuse_sources(after.as_deref(), 200)?;
            for source in page {
                if transfer.is_some_and(|id| id != source.id) {
                    continue;
                }
                if count == MAX_CATALOG {
                    catalog.truncated = true;
                    break;
                }
                count += 1;
                let name = normalize(&source.name);
                if name.is_empty() {
                    continue;
                }
                catalog.order.push((source.id.clone(), name.clone()));
                if let Some(pack) = numbered(&source.name).filter(|n| n.episode.is_none()) {
                    catalog
                        .packs
                        .entry((pack.series, pack.season))
                        .or_default()
                        .push((name.clone(), source.id.clone()));
                }
                if let Some(titled) = titled(&source.name) {
                    catalog
                        .by_title
                        .entry(titled.title.clone())
                        .or_default()
                        .push(TitledSource {
                            name: name.clone(),
                            id: source.id.clone(),
                            titled,
                        });
                }
                catalog.by_name.entry(name).or_default().push(source);
            }
            match next {
                Some(next) if !catalog.truncated => after = Some(next),
                _ => break,
            }
        }
        catalog.order.reverse();
        Ok(catalog)
    }

    /// One bounded pass: due feeds, then pending completion searches.
    pub fn cross_seed_discover(&self, run: &Run) -> Result<Value> {
        if self.read_only || self.stopped.load(Ordering::Acquire) {
            return Err("Cross-seed discovery requires the running service".into());
        }
        let config = self.config();
        if !config.downloads_enabled || !config.downloads.seed {
            return Err(
                "Cross-seed discovery requires enabled downloads and downloads.seed".into(),
            );
        }
        let sources = Self::cross_seed_sources(&config, run.indexer.as_deref());
        if run.indexer.is_some() && sources.is_empty() {
            return Err("Cross-seed discovery is not enabled for this indexer".into());
        }
        let _pass = self
            .cross_seed_lock
            .try_lock()
            .map_err(|_| "Cross-seed discovery is already running")?;
        // The candidates of an indexer that no longer cross-seeds stop
        // waiting, so that they take no other's place.
        if !run.dry_run
            && let Ok(mut store) = lock(&self.cross_seed_store)
        {
            let known: BTreeSet<String> = Self::cross_seed_sources(&config, None)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            let mut batch = Batch::default();
            for retry in store.retries().unwrap_or_default() {
                if !known.contains(&retry.indexer) {
                    batch.retries.insert((retry.indexer, retry.offer.url), None);
                }
            }
            let _ = store.commit(batch);
        }
        let mut catalog = self.cross_seed_catalog(run.transfer.as_deref())?;
        if run.transfer.is_some() && catalog.order.is_empty() {
            return Err("Cross-seed discovery needs a completed ordinary transfer".into());
        }
        // A pass for one transfer searches no scanned entry.
        if run.transfer.is_none() {
            catalog.scanned = match self.cross_seed_scan(run)? {
                Some(entries) => entries,
                None => lock(&self.cross_seed_runtime)?.scanned.clone(),
            };
        }
        let mut reports = Vec::new();
        for (indexer, source) in sources {
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            reports.push(self.cross_seed_source(source, indexer, &catalog, run));
        }
        let mut report = Value::object();
        report.insert("dry_run", run.dry_run);
        report.insert("completed_transfers", catalog.order.len() as u32);
        report.insert("scanned_entries", catalog.scanned.len() as u32);
        report.insert("catalog_truncated", catalog.truncated);
        report.insert("indexers", Value::Array(reports));
        if !run.dry_run
            && let Ok(mut runtime) = lock(&self.cross_seed_runtime)
        {
            runtime.last_pass_at = Some(crate::store::now());
            runtime.last_report = Some(report.clone());
        }
        Ok(report)
    }

    /// Lists the scanned folders once their interval has passed, or on a
    /// forced pass: their entries that no transfer holds. `None` when they
    /// are not listed in this pass.
    fn cross_seed_scan(&self, run: &Run) -> Result<Option<Vec<Scanned>>> {
        let folders = &self.config().cross_seed_folders;
        let Some(interval) = folders.scan_interval_secs else {
            return Ok(None);
        };
        let now = Instant::now();
        let due = lock(&self.cross_seed_runtime)?
            .next_scan
            .is_none_or(|at| at <= now);
        if folders.scan.is_empty() || !(due || run.force) {
            return Ok(None);
        }
        let client = self.native_client()?;
        let mut scanned = Vec::new();
        for folder in &folders.scan {
            let base = self.config().downloads.data_dir.join(folder);
            // A missing folder, or one reached through a link, holds nothing.
            if crate::store::reject_symlinks(&base).is_err() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&base) else {
                continue;
            };
            let held = client.held_names(folder)?;
            let mut names: Vec<String> = entries
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| !name.starts_with('.') && !held.contains(OsStr::new(name)))
                .collect();
            names.sort();
            names.truncate(MAX_SCANNED);
            for name in names {
                if let Some(total) = entry_size(&base.join(&name)).filter(|total| *total > 0) {
                    scanned.push(Scanned {
                        folder: folder.clone(),
                        name,
                        total,
                    });
                }
            }
        }
        if !run.dry_run {
            let mut runtime = lock(&self.cross_seed_runtime)?;
            runtime.next_scan = Some(now + Duration::from_secs(interval));
            runtime.last_scan_at = Some(crate::store::now());
            runtime.scanned = scanned.clone();
        }
        Ok(Some(scanned))
    }

    fn cross_seed_source(
        &self,
        source: &Source,
        indexer: String,
        catalog: &Catalog,
        run: &Run,
    ) -> Value {
        let settings = source.options.cross_seed;
        let mut tally = Tally::default();
        let mut batch = Batch::default();
        let mut cx = Context {
            source,
            indexer: indexer.clone(),
            trigger: "feed",
            run,
            fetches: 0,
            searches: 0,
            last_request: None,
            nominated: BTreeSet::new(),
            kept: BTreeSet::new(),
            waiting: BTreeSet::new(),
            retry_total: 0,
            retrying: None,
        };
        // The candidates waiting to be fetched again: no other offer fetches
        // their links meanwhile.
        let retries = lock(&self.cross_seed_store).and_then(|mut store| store.retries());
        let mut retries = retries.ok();
        if let Some(retries) = &mut retries {
            cx.retry_total = retries.len();
            retries.retain(|retry| retry.indexer == indexer);
            cx.waiting = retries
                .iter()
                .map(|retry| crate::crypto::sha1(retry.offer.url.as_bytes()))
                .collect();
        }
        let now = Instant::now();
        let feed_due = settings.feed
            && run.transfer.is_none()
            && (run.force
                || lock(&self.cross_seed_runtime)
                    .ok()
                    .and_then(|runtime| runtime.next_feed.get(&indexer).copied())
                    .is_none_or(|at| at <= now));
        // Unread, they would be fetched as new: the source waits for the
        // next pass.
        let loaded = retries.is_some();
        let mut feed = if !loaded {
            "storage_failed"
        } else if feed_due {
            self.cross_seed_feed(&mut cx, catalog, &mut batch, &mut tally)
        } else {
            "not_due"
        };
        if feed_due && loaded && !run.dry_run {
            let wait = if feed == "ok" {
                Duration::from_secs(settings.interval_secs)
            } else {
                FAILURE_RETRY.min(Duration::from_secs(settings.interval_secs))
            };
            if let Ok(mut runtime) = lock(&self.cross_seed_runtime) {
                runtime.next_feed.insert(indexer.clone(), now + wait);
                let read = (crate::store::now(), feed);
                runtime.last_feed.insert(indexer.clone(), read);
            }
        }
        // After a failed search the source rests, as after a failed feed
        // read, instead of being asked again on every pass.
        let search_due = run.force
            || lock(&self.cross_seed_runtime)
                .ok()
                .and_then(|runtime| runtime.next_search.get(&indexer).copied())
                .is_none_or(|at| at <= now);
        // The waiting candidates that are due, after the feed, as a pass
        // that compares every transfer only. They keep their own times,
        // even in a forced pass.
        let retry_due = lock(&self.cross_seed_runtime)
            .ok()
            .and_then(|runtime| runtime.next_retry.get(&indexer).copied())
            .is_none_or(|at| at <= now);
        if let Some(retries) = retries
            && matches!(feed, "ok" | "not_due")
            && retry_due
            && !run.dry_run
            && run.transfer.is_none()
            && !self.cross_seed_retries(&mut cx, catalog, retries, &mut batch, &mut tally)
            && let Ok(mut runtime) = lock(&self.cross_seed_runtime)
        {
            let until = Instant::now() + FAILURE_RETRY;
            runtime.next_retry.insert(indexer.clone(), until);
        }
        let search = if !loaded {
            "storage_failed"
        } else if !settings.search || feed == "stopped" {
            "disabled"
        } else if !search_due {
            "not_due"
        } else {
            cx.trigger = "completion";
            let search = self.cross_seed_searches(&mut cx, catalog, &mut batch, &mut tally);
            if !run.dry_run
                && !matches!(search, "ok" | "pending")
                && let Ok(mut runtime) = lock(&self.cross_seed_runtime)
            {
                let until = Instant::now() + FAILURE_RETRY;
                runtime.next_search.insert(indexer.clone(), until);
            }
            search
        };
        tally.fetched = cx.fetches as u32;
        let recorded: Vec<Value> = batch.outcomes.iter().map(Outcome::to_json).collect();
        if !run.dry_run
            && lock(&self.cross_seed_store)
                .and_then(|mut store| store.commit(batch))
                .is_err()
        {
            feed = "storage_failed";
        }
        let mut report = Value::object();
        report.insert("id", indexer);
        report.insert("feed", feed);
        report.insert("search", search);
        for (k, v) in tally.to_json().as_object().into_iter().flatten() {
            report.insert(k.as_str(), v.clone());
        }
        report.insert("outcomes", Value::Array(recorded));
        report
    }

    /// Reads the feed once and evaluates entries not yet remembered. An entry
    /// that must wait, for its transfer's verification or for the next fetch
    /// budget, is kept for that transfer rather than left to the feed.
    fn cross_seed_feed(
        &self,
        cx: &mut Context,
        catalog: &Catalog,
        batch: &mut Batch,
        tally: &mut Tally,
    ) -> &'static str {
        let seen = match lock(&self.cross_seed_store).and_then(|mut store| store.seen(&cx.indexer))
        {
            Ok(seen) => seen,
            Err(_) => return "storage_failed",
        };
        cx.last_request = Some(Instant::now());
        let offers =
            match integrations::offers_before(cx.source, None, Instant::now() + REQUEST_BUDGET) {
                Ok(offers) => offers,
                Err(code) => return code,
            };
        let mut fresh = Vec::new();
        for offer in offers {
            if seen.contains(&offer.id) || fresh.iter().any(|known: &Offer| known.id == offer.id) {
                continue;
            }
            fresh.push(offer);
        }
        let mut remembered = Vec::new();
        let mut kept: BTreeMap<String, Vec<Offer>> = BTreeMap::new();
        let mut status = "ok";
        for offer in fresh {
            tally.offers += 1;
            let verdict = self.cross_seed_offer(cx, catalog, &offer, None);
            let waits_for = match &verdict {
                Verdict::Deferred(Some(transfer)) => Some(format!("{transfer}#feed")),
                _ => None,
            };
            match self.cross_seed_record(cx, verdict, batch, tally) {
                Some(true) => remembered.push(offer.id.clone()),
                Some(false) => {
                    let Some(key) = waits_for.filter(|_| !cx.run.dry_run) else {
                        continue;
                    };
                    let list = match kept.entry(key) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => {
                            let Ok(known) = lock(&self.cross_seed_store)
                                .and_then(|mut store| store.pending(&cx.indexer, entry.key()))
                            else {
                                status = "storage_failed";
                                break;
                            };
                            entry.insert(known.unwrap_or_default())
                        }
                    };
                    // Past the bound, the feed offers the entry again later.
                    if list.len() < MAX_KEPT {
                        remembered.push(offer.id.clone());
                        list.push(offer);
                    }
                }
                None => {
                    status = "stopped";
                    break;
                }
            }
        }
        if !cx.run.dry_run {
            if !remembered.is_empty() {
                batch.seen.insert(cx.indexer.clone(), remembered);
            }
            for (key, offers) in kept {
                cx.kept.insert(key.clone());
                batch.pending.push((cx.indexer.clone(), key, offers));
            }
        }
        status
    }

    /// Fetches again this source's candidates whose wait after a 403 is
    /// over, the longest due first, as a first attempt would: compared again
    /// with the complete transfers, or found again among the scanned
    /// entries, then fetched within the pass's budget and the indexer's
    /// pacing, cooldown and health. One that no longer matches, or is here
    /// already, stops waiting with the usual outcome; one the budget leaves
    /// out stays due. False when the source failed.
    fn cross_seed_retries(
        &self,
        cx: &mut Context,
        catalog: &Catalog,
        mut retries: Vec<Retry>,
        batch: &mut Batch,
        tally: &mut Tally,
    ) -> bool {
        let now = crate::store::now();
        retries.retain(|retry| retry.next_at <= now);
        retries.sort_by_key(|retry| retry.next_at);
        let mut failed = false;
        for retry in retries {
            if cx.fetches == MAX_FETCHES || self.stopped.load(Ordering::Acquire) {
                break;
            }
            cx.trigger = match retry.trigger.as_str() {
                "scan" => "scan",
                "completion" => "completion",
                _ => "feed",
            };
            let scanned = retry.scanned.as_ref().map(|(folder, name, _)| {
                catalog
                    .scanned
                    .iter()
                    .find(|entry| entry.folder == *folder && entry.name == *name)
            });
            let (offer, only) = (retry.offer.clone(), retry.only.clone());
            cx.retrying = Some(retry);
            let verdict = match scanned {
                // No longer listed: gone, or held by a transfer now.
                Some(None) => Verdict::Unmatched,
                Some(Some(entry)) => self.cross_seed_scan_offer(cx, entry, &offer),
                None => self.cross_seed_offer(cx, catalog, &offer, only.as_deref()),
            };
            tally.retried += 1;
            failed = self.cross_seed_record(cx, verdict, batch, tally).is_none();
            cx.retrying = None;
            if failed {
                break;
            }
        }
        cx.trigger = "feed";
        !failed
    }

    /// Searches for every complete transfer of the seeding set this source has
    /// not searched: by its name, a movie or episode by its title, and a
    /// season pack by its season for its single episodes, each query cut to
    /// the source's `max_query_chars`. Offers that match a
    /// transfer not verified yet, and feed entries kept for it, wait for its
    /// verification without holding back the other transfers' searches. The
    /// scanned entries are searched by name after the transfers.
    fn cross_seed_searches(
        &self,
        cx: &mut Context,
        catalog: &Catalog,
        batch: &mut Batch,
        tally: &mut Tally,
    ) -> &'static str {
        let now = crate::store::now();
        let max = cx.source.options.cross_seed.max_query_chars;
        for (transfer, name) in &catalog.order {
            let Some(target) = catalog.get(name, transfer) else {
                continue;
            };
            if target.paused {
                continue;
            }
            // A cross-seed linked from a transfer shares its files, and the
            // transfer's own searches already find its other releases.
            match lock(&self.cross_seed_store).and_then(|mut store| store.provenance(transfer)) {
                Ok(Some(added)) if added.source_transfer_id.is_some() => continue,
                Ok(_) => {}
                Err(_) => return "storage_failed",
            }
            // Each search within the source's length; a query of `None` only
            // compares the feed entries kept for it.
            let mut queries = Vec::new();
            for (key, query) in [
                (transfer.clone(), name_query(&target.name)),
                (format!("{transfer}#season"), season_query(&target.name)),
                (format!("{transfer}#title"), title_query(&target.name)),
            ] {
                if let Some(query) = query.and_then(|query| shortened(query, max)) {
                    queries.push((key, Some(query)));
                }
            }
            queries.push((format!("{transfer}#feed"), None));
            for (key, query) in queries {
                if cx.kept.contains(&key) {
                    continue;
                }
                let pending = match lock(&self.cross_seed_store)
                    .and_then(|mut store| store.pending(&cx.indexer, &key))
                {
                    Ok(pending) => pending,
                    Err(_) => return "storage_failed",
                };
                let kept = query.is_none();
                let offers = match (pending, query) {
                    // Compared once the transfer is verified.
                    (Some(_), _) if !target.ready => continue,
                    (Some(offers), _) => offers,
                    (None, None) => continue,
                    (None, Some(query)) => match self.cross_seed_search(cx, &key, &query, tally) {
                        Ok(Some(offers)) => offers,
                        Ok(None) => continue,
                        Err(code) => return code,
                    },
                };
                cx.trigger = if kept { "feed" } else { "completion" };
                let (pending, stopped) = unfinished_offers(offers, |offer| {
                    let verdict = self.cross_seed_offer(cx, catalog, offer, Some(transfer));
                    tally.offers += 1;
                    self.cross_seed_record(cx, verdict, batch, tally)
                });
                cx.trigger = "completion";
                let unfinished = !pending.is_empty();
                if !cx.run.dry_run {
                    if kept {
                        batch.pending.push((cx.indexer.clone(), key, pending));
                    } else {
                        batch.finish_search(&cx.indexer, &key, pending, now);
                    }
                }
                if stopped {
                    return "stopped";
                }
                // A verified transfer's offers wait only for the next fetch
                // budget; the others wait for its verification.
                if unfinished && target.ready {
                    return "pending";
                }
            }
        }
        for entry in &catalog.scanned {
            let key = format!("scan/{}/{}", entry.folder, entry.name);
            let pending = match lock(&self.cross_seed_store)
                .and_then(|mut store| store.pending(&cx.indexer, &key))
            {
                Ok(pending) => pending,
                Err(_) => return "storage_failed",
            };
            let offers = match pending {
                Some(offers) => offers,
                None => {
                    let query = name_query(&entry.name).and_then(|q| shortened(q, max));
                    let Some(query) = query else {
                        continue;
                    };
                    match self.cross_seed_search(cx, &key, &query, tally) {
                        Ok(Some(offers)) => offers,
                        Ok(None) => continue,
                        Err(code) => return code,
                    }
                }
            };
            cx.trigger = "scan";
            let (pending, stopped) = unfinished_offers(offers, |offer| {
                let verdict = self.cross_seed_scan_offer(cx, entry, offer);
                tally.offers += 1;
                self.cross_seed_record(cx, verdict, batch, tally)
            });
            cx.trigger = "completion";
            let unfinished = !pending.is_empty();
            if !cx.run.dry_run {
                batch.finish_search(&cx.indexer, &key, pending, now);
            }
            if stopped {
                return "stopped";
            }
            if unfinished {
                return "pending";
            }
        }
        "ok"
    }

    /// Searches `query` for `key` when it is due, within the pass's budget:
    /// `Ok(None)` when it is not due, `Err` with the pass's status when the
    /// search cannot be made.
    fn cross_seed_search(
        &self,
        cx: &mut Context,
        key: &str,
        query: &str,
        tally: &mut Tally,
    ) -> std::result::Result<Option<Vec<Offer>>, &'static str> {
        match self.search_due(cx, key, query, crate::store::now()) {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(_) => return Err("storage_failed"),
        }
        if cx.searches == MAX_SEARCHES || !self.space(cx) {
            return Err("pending");
        }
        cx.searches += 1;
        cx.last_request = Some(Instant::now());
        tally.searches += 1;
        let deadline = Instant::now() + REQUEST_BUDGET;
        let offers = integrations::offers_before(cx.source, Some(query), deadline);
        // A refused query is set aside, for every key that would send it:
        // sent again, it would be refused again, and the queries after it
        // would never be sent. The log says which query it was, which the
        // request's own failure cannot.
        if let Err(code) = &offers
            && REFUSED_SEARCHES.contains(code)
        {
            crate::info!("{}", refusal_line(&cx.indexer, code, key, query));
            if !cx.run.dry_run
                && let Ok(mut runtime) = lock(&self.cross_seed_runtime)
            {
                runtime.refuse(&cx.indexer, query, Instant::now());
            }
        }
        offers.map(Some)
    }

    /// Whether this source searches the key now: never searched, last
    /// searched longer ago than its search interval, or a forced pass; but
    /// not with a query the source refused lately, for this key or another.
    fn search_due(&self, cx: &Context, key: &str, query: &str, now: u64) -> Result<bool> {
        if lock(&self.cross_seed_runtime)?.refuses(&cx.indexer, query, Instant::now()) {
            return Ok(false);
        }
        if cx.run.force {
            return Ok(true);
        }
        let last = lock(&self.cross_seed_store)?.searched(&cx.indexer, key)?;
        let interval = cx.source.options.cross_seed.search_interval_secs;
        let due = |at: u64| interval.is_some_and(|secs| now >= at.saturating_add(secs));
        Ok(last.is_none_or(due))
    }

    /// Waits for the source's minimum spacing; false if the budget is too short.
    fn space(&self, cx: &Context) -> bool {
        let spacing = Duration::from_millis(cx.source.options.min_interval_ms);
        if let Some(last) = cx.last_request {
            let ready = last + spacing;
            let now = Instant::now();
            if ready > now {
                if ready - now > REQUEST_BUDGET || self.stopped.load(Ordering::Acquire) {
                    return false;
                }
                thread::sleep(ready - now);
            }
        }
        true
    }

    /// Adds the verdict to the batch. `Some(true)` remembers the offer,
    /// `Some(false)` retries it later and `None` stops the source. A refusal
    /// makes the candidate wait to be fetched again, or gives it up; a
    /// waiting candidate fetched again that ends otherwise stops waiting.
    fn cross_seed_record(
        &self,
        cx: &mut Context,
        verdict: Verdict,
        batch: &mut Batch,
        tally: &mut Tally,
    ) -> Option<bool> {
        let verdict = match verdict {
            Verdict::Refused { status, retry } => refused(cx, status, *retry, batch),
            verdict => verdict,
        };
        let ended = match &verdict {
            Verdict::Unmatched => Some(("dropped", "unmatched")),
            Verdict::Done { result, reason, .. } => Some((*result, *reason)),
            _ => None,
        };
        if let Some((result, reason)) = ended
            && let Some(retry) = cx.retrying.take()
            && !cx.run.dry_run
        {
            let link = (cx.indexer.clone(), retry.offer.url);
            batch.retries.insert(link, None);
            let line = retry_line(&cx.indexer, result, reason, retry.attempts);
            crate::info!("{line}");
        }
        match verdict {
            Verdict::Unmatched => {
                tally.unmatched += 1;
                Some(true)
            }
            Verdict::Deferred(_) => {
                tally.deferred += 1;
                Some(false)
            }
            Verdict::SourceFailed => {
                tally.deferred += 1;
                None
            }
            Verdict::Waiting => {
                tally.deferred += 1;
                Some(true)
            }
            // Turned into an outcome above.
            Verdict::Refused { .. } => Some(true),
            Verdict::Done {
                result,
                reason,
                source,
                candidate,
            } => {
                match result {
                    "added" => tally.added += 1,
                    "would_add" => tally.would_add += 1,
                    "skipped" => tally.skipped += 1,
                    "deferred" => tally.deferred += 1,
                    _ => tally.rejected += 1,
                }
                let at = crate::store::now();
                if result == "added"
                    && let Some(candidate) = &candidate
                {
                    batch.added.push(Provenance {
                        candidate_id: candidate.clone(),
                        source_transfer_id: source.clone(),
                        indexer: cx.indexer.clone(),
                        trigger: cx.trigger.into(),
                        at,
                    });
                }
                batch.outcomes.push(Outcome {
                    at,
                    indexer: cx.indexer.clone(),
                    trigger: cx.trigger.into(),
                    result: result.into(),
                    reason: reason.into(),
                    source_transfer_id: source,
                    candidate_id: candidate,
                });
                Some(true)
            }
        }
    }

    /// Evaluates one offer against the complete transfers, or only the
    /// transfer `only`.
    fn cross_seed_offer(
        &self,
        cx: &mut Context,
        catalog: &Catalog,
        offer: &Offer,
        only: Option<&str>,
    ) -> Verdict {
        let done = |result, reason, source: Option<&str>, candidate: Option<&str>| Verdict::Done {
            result,
            reason,
            source: source.map(str::to_owned),
            candidate: candidate.map(str::to_owned),
        };
        // The same release by name, and a single episode by its local
        // season pack, whose matching file it may reuse.
        let named = catalog.by_name.get(&normalize(&offer.title));
        let packs = numbered(&offer.title)
            .filter(|n| n.episode.is_some())
            .and_then(|n| catalog.packs.get(&(n.series, n.season)));
        let mut matches: Vec<(&ReuseSource, bool)> =
            named.into_iter().flatten().map(|s| (s, false)).collect();
        for (name, id) in packs.into_iter().flatten() {
            if let Some(pack) = catalog.get(name, id)
                && !matches.iter().any(|(s, _)| s.id == pack.id)
            {
                matches.push((pack, true));
            }
        }
        // The same release renamed: its title, year and numbering, and nearly
        // its size. Only a stated size admits it.
        if let (Some(size), Some(offered)) = (offer.size, titled(&offer.title)) {
            for known in catalog.by_title.get(&offered.title).into_iter().flatten() {
                if resembles(&offered, &known.titled)
                    && let Some(source) = catalog.get(&known.name, &known.id)
                    && near(size, source.total)
                    && !matches.iter().any(|(s, _)| s.id == source.id)
                {
                    matches.push((source, false));
                }
            }
        }
        matches.retain(|(s, _)| only.is_none_or(|only| s.id == only));
        let Some((first, _)) = matches.first() else {
            return Verdict::Unmatched;
        };
        // Hard links take every file from the source; a cross-seed reusing
        // the source's files in place may download small extras, unless its
        // indexer never downloads: then every file must be here already.
        let config = self.config();
        let placed = config.cross_seed_folders.folder.as_deref();
        let downloads = cx.source.options.downloads;
        let limit = match placed {
            None if downloads => config.cross_seed_missing_bytes,
            _ => 0,
        };
        let Ok(client) = self.native_client() else {
            return Verdict::SourceFailed;
        };
        if let Some(hash) = &offer.info_hash
            && (cx.nominated.contains(hash) || client.contains(hash).unwrap_or(false))
        {
            return done("skipped", "already_present", Some(&first.id), Some(hash));
        }
        // An episode is one file of its pack, plus small extras.
        let largest = matches
            .iter()
            .map(|(s, episode)| {
                if *episode {
                    s.files.iter().map(|file| file.2).max().unwrap_or(0)
                } else {
                    s.total
                }
            })
            .max()
            .unwrap_or(0);
        if offer
            .size
            .is_some_and(|size| size > largest.saturating_add(limit))
        {
            return done("skipped", "size_mismatch", Some(&first.id), None);
        }
        let usable: Vec<&ReuseSource> = matches
            .iter()
            .map(|(s, _)| *s)
            .filter(|s| s.ready && !s.paused)
            .collect();
        if usable.is_empty() {
            if matches.iter().all(|(s, _)| s.paused) {
                return done("skipped", "source_paused", Some(&first.id), None);
            }
            // Waits for the transfer's verification, as when it is loaded again.
            return Verdict::Deferred(
                matches
                    .iter()
                    .find(|(s, _)| !s.paused)
                    .map(|(s, _)| s.id.clone()),
            );
        }
        // In place, only a transfer in its own folder can lend its files.
        let own = |source: &&ReuseSource| {
            placed.is_some() || source.root == self.config().downloads.data_dir.join(&source.id)
        };
        let usable: Vec<&ReuseSource> = usable.into_iter().filter(own).collect();
        if usable.is_empty() {
            return done("skipped", "needs_cross_seed_folder", Some(&first.id), None);
        }
        if cx.fetches == MAX_FETCHES || !self.space(cx) {
            return Verdict::Deferred(Some(usable[0].id.clone()));
        }
        let metadata = match self.cross_seed_metainfo(cx, offer) {
            Ok(metadata) => metadata,
            Err(Unfetched::Failed) => return Verdict::SourceFailed,
            Err(Unfetched::Waiting) => return Verdict::Waiting,
            Err(Unfetched::Refused(status)) => {
                let retry = retry_of(cx, offer, only, None, Some(&first.id));
                return Verdict::Refused { status, retry };
            }
        };
        let layout = match crate::torrent::candidate_layout(&metadata) {
            Ok(layout) => layout,
            Err(_) => return done("rejected", "unsupported_metadata", Some(&first.id), None),
        };
        if cx.nominated.contains(&layout.id) || client.contains(&layout.id).unwrap_or(false) {
            return done(
                "skipped",
                "already_present",
                Some(&first.id),
                Some(&layout.id),
            );
        }
        let mut reason = "layout_mismatch";
        for source in usable {
            let mapped = if downloads {
                map_files(source, &layout, limit)
            } else {
                map_every_file(source, &layout)
            };
            let mapping = match mapped {
                Ok(mapping) => mapping,
                Err(why) => {
                    if why != "layout_mismatch" {
                        reason = why;
                    }
                    continue;
                }
            };
            cx.nominated.insert(layout.id.clone());
            if cx.run.dry_run {
                return done(
                    "would_add",
                    "verified_layout",
                    Some(&source.id),
                    Some(&layout.id),
                );
            }
            if let Some(folder) = placed {
                let ids = (Some(source.id.as_str()), Some(layout.id.as_str()));
                let linked =
                    client.link_cross_seed(&source.id, &metadata, &mapping, folder, !downloads);
                return match linked {
                    Ok(_) => done("added", "check_queued", ids.0, ids.1),
                    Err(error) if error == LINK_OTHER_DISK => {
                        done("skipped", "other_disk", ids.0, ids.1)
                    }
                    Err(error) if error == LINK_TAKEN => {
                        done("skipped", "path_taken", ids.0, ids.1)
                    }
                    Err(error) if error.contains("already in the client") => {
                        done("skipped", "already_present", ids.0, ids.1)
                    }
                    Err(error) if error.contains("busy") => {
                        Verdict::Deferred(Some(source.id.clone()))
                    }
                    Err(_) => done("rejected", "registration_refused", ids.0, ids.1),
                };
            }
            let request = CrossSeedRequest {
                metadata,
                mapping: Some(mapping),
                missing_limit: limit,
            };
            return match client.cross_seed(&source.id, &request) {
                Ok(_) => done(
                    "added",
                    "verification_queued",
                    Some(&source.id),
                    Some(&layout.id),
                ),
                Err(error) if error.contains("already exists") => done(
                    "skipped",
                    "already_present",
                    Some(&source.id),
                    Some(&layout.id),
                ),
                Err(error) if error.contains("fully verified") || error.contains("busy") => {
                    Verdict::Deferred(Some(source.id.clone()))
                }
                Err(_) => done(
                    "rejected",
                    "registration_refused",
                    Some(&source.id),
                    Some(&layout.id),
                ),
            };
        }
        // A candidate its indexer cannot complete is not wrong: only skipped.
        let result = if reason == DOWNLOADS_OFF {
            "skipped"
        } else {
            "rejected"
        };
        done(result, reason, Some(&first.id), Some(&layout.id))
    }

    /// Downloads an offer's metainfo within the pass's budget, unless its
    /// link waits to be fetched again and this is not that fetch.
    fn cross_seed_metainfo(
        &self,
        cx: &mut Context,
        offer: &Offer,
    ) -> std::result::Result<Vec<u8>, Unfetched> {
        let retrying = cx
            .retrying
            .as_ref()
            .is_some_and(|retry| retry.offer.url == offer.url);
        if !retrying
            && cx
                .waiting
                .contains(&crate::crypto::sha1(offer.url.as_bytes()))
        {
            return Err(Unfetched::Waiting);
        }
        // A link that refused a download for good lately would refuse again.
        if lock(&self.cross_seed_runtime)
            .is_ok_and(|runtime| runtime.refuses_link(&cx.indexer, &offer.url, Instant::now()))
        {
            return Err(Unfetched::Refused(None));
        }
        cx.fetches += 1;
        cx.last_request = Some(Instant::now());
        let deadline = Instant::now() + REQUEST_BUDGET;
        integrations::indexer_metainfo_answer(cx.source, &offer.url, deadline).map_err(
            |(error, status)| {
                if refused_download(&error) {
                    Unfetched::Refused(status)
                } else {
                    Unfetched::Failed
                }
            },
        )
    }

    /// An offer found for a scanned entry: a release of the same name whose
    /// files are all in the entry with their lengths is added where they are,
    /// to seed only once its check finds every piece.
    fn cross_seed_scan_offer(&self, cx: &mut Context, entry: &Scanned, offer: &Offer) -> Verdict {
        let done = |result, reason, candidate: Option<&str>| Verdict::Done {
            result,
            reason,
            source: None,
            candidate: candidate.map(str::to_owned),
        };
        if normalize(&offer.title) != normalize(&entry.name) {
            return Verdict::Unmatched;
        }
        if offer.size.is_some_and(|size| !near(size, entry.total)) {
            return done("skipped", "size_mismatch", None);
        }
        let Ok(client) = self.native_client() else {
            return Verdict::SourceFailed;
        };
        if let Some(hash) = &offer.info_hash
            && (cx.nominated.contains(hash) || client.contains(hash).unwrap_or(false))
        {
            return done("skipped", "already_present", Some(hash));
        }
        if cx.fetches == MAX_FETCHES || !self.space(cx) {
            return Verdict::Deferred(None);
        }
        let metadata = match self.cross_seed_metainfo(cx, offer) {
            Ok(metadata) => metadata,
            Err(Unfetched::Failed) => return Verdict::SourceFailed,
            Err(Unfetched::Waiting) => return Verdict::Waiting,
            Err(Unfetched::Refused(status)) => {
                let retry = retry_of(cx, offer, None, Some(entry), None);
                return Verdict::Refused { status, retry };
            }
        };
        let layout = match crate::torrent::candidate_layout(&metadata) {
            Ok(layout) => layout,
            Err(_) => return done("rejected", "unsupported_metadata", None),
        };
        let id = Some(layout.id.as_str());
        if cx.nominated.contains(&layout.id) || client.contains(&layout.id).unwrap_or(false) {
            return done("skipped", "already_present", id);
        }
        let base = self.config().downloads.data_dir.join(&entry.folder);
        if !on_disk(&base, &entry.name, &layout) {
            return done("rejected", "layout_mismatch", id);
        }
        cx.nominated.insert(layout.id.clone());
        if cx.run.dry_run {
            return done("would_add", "files_in_place", id);
        }
        let seed_only = !cx.source.options.downloads;
        match client.add_if_complete(&metadata, &entry.folder, seed_only) {
            Ok(_) => done("added", "check_queued", id),
            Err(error) if error.contains("already in the client") => {
                done("skipped", "already_present", id)
            }
            Err(_) => done("rejected", "registration_refused", id),
        }
    }

    /// Each source's feed for the schedule: read every interval, or five
    /// minutes after a read that failed. A feed not read since the start is
    /// read at the next pass, `next_pass`.
    pub(crate) fn cross_seed_schedule(
        &self,
        config: &crate::config::Config,
        now: u64,
        clock: Instant,
        next_pass: Option<u64>,
    ) -> Result<Vec<Task>> {
        let runtime = lock(&self.cross_seed_runtime)?;
        let mut tasks = Vec::new();
        for (id, source) in Self::cross_seed_sources(config, None) {
            let settings = source.options.cross_seed;
            let read = runtime.last_feed.get(&id);
            let task = Task::new(id.clone(), integrations::report_text(&source.name, 128))
                .every(settings.interval_secs)
                .last(
                    read.map_or(0, |(at, _)| *at),
                    read.map(|(_, outcome)| *outcome),
                );
            let task = if !settings.feed {
                task.hold(
                    ScheduleState::Off,
                    "It only searches when a transfer completes",
                )
            } else if !source.options.effective_enabled() {
                task.hold(ScheduleState::Off, "The indexer is paused or off")
            } else {
                let mut task = task;
                let next = runtime.next_feed.get(&id);
                task.next_run_at = next
                    .map(|at| schedule::unix(*at, clock, now))
                    .or(next_pass)
                    .or(Some(now));
                if read
                    .is_some_and(|(_, outcome)| !matches!(*outcome, "ok" | "pending" | "stopped"))
                {
                    task.state = ScheduleState::Backoff;
                    task.reason = Some("The last read failed".to_owned());
                }
                task
            };
            tasks.push(task);
        }
        Ok(tasks)
    }

    /// When the scanned folders are listed next, if known, and when they
    /// last were.
    pub(crate) fn cross_seed_scan_schedule(
        &self,
        now: u64,
        clock: Instant,
    ) -> Result<(Option<u64>, Option<u64>)> {
        let runtime = lock(&self.cross_seed_runtime)?;
        let next = runtime.next_scan.map(|at| schedule::unix(at, clock, now));
        Ok((next, runtime.last_scan_at))
    }

    /// Test support: moves the times of every candidate waiting to be
    /// fetched again `secs` back, as if that much time had passed. Mynou
    /// never calls it.
    #[doc(hidden)]
    pub fn cross_seed_age_retries_for_tests(&self, secs: u64) -> Result<()> {
        lock(&self.cross_seed_store)?.age_retries(secs)
    }

    /// Configuration, schedule, counters, candidates waiting to be fetched
    /// again and recent outcomes; no titles or URLs.
    pub fn cross_seed_status(&self) -> Result<Value> {
        let mut store = lock(&self.cross_seed_store)?;
        let runtime = lock(&self.cross_seed_runtime)?;
        let config = self.config();
        let mut retries = store.retries()?;
        retries.sort_by_key(|retry| retry.next_at);
        let mut indexers = Vec::new();
        for (id, source) in Self::cross_seed_sources(&config, None) {
            let settings = source.options.cross_seed;
            let mut v = Value::object();
            v.insert("id", id.clone());
            v.insert("active", source.options.effective_enabled());
            v.insert("downloads", source.options.downloads);
            v.insert("feed", settings.feed);
            v.insert(
                "interval_secs",
                Value::Number(settings.interval_secs as f64),
            );
            v.insert("search", settings.search);
            v.insert(
                "search_interval_secs",
                settings
                    .search_interval_secs
                    .map_or(Value::Null, |secs| Value::String(secs.to_string())),
            );
            v.insert(
                "max_query_chars",
                settings
                    .max_query_chars
                    .map_or(Value::Null, |chars| Value::from(chars as u32)),
            );
            v.insert("remembered_entries", store.seen(&id)?.len() as u32);
            let waiting: Vec<&Retry> = retries.iter().filter(|r| r.indexer == id).collect();
            v.insert("retries_waiting", waiting.len() as u32);
            v.insert(
                "next_retry_at",
                waiting.first().map_or(Value::Null, |retry| {
                    Value::String(retry.next_at.to_string())
                }),
            );
            v.insert(
                "next_feed_in_secs",
                runtime.next_feed.get(&id).map_or(Value::Null, |at| {
                    Value::String(
                        at.saturating_duration_since(Instant::now())
                            .as_secs()
                            .to_string(),
                    )
                }),
            );
            indexers.push(v);
        }
        let (added, total) = store.added_page(50)?;
        let mut report = Value::object();
        report.insert(
            "enabled",
            !indexers.is_empty() && config.downloads_enabled && config.downloads.seed,
        );
        report.insert("indexers", Value::Array(indexers));
        let folders = &config.cross_seed_folders;
        report.insert("hard_links", folders.folder.is_some());
        report.insert("scanned_folders", folders.scan.len() as u32);
        report.insert("scanned_entries", runtime.scanned.len() as u32);
        report.insert(
            "next_scan_in_secs",
            runtime.next_scan.map_or(Value::Null, |at| {
                let wait = at.saturating_duration_since(Instant::now());
                Value::String(wait.as_secs().to_string())
            }),
        );
        report.insert("counts", store.stats()?);
        report.insert("retries_waiting", retries.len() as u32);
        report.insert(
            "retries",
            Value::Array(retries.iter().map(Retry::to_json).collect()),
        );
        report.insert("added_total", total.to_string());
        report.insert(
            "added",
            Value::Array(added.iter().map(Provenance::to_json).collect()),
        );
        report.insert(
            "recent",
            Value::Array(store.recent()?.iter().rev().map(Outcome::to_json).collect()),
        );
        report.insert(
            "last_pass_at",
            runtime
                .last_pass_at
                .map_or(Value::Null, |at| Value::String(at.to_string())),
        );
        report.insert(
            "last_pass",
            runtime.last_report.clone().unwrap_or(Value::Null),
        );
        Ok(report)
    }
}

pub(crate) fn start(engine: &Arc<Engine>, handles: &mut Vec<JoinHandle<()>>) {
    if engine.read_only
        || !engine.config().downloads_enabled
        || !engine.config().downloads.seed
        || Engine::cross_seed_sources(&engine.config(), None).is_empty()
    {
        return;
    }
    let engine = engine.clone();
    handles.push(thread::spawn(move || {
        let mut next = Instant::now();
        while !engine.stopped.load(Ordering::Acquire) {
            if Instant::now() >= next && !engine.starting.load(Ordering::Acquire) {
                let _ = engine.cross_seed_discover(&Run::default());
                next = Instant::now() + PASS_INTERVAL;
                engine.passes.wake("cross_seed", PASS_INTERVAL);
            }
            engine.wait(1000);
        }
    }));
}
