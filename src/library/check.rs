//! The owner's check of the library for damaged files. It reads one file at
//! a time in the background, as [`crate::media::integrity`] does, and after
//! each file leaves the disk alone at least as long as the file took, so
//! imports and seeding keep most of it. A check can be cancelled, resumed
//! where it stopped, or started again; it lives as long as the service.
use super::files::{self, File, Title};
use crate::{
    Result,
    engine::{Engine, lock},
    json::Value,
    media::integrity::{self, Damage},
    store,
};
use std::{collections::BTreeMap, path::Path, time::Instant};

/// Damaged files one check lists at most; more are counted.
pub(crate) const MAX_FINDINGS: usize = 10_000;
/// The longest pause after one file.
const MAX_PAUSE_MS: u64 = 10_000;
/// Titles one check names at most.
const MAX_TITLES: usize = 200;

const LISTING: &str = "listing";
const RUNNING: &str = "running";
const CANCELLED: &str = "cancelled";
const FINISHED: &str = "finished";
const FAILED: &str = "failed";

/// A damaged file a check found.
struct Finding {
    file: File,
    damage: Damage,
    at: u64,
}

/// The library check: the last one started, running or not.
#[derive(Default)]
pub(crate) struct Check {
    /// Counts the checks started since the service started; 0 before any.
    run: u32,
    state: &'static str,
    /// The titles checked, or none for the whole library.
    titles: Vec<Title>,
    files: Vec<File>,
    /// The next file to read.
    next: usize,
    sound: u64,
    /// Files that could not be read at all, such as one that went away.
    unchecked: u64,
    last_unchecked: Option<String>,
    findings: Vec<Finding>,
    /// Damaged files past [`MAX_FINDINGS`].
    unlisted: u64,
    current: Option<String>,
    error: Option<String>,
    started_at: u64,
    finished_at: u64,
}

impl Check {
    fn active(&self) -> bool {
        matches!(self.state, LISTING | RUNNING)
    }

    fn status(&self, after: usize, limit: usize) -> Value {
        let mut value = Value::object();
        value.insert("run", self.run);
        value.insert("state", if self.run == 0 { "idle" } else { self.state });
        // One title is the scope; several are only listed in `scopes`.
        let scope = match self.titles.as_slice() {
            [title] => title_json(title),
            _ => Value::Null,
        };
        value.insert("scope", scope);
        let scopes = self.titles.iter().map(title_json).collect();
        value.insert("scopes", Value::Array(scopes));
        value.insert("files", Value::Number(self.files.len() as f64));
        value.insert("checked", Value::Number(self.next as f64));
        value.insert("sound", Value::Number(self.sound as f64));
        let damaged = self.findings.len() as u64 + self.unlisted;
        value.insert("damaged", Value::Number(damaged as f64));
        value.insert("unlisted", Value::Number(self.unlisted as f64));
        value.insert("unchecked", Value::Number(self.unchecked as f64));
        value.insert("last_unchecked", optional(&self.last_unchecked));
        value.insert("current", optional(&self.current));
        value.insert("error", optional(&self.error));
        value.insert("started_at", Value::Number(self.started_at as f64));
        value.insert(
            "finished_at",
            if self.finished_at == 0 {
                Value::Null
            } else {
                Value::Number(self.finished_at as f64)
            },
        );
        value.insert(
            "resumable",
            self.state == CANCELLED && self.next < self.files.len(),
        );
        let items = self
            .findings
            .iter()
            .enumerate()
            .skip(after)
            .take(limit)
            .map(|(index, finding)| finding_json(self.run, index, finding))
            .collect();
        value.insert("items", Value::Array(items));
        let end = after.saturating_add(limit);
        value.insert(
            "next",
            if end < self.findings.len() {
                Value::String(format!("{}.{end}", self.run))
            } else {
                Value::Null
            },
        );
        value
    }
}

fn optional(text: &Option<String>) -> Value {
    text.clone().map_or(Value::Null, Value::String)
}

pub(super) fn title_json(title: &Title) -> Value {
    let mut value = Value::object();
    value.insert("kind", title.kind.clone());
    value.insert("tmdb_id", Value::Number(title.tmdb_id as f64));
    value.insert("season", title.season.map_or(Value::Null, Value::from));
    value
}

/// A file and what it holds, with the item that asks to replace it.
pub(super) fn file_json(file: &File) -> Value {
    let mut value = Value::object();
    value.insert("path", file.path.to_string_lossy().into_owned());
    value.insert(
        "name",
        file.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    value.insert("job_id", optional(&file.job_id));
    let media = file.media.as_ref().map_or(Value::Null, |media| {
        let mut value = Value::object();
        value.insert("kind", media.kind.clone());
        value.insert("tmdb_id", Value::Number(media.tmdb_id as f64));
        value.insert("title", media.title.clone());
        value.insert("year", media.year);
        value.insert("season", media.season);
        value.insert("episode", media.episode);
        value
    });
    value.insert("media", media);
    let replace = match (&file.job_id, &file.media) {
        (Some(id), _) => {
            let mut item = Value::object();
            item.insert("job_id", id.clone());
            item
        }
        (None, Some(media)) => {
            let mut item = Value::object();
            item.insert("kind", media.kind.clone());
            item.insert("tmdb_id", Value::Number(media.tmdb_id as f64));
            item.insert("title", media.title.clone());
            item.insert("year", media.year);
            if media.kind == "episode" {
                item.insert("season", media.season);
                item.insert("episode", media.episode);
            }
            item.insert("path", file.path.to_string_lossy().into_owned());
            item
        }
        (None, None) => Value::Null,
    };
    value.insert("replace", replace);
    value
}

impl Check {
    /// Whether the check is listing the files it reads, or has a file below
    /// `folder` to read still.
    pub(super) fn reads_below(&self, folder: &Path) -> bool {
        match self.state {
            LISTING => true,
            RUNNING => {
                self.current
                    .as_deref()
                    .is_some_and(|path| Path::new(path).starts_with(folder))
                    || self
                        .files
                        .iter()
                        .skip(self.next)
                        .any(|file| file.path.starts_with(folder))
            }
            _ => false,
        }
    }

    /// Names the files below `from` by their place below `to`, the folder's
    /// new name.
    pub(super) fn moved(&mut self, from: &Path, to: &Path) {
        let findings = self.findings.iter_mut().map(|finding| &mut finding.file);
        for file in self.files.iter_mut().chain(findings) {
            if let Some(path) = crate::organizer::moved_path(&file.path, from, to) {
                file.path = path;
            }
        }
    }

    /// The damaged files found so far.
    pub(super) fn damaged(&self) -> impl Iterator<Item = &File> {
        self.findings.iter().map(|finding| &finding.file)
    }

    /// The findings whose file `keep` selects, as a page lists them.
    pub(super) fn findings_of(&self, keep: impl Fn(&File) -> bool) -> Vec<Value> {
        self.findings
            .iter()
            .enumerate()
            .filter(|(_, finding)| keep(&finding.file))
            .map(|(index, finding)| finding_json(self.run, index, finding))
            .collect()
    }

    /// The check's state, run and when it finished, for a summary.
    pub(super) fn outline(&self) -> Value {
        let mut value = Value::object();
        value.insert("run", self.run);
        value.insert("state", if self.run == 0 { "idle" } else { self.state });
        let damaged = self.findings.len() as u64 + self.unlisted;
        value.insert("damaged", Value::Number(damaged as f64));
        value.insert("whole_library", self.titles.is_empty());
        let finished = (self.finished_at != 0).then_some(self.finished_at);
        value.insert(
            "finished_at",
            finished.map_or(Value::Null, |at| Value::Number(at as f64)),
        );
        value
    }
}

fn finding_json(run: u32, index: usize, finding: &Finding) -> Value {
    let mut value = file_json(&finding.file);
    value.insert("id", format!("{run}.{index}"));
    value.insert("damage", finding.damage.to_json());
    value.insert("checked_at", Value::Number(finding.at as f64));
    value
}

/// `after=RUN.N&limit=N`: the findings after the `N`th of the check `RUN`.
fn page(query: &str, run: u32) -> Result<(usize, usize)> {
    if query.len() > 256 {
        return Err("Library check: the page query is too large".into());
    }
    let (mut after, mut limit) = (0, 50);
    for field in query.split('&').filter(|field| !field.is_empty()) {
        match field.split_once('=') {
            Some(("after", value)) => {
                let (from, index) = value
                    .split_once('.')
                    .ok_or("Library check: invalid page cursor")?;
                if from.parse::<u32>().ok() != Some(run) {
                    return Err("Library check: the cursor belongs to another check".into());
                }
                after = index
                    .parse()
                    .map_err(|_| "Library check: invalid page cursor")?;
            }
            Some(("limit", value)) => {
                limit = value
                    .parse()
                    .ok()
                    .filter(|n| (1..=200).contains(n) && !value.starts_with('0'))
                    .ok_or("Library check: page limit must be 1 to 200")?;
            }
            _ => return Err("Library check: unknown page query field".into()),
        }
    }
    Ok((after, limit))
}

/// The titles a control names: one with `kind`, several in `titles` (each
/// named as one title is), or none for the whole library.
pub(super) fn titles_of(value: &Value) -> Result<Vec<Title>> {
    let Some(list) = value.get("titles") else {
        return Ok(title_of(value)?.into_iter().collect());
    };
    if value.get("kind").is_some() {
        return Err("Library check: give kind or titles, not both".into());
    }
    let list = list
        .as_array()
        .filter(|list| (1..=MAX_TITLES).contains(&list.len()))
        .ok_or("Library check: titles must hold 1 to 200 titles")?;
    let mut titles = Vec::with_capacity(list.len());
    for item in list {
        let title = title_of(item)?.ok_or("Library check: each title needs its kind")?;
        if !titles.contains(&title) {
            titles.push(title);
        }
    }
    Ok(titles)
}

/// The title a control names: `kind` `movie` or `series`, `tmdb_id`, and a
/// `season`, a `title` and a `year` when given.
pub(super) fn title_of(value: &Value) -> Result<Option<Title>> {
    let Some(kind) = value.get("kind") else {
        if ["tmdb_id", "season", "title", "year"]
            .iter()
            .any(|key| value.get(key).is_some())
        {
            return Err("Library check: kind is required with a title".into());
        }
        return Ok(None);
    };
    let kind = match kind.as_str() {
        Some("movie") => "movie",
        Some("series") => "series",
        _ => return Err("Library check: kind must be movie or series".into()),
    };
    let tmdb_id = value
        .get("tmdb_id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or("Library check: tmdb_id must be a positive integer")?;
    let season = match value.get("season") {
        None | Some(Value::Null) => None,
        Some(season) if kind == "series" => Some(
            season
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n <= 9999)
                .ok_or("Library check: season must be 0 to 9999")?,
        ),
        Some(_) => return Err("Library check: a film has no season".into()),
    };
    let name = match value.get("title") {
        None | Some(Value::Null) => None,
        Some(title) => {
            let title = title
                .as_str()
                .filter(|title| !title.trim().is_empty() && title.len() <= 4_096)
                .ok_or("Library check: title must be a non-empty string")?;
            let year = match value.get("year") {
                None | Some(Value::Null) => 0,
                Some(year) => year
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n <= 9999)
                    .ok_or("Library check: year must be 0 to 9999")?,
            };
            Some((title.to_owned(), year))
        }
    };
    Ok(Some(Title {
        kind: kind.into(),
        tmdb_id,
        season,
        name,
    }))
}

impl Engine {
    /// The library check and one page of the damaged files it found.
    pub fn library_check(&self, query: &str) -> Result<Value> {
        let check = lock(&self.library_check)?;
        let (after, limit) = page(query, check.run)?;
        Ok(check.status(after, limit))
    }

    /// Starts, cancels or resumes the library check: `{"action": "start"}`
    /// for the whole library, with `kind`, `tmdb_id` and maybe `season` for
    /// one title, or `titles` for several; `cancel`; `resume` after a cancel.
    pub fn library_check_control(&self, value: &Value) -> Result<Value> {
        let action = value
            .get("action")
            .and_then(Value::as_str)
            .ok_or("Library check: action must be start, cancel or resume")?;
        let mut check = lock(&self.library_check)?;
        match action {
            "start" => {
                let titles = titles_of(value)?;
                if self.read_only {
                    return Err("Library check: read-only preview".into());
                }
                if check.active() {
                    return Err("Library check: a check is already running; cancel it first".into());
                }
                *check = Check {
                    run: check.run + 1,
                    state: LISTING,
                    titles,
                    started_at: store::now(),
                    ..Check::default()
                };
            }
            "cancel" => {
                if value.as_object().is_some_and(|fields| fields.len() > 1) {
                    return Err("Library check: cancel takes no other field".into());
                }
                if check.active() {
                    check.state = CANCELLED;
                    check.current = None;
                }
            }
            "resume" => {
                if value.as_object().is_some_and(|fields| fields.len() > 1) {
                    return Err("Library check: resume takes no other field".into());
                }
                if check.state != CANCELLED || check.next >= check.files.len() {
                    return Err(
                        "Library check: only a cancelled check with files left resumes".into(),
                    );
                }
                check.state = RUNNING;
                check.finished_at = 0;
            }
            _ => return Err("Library check: action must be start, cancel or resume".into()),
        }
        Ok(check.status(0, 50))
    }

    /// Moves the library check one step: lists its files, or reads one file
    /// and then pauses. Whether there was anything to do.
    pub fn library_check_step(&self) -> Result<bool> {
        let (run, state, titles) = {
            let check = lock(&self.library_check)?;
            (check.run, check.state, check.titles.clone())
        };
        match state {
            LISTING => {
                // One title reads only its own entries; several share one index.
                let only = match titles.as_slice() {
                    [title] => Some(title),
                    _ => None,
                };
                let listed = self.library_index(only).map(|index| {
                    if titles.is_empty() {
                        return files::library_files(&self.config(), &index);
                    }
                    let mut found = BTreeMap::new();
                    for title in &titles {
                        for file in files::title_files(&self.config(), &index, title) {
                            found.entry(file.path.clone()).or_insert(file);
                        }
                    }
                    found.into_values().collect()
                });
                let mut check = lock(&self.library_check)?;
                if check.run == run && check.state == LISTING {
                    match listed {
                        Ok(files) => {
                            check.files = files;
                            check.state = RUNNING;
                        }
                        Err(error) => {
                            check.state = FAILED;
                            check.error = Some(error);
                            check.finished_at = store::now();
                        }
                    }
                }
                Ok(true)
            }
            RUNNING => {
                let file = {
                    let mut check = lock(&self.library_check)?;
                    let Some(file) = check.files.get(check.next).cloned() else {
                        check.state = FINISHED;
                        check.current = None;
                        check.finished_at = store::now();
                        return Ok(true);
                    };
                    check.current = Some(file.path.to_string_lossy().into_owned());
                    file
                };
                let started = Instant::now();
                let outcome = integrity::check(&file.path);
                let spent = started.elapsed().as_millis() as u64;
                {
                    let mut check = lock(&self.library_check)?;
                    if check.run == run && check.state == RUNNING {
                        check.next += 1;
                        check.current = None;
                        match outcome {
                            Ok(None) => check.sound += 1,
                            Ok(Some(damage)) if check.findings.len() < MAX_FINDINGS => {
                                check.findings.push(Finding {
                                    file,
                                    damage,
                                    at: store::now(),
                                });
                            }
                            Ok(Some(_)) => check.unlisted += 1,
                            Err(error) => {
                                check.unchecked += 1;
                                check.last_unchecked =
                                    Some(format!("{}: {error}", file.path.to_string_lossy()));
                            }
                        }
                    }
                }
                // The disk is left to imports and seeding at least as long.
                self.wait(spent.min(MAX_PAUSE_MS));
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_belongs_to_its_check() {
        assert_eq!(page("", 3).unwrap(), (0, 50));
        assert_eq!(page("after=3.20&limit=10", 3).unwrap(), (20, 10));
        assert!(page("after=2.20", 3).is_err());
        assert!(page("limit=0", 3).is_err());
        assert!(page("limit=201", 3).is_err());
        assert!(page("other=1", 3).is_err());
    }

    #[test]
    fn a_check_names_one_title_several_or_the_whole_library() {
        let parse = |text: &str| titles_of(&crate::json::parse(text).unwrap());
        assert!(parse(r#"{"action":"start"}"#).unwrap().is_empty());
        assert_eq!(parse(r#"{"kind":"movie","tmdb_id":7}"#).unwrap().len(), 1);
        let list = [
            r#"{"kind":"movie","tmdb_id":7}"#,
            r#"{"kind":"series","tmdb_id":9,"season":1}"#,
            r#"{"kind":"movie","tmdb_id":7}"#,
        ];
        let text = format!(r#"{{"titles":[{}]}}"#, list.join(","));
        let titles = parse(&text).unwrap();
        let named: Vec<_> = titles
            .iter()
            .map(|t| (t.kind.as_str(), t.tmdb_id))
            .collect();
        assert_eq!(named, [("movie", 7), ("series", 9)]);
        assert_eq!(titles[1].season, Some(1));
        assert!(parse(r#"{"titles":[]}"#).is_err());
        assert!(parse(r#"{"titles":[{}]}"#).is_err());
        assert!(parse(r#"{"titles":{"kind":"movie"}}"#).is_err());
        let both = r#"{"kind":"movie","tmdb_id":7,"titles":[{"kind":"movie","tmdb_id":8}]}"#;
        assert!(parse(both).is_err());
        let many: Vec<String> = (1..=201)
            .map(|id| format!(r#"{{"kind":"movie","tmdb_id":{id}}}"#))
            .collect();
        let text = format!(r#"{{"titles":[{}]}}"#, many.join(","));
        assert!(parse(&text).is_err());
    }

    #[test]
    fn a_title_needs_its_kind_and_identity() {
        let parse = |text: &str| title_of(&crate::json::parse(text).unwrap());
        assert_eq!(parse(r#"{"action":"start"}"#).unwrap(), None);
        let title = parse(r#"{"kind":"series","tmdb_id":42,"season":2}"#)
            .unwrap()
            .unwrap();
        assert_eq!((title.tmdb_id, title.season), (42, Some(2)));
        assert!(parse(r#"{"tmdb_id":42}"#).is_err());
        assert!(parse(r#"{"kind":"movie","tmdb_id":42,"season":1}"#).is_err());
        assert!(parse(r#"{"kind":"episode","tmdb_id":42}"#).is_err());
        assert!(parse(r#"{"kind":"movie","tmdb_id":0}"#).is_err());
    }
}
