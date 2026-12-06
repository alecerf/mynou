//! The video files of the library, known to Mynou or not. A file Mynou
//! imported or adopted is known by its library entry. Another one, such as a
//! file adoption refused, takes the title of the entries in its folder or
//! the folder above, and an episode the number its name gives (`S01E04`).
//! Listings follow no symbolic link, skip hidden files (`.name`, such as an
//! import in progress) and are bounded.
use crate::{
    Result,
    config::Config,
    engine::{Engine, lock},
    numbering::{EpisodeNumber, episode_marker},
    organizer,
    selection::tokens,
    store::{Request, reject_symlinks},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

/// Video files one listing holds at most.
pub(crate) const MAX_FILES: usize = 100_000;
/// Entries read in one folder at most.
const MAX_FOLDER_ENTRIES: usize = 20_000;
/// Library entries one index reads at most.
const MAX_ENTRIES: usize = 200_000;

/// A film or episode as the library names it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Media {
    pub(crate) kind: String,
    pub(crate) tmdb_id: u64,
    pub(crate) title: String,
    pub(crate) year: u32,
    pub(crate) season: u32,
    pub(crate) episode: u32,
}

impl Media {
    fn of(request: &Request) -> Option<Self> {
        Some(Self {
            kind: request.kind.clone(),
            tmdb_id: request.tmdb_id?,
            title: request.title.clone(),
            year: request.year,
            season: request.season,
            episode: request.episode,
        })
    }

    /// A request for this film or episode, without a source.
    pub(crate) fn request(&self) -> Request {
        Request {
            kind: self.kind.clone(),
            title: self.title.clone(),
            year: self.year,
            season: self.season,
            episode: self.episode,
            source_path: None,
            source_url: None,
            tmdb_id: Some(self.tmdb_id),
            runtime_minutes: None,
            source_numbering: None,
            original_language: None,
        }
    }
}

/// Which titles a listing covers: a film, or a series or one of its seasons.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Title {
    /// `movie` or `series`.
    pub(crate) kind: String,
    pub(crate) tmdb_id: u64,
    pub(crate) season: Option<u32>,
    /// The name and year to find the title's folder by when no entry of
    /// the library names it.
    pub(crate) name: Option<(String, u32)>,
}

impl Title {
    fn holds(&self, request: &Request) -> bool {
        request.tmdb_id == Some(self.tmdb_id)
            && match self.kind.as_str() {
                "movie" => request.kind == "movie",
                _ => {
                    request.kind == "episode"
                        && self.season.is_none_or(|season| season == request.season)
                }
            }
    }
}

/// A video file of the library and what it holds, when Mynou can tell.
#[derive(Clone, Debug)]
pub(crate) struct File {
    pub(crate) path: PathBuf,
    /// The current library entry whose import this file is.
    pub(crate) job_id: Option<String>,
    pub(crate) media: Option<Media>,
}

/// What the library entries tell about the files and folders.
#[derive(Default)]
pub(crate) struct Index {
    /// Each current import, with its entry and media.
    imports: BTreeMap<PathBuf, (String, Media)>,
    /// The title each folder holds, with no season or episode.
    folders: BTreeMap<PathBuf, Media>,
}

impl Index {
    fn add(&mut self, id: &str, request: &Request, imports: &[String]) {
        let Some(media) = Media::of(request) else {
            return;
        };
        if !matches!(media.kind.as_str(), "movie" | "episode") {
            return;
        }
        let mut title = media.clone();
        (title.season, title.episode) = (0, 0);
        for import in imports {
            let path = PathBuf::from(import);
            let Some(folder) = path.parent() else {
                continue;
            };
            self.folders.insert(folder.to_owned(), title.clone());
            // An episode's folder is often its season's, inside the series'.
            if media.kind == "episode"
                && let Some(series) = folder.parent()
                && season_folder(folder)
            {
                self.folders.insert(series.to_owned(), title.clone());
            }
            self.imports
                .entry(path)
                .or_insert_with(|| (id.to_owned(), media.clone()));
        }
    }

    /// The entry and media of the file at `path`: its own entry's, else the
    /// title of its folder or the folder above, else `fallback`, with an
    /// episode's number read from its name.
    pub(crate) fn resolve(&self, path: &Path, fallback: Option<&Media>) -> File {
        if let Some((id, media)) = self.imports.get(path) {
            return File {
                path: path.to_owned(),
                job_id: Some(id.clone()),
                media: Some(media.clone()),
            };
        }
        let title = path
            .ancestors()
            .skip(1)
            .take(2)
            .find_map(|folder| self.folders.get(folder))
            .or(fallback);
        let media = title.and_then(|title| {
            let mut media = title.clone();
            if media.kind == "episode" {
                let number = episode_number(path)?;
                (media.season, media.episode) = (number.season, number.episode);
            }
            Some(media)
        });
        File {
            path: path.to_owned(),
            job_id: None,
            media,
        }
    }

    /// The folders of the index that hold `title`.
    fn folders_of(&self, title: &Title) -> BTreeSet<PathBuf> {
        let kind = if title.kind == "movie" {
            "movie"
        } else {
            "episode"
        };
        self.folders
            .iter()
            .filter(|(_, media)| media.tmdb_id == title.tmdb_id && media.kind == kind)
            .map(|(folder, _)| folder.clone())
            .collect()
    }

    /// The name and year the entries give `title`.
    fn name_of(&self, title: &Title) -> Option<(String, u32)> {
        self.imports
            .values()
            .map(|(_, media)| media)
            .find(|media| {
                media.tmdb_id == title.tmdb_id && (media.kind == "movie") == (title.kind == "movie")
            })
            .map(|media| (media.title.clone(), media.year))
    }
}

/// Whether a folder is named for a season (`Season 01`, `Specials`).
fn season_folder(folder: &Path) -> bool {
    folder
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(organizer::season_number)
        .is_some()
}

/// The one episode a file's name gives, such as `S01E04` or `1x04`.
pub(crate) fn episode_number(path: &Path) -> Option<EpisodeNumber> {
    let stem = path.file_stem()?.to_str()?;
    let mut found = tokens(stem)
        .into_iter()
        .filter_map(|token| episode_marker(&token));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Adds the video files of `folder` to `files`, and those of its folders
/// `depth` levels down.
fn walk(folder: &Path, depth: usize, files: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.take(MAX_FOLDER_ENTRIES).flatten() {
        if files.len() >= MAX_FILES {
            return;
        }
        if entry
            .file_name()
            .to_str()
            .is_none_or(|name| name.starts_with('.'))
        {
            continue;
        }
        // The type of the entry itself: a symbolic link is neither.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() && depth > 0 {
            walk(&path, depth - 1, files);
        } else if kind.is_file() && organizer::is_video(&path) {
            files.insert(path);
        }
    }
}

/// Whether `folder` is a real folder strictly inside `root`, reached
/// without a symbolic link.
fn inside(root: &Path, folder: &Path) -> bool {
    folder != root
        && folder.is_absolute()
        && folder.starts_with(root)
        && reject_symlinks(folder).is_ok()
        && fs::symlink_metadata(folder).is_ok_and(|metadata| metadata.is_dir())
}

impl Engine {
    /// Reads the current library entries into an index; only those of
    /// `title` when given. Each page is read under its own lock.
    pub(crate) fn library_index(&self, title: Option<&Title>) -> Result<Index> {
        let mut index = Index::default();
        let mut after = None;
        let mut read = 0;
        loop {
            let page = lock(&self.store)?.library_page(after.as_deref(), 200)?;
            for job in &page.jobs {
                if title.is_none_or(|title| title.holds(&job.request)) {
                    index.add(&job.id, &job.request, &job.imports);
                }
            }
            read += page.jobs.len();
            after = page.next;
            if after.is_none() || read >= MAX_ENTRIES || self.stopped.load(Ordering::Acquire) {
                break;
            }
        }
        Ok(index)
    }
}

/// The video files below the library folders, each with what it holds.
/// Sorted by path.
pub(crate) fn library_files(config: &Config, index: &Index) -> Vec<File> {
    let mut files = BTreeSet::new();
    let mut roots = vec![&config.movies_root, &config.series_root];
    roots.dedup();
    for root in roots {
        if reject_symlinks(root).is_ok() {
            // Title, season and file, and a level more for other layouts.
            walk(root, 3, &mut files);
        }
    }
    files.iter().map(|path| index.resolve(path, None)).collect()
}

/// The video files of `title`, each with what it holds: those in the
/// folders its entries are in, and in the folder Mynou's layout gives it.
/// Sorted by path.
pub(crate) fn title_files(config: &Config, index: &Index, title: &Title) -> Vec<File> {
    let movie = title.kind == "movie";
    let (root, depth) = if movie {
        (&config.movies_root, 1)
    } else {
        (&config.series_root, 2)
    };
    let mut folders = index.folders_of(title);
    let fallback = title
        .name
        .clone()
        .or_else(|| index.name_of(title))
        .map(|(name, year)| Media {
            kind: if movie { "movie" } else { "episode" }.into(),
            tmdb_id: title.tmdb_id,
            title: name,
            year,
            season: 0,
            episode: 0,
        });
    if let Some(media) = &fallback {
        let mut request = media.request();
        if !movie {
            (request.season, request.episode) = (title.season.unwrap_or(1), 1);
        }
        if let Ok(placement) = organizer::placement(root, &request, &[], &mut || Ok(None)) {
            let folder = if movie {
                Some(placement.directory.as_path())
            } else {
                placement.directory.parent()
            };
            folders.extend(folder.map(Path::to_owned));
        }
    }
    let mut files = BTreeSet::new();
    for folder in folders.iter().filter(|folder| inside(root, folder)) {
        walk(folder, depth, &mut files);
    }
    files
        .iter()
        .map(|path| index.resolve(path, fallback.as_ref()))
        .filter(|file| {
            movie
                || title.season.is_none_or(|season| {
                    file.media
                        .as_ref()
                        .is_some_and(|media| media.season == season)
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_episode_number_must_be_the_only_one_in_the_name() {
        let number = |name: &str| episode_number(Path::new(name)).map(|n| (n.season, n.episode));
        assert_eq!(number("/l/Show/Season 01/Show - S01E04.mkv"), Some((1, 4)));
        assert_eq!(number("/l/Show/Show.1x12.720p.mkv"), Some((1, 12)));
        assert_eq!(number("/l/Show/Show - S01E04 - S01E05.mkv"), None);
        assert_eq!(number("/l/Show/Show - Pilot.mkv"), None);
    }

    fn request(season: u32, episode: u32) -> Request {
        Media {
            kind: "episode".into(),
            tmdb_id: 42,
            title: "Fixture Series".into(),
            year: 2024,
            season,
            episode,
        }
        .request()
    }

    #[test]
    fn an_unknown_file_takes_the_title_of_its_neighbours() {
        let mut index = Index::default();
        let id = "a".repeat(32);
        index.add(
            &id,
            &request(1, 1),
            &["/l/Show/Season 01/Show - S01E01.mkv".into()],
        );
        let known = index.resolve(Path::new("/l/Show/Season 01/Show - S01E01.mkv"), None);
        assert_eq!(known.job_id, Some(id));
        // Same season folder, then another season's folder of the same series.
        for (path, season, episode) in [
            ("/l/Show/Season 01/Show - S01E02.mkv", 1, 2),
            ("/l/Show/Season 02/Show - S02E07.mkv", 2, 7),
        ] {
            let file = index.resolve(Path::new(path), None);
            assert_eq!(file.job_id, None);
            let media = file.media.expect(path);
            assert_eq!(
                (media.tmdb_id, media.season, media.episode),
                (42, season, episode)
            );
            assert_eq!(media.kind, "episode");
        }
        // No number in the name, or another series' folder: unknown.
        assert!(
            index
                .resolve(Path::new("/l/Show/Season 01/Extras.mkv"), None)
                .media
                .is_none()
        );
        assert!(
            index
                .resolve(Path::new("/l/Other/Season 01/Other - S01E01.mkv"), None)
                .media
                .is_none()
        );
    }
}
