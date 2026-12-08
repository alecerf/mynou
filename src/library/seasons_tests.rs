//! Season folders Mynou named unlike the others of their series (#647).
//! Each library lives in its own temporary folder; nothing else is used.
use super::Outcome;
use crate::{
    config::{self, Config},
    engine::{Engine, lock},
    inventory::Fault,
    json,
    organizer::{self, ListedFile},
    store::{Job, Request, with_full_disk_after},
};
use std::{collections::BTreeMap, fs, os::unix::fs::symlink, path::PathBuf, sync::Arc};

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let id = u64::from_le_bytes(crate::crypto::random_bytes::<8>().unwrap());
        let path = std::env::temp_dir().join(format!("mynou-seasons-{id:016x}"));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn episode(season: u32, number: u32) -> Request {
    Request {
        kind: "episode".into(),
        title: "Show".into(),
        year: 2020,
        season,
        episode: number,
        source_path: None,
        source_url: None,
        tmdb_id: Some(42),
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
    }
}

fn text(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.to_str().unwrap().to_owned())
        .collect()
}

/// A library entry of `request` in `state` whose imports and subtitles,
/// written on the disk, are `imports` and `subtitles`.
fn entry(
    engine: &Engine,
    request: Request,
    state: &str,
    imports: &[PathBuf],
    subtitles: &[PathBuf],
) -> Job {
    for path in imports.iter().chain(subtitles) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, path.to_str().unwrap()).unwrap();
    }
    let mut store = lock(&engine.store).unwrap();
    let mut job = store.submit(request).unwrap();
    job.state = state.into();
    job.progress = 1.0;
    job.imports = text(imports);
    job.subtitles = text(subtitles);
    store.update(job.clone()).unwrap();
    store.get(&job.id).unwrap().unwrap()
}

/// A series another program keeps as `Season 1` to `Season 5`, with
/// `Specials`, and a `Season 06` of Mynou's: two episodes, a subtitle and an
/// earlier failed import whose file is gone.
struct Library {
    /// Absent only while it reopens.
    engine: Option<Arc<Engine>>,
    config: Config,
    show: PathBuf,
    jobs: Vec<Job>,
    _directory: Directory,
}

impl Library {
    fn new() -> Self {
        let directory = Directory::new();
        let config = config::from_json(&config::default_json(), &directory.0).unwrap();
        let engine = Engine::open_for_management(config.clone()).unwrap();
        let show = config.series_root.join("Show");
        for season in 1..=5 {
            let folder = show.join(format!("Season {season}"));
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join(format!("Show - S0{season}E01.mkv")), b"kept").unwrap();
        }
        fs::create_dir_all(show.join("Specials")).unwrap();
        let old = show.join("Season 06");
        let first = entry(
            &engine,
            episode(6, 1),
            "ready",
            &[old.join("Show - S06E01.mkv")],
            &[old.join("Show - S06E01.en.srt")],
        );
        let second = entry(
            &engine,
            episode(6, 2),
            "ready",
            &[old.join("Show - S06E02.mkv")],
            &[],
        );
        let failed = entry(&engine, episode(6, 3), "failed", &[], &[]);
        let mut gone = failed.clone();
        gone.imports = text(&[old.join("Show - S06E03.mkv")]);
        lock(&engine.store).unwrap().update(gone).unwrap();
        let failed = lock(&engine.store)
            .unwrap()
            .get(&failed.id)
            .unwrap()
            .unwrap();
        Self {
            engine: Some(engine),
            config,
            show,
            jobs: vec![first, second, failed],
            _directory: directory,
        }
    }

    fn engine(&self) -> &Engine {
        self.engine.as_ref().unwrap()
    }

    /// Opens the engine again, as a restart does.
    fn reopen(&mut self) {
        drop(self.engine.take());
        self.engine = Some(Engine::open_for_management(self.config.clone()).unwrap());
    }

    fn old(&self) -> PathBuf {
        self.show.join("Season 06")
    }

    fn new_folder(&self) -> PathBuf {
        self.show.join("Season 6")
    }

    fn job(&self, id: &str) -> Job {
        lock(&self.engine().store)
            .unwrap()
            .get(id)
            .unwrap()
            .unwrap()
    }

    /// Runs the pass and expects `Season 06` to keep its name for `reason`,
    /// with every record as it was.
    fn kept(&self, reason: &str, busy: bool) {
        let outcomes = self.engine().season_folder_pass().unwrap();
        match outcomes.get(&self.old()) {
            Some(Outcome::Kept {
                reason: found,
                busy: found_busy,
            }) => assert!(
                found.contains(reason) && *found_busy == busy,
                "{found} ({found_busy})"
            ),
            other => panic!("{other:?}"),
        }
        self.unchanged();
    }

    /// `Season 06` holds its files and every record names them there.
    fn unchanged(&self) {
        let old = self.old();
        for file in [
            "Show - S06E01.mkv",
            "Show - S06E01.en.srt",
            "Show - S06E02.mkv",
        ] {
            assert!(old.join(file).is_file(), "{file}");
        }
        for job in &self.jobs {
            let now = self.job(&job.id);
            assert_eq!(
                (&now.imports, &now.subtitles),
                (&job.imports, &job.subtitles)
            );
        }
    }
}

/// `paths` once `Season 06` is named `Season 6`.
fn moved(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.replace("/Season 06/", "/Season 6/"))
        .collect()
}

#[test]
fn a_season_folder_mynou_named_takes_the_naming_of_its_series() {
    let library = Library::new();
    let (old, new) = (library.old(), library.new_folder());
    let outcomes = library.engine().season_folder_pass().unwrap();
    assert_eq!(
        outcomes,
        BTreeMap::from([(old.clone(), Outcome::Renamed("Season 6".into()))])
    );
    assert!(!old.exists());
    let mut names: Vec<String> = fs::read_dir(&new)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "Show - S06E01.en.srt",
            "Show - S06E01.mkv",
            "Show - S06E02.mkv"
        ]
    );
    // Every record that named a path in the folder names it in the new one,
    // with the same file there; nothing else of the job changed.
    for job in &library.jobs {
        let now = library.job(&job.id);
        assert_eq!(now.imports, moved(&job.imports));
        assert_eq!(now.subtitles, moved(&job.subtitles));
        assert_eq!(
            (&now.state, &now.request, &now.files),
            (&job.state, &job.request, &job.files)
        );
        if now.state == "ready" {
            organizer::check_retained_imports(&now, &library.config).unwrap();
            assert_eq!(fs::read_to_string(&now.imports[0]).unwrap(), job.imports[0]);
        }
    }
    // One change records it, in the history of its first job.
    let events = lock(&library.engine().store).unwrap().events("").unwrap();
    assert_eq!(
        events.last().unwrap().message,
        "season folder Season 06 renamed Season 6"
    );
    for season in 1..=5 {
        let file = format!("Season {season}/Show - S0{season}E01.mkv");
        assert_eq!(fs::read(library.show.join(file)).unwrap(), b"kept");
    }
    assert!(library.show.join("Specials").is_dir());
    // Plex lists season 6 in the folder that left the disk until it scans
    // the series again: the next episode still goes to `Season 6`.
    let listed = |season: u32, path: PathBuf| ListedFile {
        item: 0,
        season: Some(season),
        path: path.to_str().unwrap().into(),
    };
    let mut plex = Some(vec![
        listed(1, library.show.join("Season 1/Show - S01E01.mkv")),
        listed(6, old.join("Show - S06E01.mkv")),
        listed(6, old.join("Show - S06E02.mkv")),
    ]);
    let placed = organizer::placement(
        &library.config.series_root,
        &episode(6, 4),
        &[],
        &mut || Ok(plex.take()),
    )
    .unwrap();
    assert_eq!(placed.directory, new);
    // Named like the others now: the next pass leaves it be.
    assert!(library.engine().season_folder_pass().unwrap().is_empty());
}

#[test]
fn a_folder_with_anything_mynou_does_not_track_keeps_its_name() {
    let library = Library::new();
    let note = library.old().join("notes.txt");
    fs::write(&note, b"the owner's").unwrap();
    library.kept("it holds notes.txt, which Mynou does not track", false);
    fs::remove_file(note).unwrap();

    let extras = library.old().join("Extras");
    fs::create_dir(&extras).unwrap();
    library.kept("it holds Extras, which is not a regular file", false);
    fs::remove_dir(extras).unwrap();

    let link = library.old().join("link.mkv");
    symlink(library.show.join("Season 1/Show - S01E01.mkv"), &link).unwrap();
    library.kept("it holds link.mkv, which is not a regular file", false);
    fs::remove_file(link).unwrap();

    // The same file under a name no record gives.
    let copy = library.old().join("Show - S06E02 (copy).mkv");
    fs::write(&copy, b"copy").unwrap();
    library.kept("which Mynou does not track", false);
    fs::remove_file(copy).unwrap();
    assert!(matches!(
        library
            .engine()
            .season_folder_pass()
            .unwrap()
            .get(&library.old()),
        Some(Outcome::Renamed(_))
    ));
}

#[test]
fn a_folder_keeps_its_name_when_the_new_one_is_taken() {
    let library = Library::new();
    fs::create_dir(library.new_folder()).unwrap();
    library.kept("Show/Season 6 already exists", false);
    assert_eq!(fs::read_dir(library.new_folder()).unwrap().count(), 0);
    fs::remove_dir(library.new_folder()).unwrap();
    fs::write(library.new_folder(), b"a file").unwrap();
    library.kept("Show/Season 6 already exists", false);
    assert_eq!(fs::read(library.new_folder()).unwrap(), b"a file");
}

#[test]
fn a_folder_keeps_its_name_when_the_other_season_folders_disagree() {
    let library = Library::new();
    fs::create_dir(library.show.join("Season 07")).unwrap();
    library.kept(
        "the other season folders of the series are not named one way",
        false,
    );
    fs::remove_dir(library.show.join("Season 07")).unwrap();
    // Named like the others already: no outcome at all.
    for season in 1..=5 {
        let from = library.show.join(format!("Season {season}"));
        fs::rename(from, library.show.join(format!("Season {season:02}"))).unwrap();
    }
    assert!(library.engine().season_folder_pass().unwrap().is_empty());
    library.unchanged();
}

#[test]
fn a_folder_a_transfer_or_a_request_takes_files_from_keeps_its_name() {
    let library = Library::new();
    let mut config = (*library.engine().config()).clone();
    config.downloads.data_dir = library.show.clone();
    library.engine().replace_config(config);
    library.kept("it overlaps the download folder", false);
    library.engine().replace_config(library.config.clone());

    let mut source = entry(library.engine(), episode(6, 5), "failed", &[], &[]);
    source.files = text(&[library.old().join("Show - S06E01.mkv")]);
    lock(&library.engine().store)
        .unwrap()
        .update(source.clone())
        .unwrap();
    library.kept(&format!("job {} takes its file from it", source.id), false);
}

#[test]
fn a_folder_keeps_its_name_while_work_is_under_way() {
    let library = Library::new();
    // An import, between the choice of its folder and its record.
    let gate = library.engine().import_gate.read().unwrap();
    library.kept("an import is in progress", true);
    drop(gate);
    // Another process imports into the series folder.
    let held = organizer::try_import_lock(&library.config.series_root)
        .unwrap()
        .unwrap();
    library.kept("an import is in progress", true);
    drop(held);
    // A replacement of one of its episodes.
    let id = &library.jobs[1].id;
    let items = json::parse(&format!(
        r#"{{"action":"replace","items":[{{"job_id":"{id}"}}]}}"#
    ))
    .unwrap();
    library.engine().replacement_control(&items).unwrap();
    library.kept("a replacement of the series is under way", true);
    let cancel = json::parse(r#"{"action":"cancel"}"#).unwrap();
    library.engine().replacement_control(&cancel).unwrap();
    // A library check about to read its files.
    let start = json::parse(r#"{"action":"start"}"#).unwrap();
    library.engine().library_check_control(&start).unwrap();
    library.kept("the library check has files in it to read", true);
    assert!(library.engine().library_check_step().unwrap());
    library.kept("the library check has files in it to read", true);
    library.engine().library_check_control(&cancel).unwrap();
    // A request of the folder still at work.
    let mut busy = entry(library.engine(), episode(6, 6), "importing", &[], &[]);
    busy.imports = text(&[library.old().join("Show - S06E06.mkv")]);
    lock(&library.engine().store)
        .unwrap()
        .update(busy.clone())
        .unwrap();
    library.kept(&format!("job {} of it is under way", busy.id), true);
    busy.state = "cancelled".into();
    busy.imports.clear();
    lock(&library.engine().store).unwrap().update(busy).unwrap();
    assert!(matches!(
        library
            .engine()
            .season_folder_pass()
            .unwrap()
            .get(&library.old()),
        Some(Outcome::Renamed(_))
    ));
}

#[test]
fn a_series_reached_through_a_symbolic_link_is_left_alone() {
    let library = Library::new();
    let real = library.config.series_root.join("Real");
    fs::create_dir(&real).unwrap();
    for season in 1..=2 {
        fs::create_dir(real.join(format!("Season {season}"))).unwrap();
    }
    let linked = library.config.series_root.join("Linked");
    symlink(&real, &linked).unwrap();
    let mut request = episode(3, 1);
    request.title = "Linked".into();
    request.tmdb_id = Some(43);
    let file = linked.join("Season 03/Linked - S03E01.mkv");
    entry(
        library.engine(),
        request,
        "ready",
        std::slice::from_ref(&file),
        &[],
    );
    let outcomes = library.engine().season_folder_pass().unwrap();
    assert!(
        !matches!(
            outcomes.get(&linked.join("Season 03")),
            Some(Outcome::Renamed(_))
        ),
        "{outcomes:?}"
    );
    assert!(real.join("Season 03").is_dir() && !real.join("Season 3").exists());
    assert!(file.is_file());
}

/// The folder took its name back after `failed`, and every record names it.
fn rolled_back(library: &Library, outcomes: &BTreeMap<PathBuf, Outcome>) {
    match outcomes.get(&library.old()) {
        Some(Outcome::Failed(error)) => {
            assert!(error.contains("the folder took its name back"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!library.new_folder().exists());
}

#[test]
fn a_folder_takes_its_name_back_when_the_rename_cannot_be_made_durable() {
    let library = Library::new();
    let outcomes = with_full_disk_after(0, || library.engine().season_folder_pass().unwrap());
    rolled_back(&library, &outcomes);
    library.unchanged();
    // Nothing was saved: the next pass renames it.
    assert!(matches!(
        library
            .engine()
            .season_folder_pass()
            .unwrap()
            .get(&library.old()),
        Some(Outcome::Renamed(_))
    ));
}

#[test]
fn a_folder_takes_its_name_back_when_its_records_are_not_saved() {
    for fault in [None, Some(Fault::Staged)] {
        let mut library = Library::new();
        let outcomes = match fault {
            // The redo record cannot be flushed: the store drops it.
            None => with_full_disk_after(1, || library.engine().season_folder_pass().unwrap()),
            Some(fault) => {
                lock(&library.engine().store).unwrap().inject(fault);
                library.engine().season_folder_pass().unwrap()
            }
        };
        rolled_back(&library, &outcomes);
        // The store reads and saves nothing more until a restart: the
        // folder waits.
        assert!(library.engine().season_folder_pass().is_err());
        assert!(library.old().join("Show - S06E02.mkv").is_file());
        assert!(!library.new_folder().exists());
        library.reopen();
        library.unchanged();
        assert!(matches!(
            library
                .engine()
                .season_folder_pass()
                .unwrap()
                .get(&library.old()),
            Some(Outcome::Renamed(_))
        ));
    }
}

#[test]
fn the_store_moves_only_settled_records_that_name_the_folder() {
    let library = Library::new();
    let (old, new) = (library.old(), library.new_folder());
    let elsewhere = entry(
        library.engine(),
        episode(5, 2),
        "ready",
        &[library.show.join("Season 5/Show - S05E02.mkv")],
        &[],
    );
    let mut busy = entry(library.engine(), episode(6, 7), "importing", &[], &[]);
    busy.imports = text(&[old.join("Show - S06E07.mkv")]);
    lock(&library.engine().store)
        .unwrap()
        .update(busy.clone())
        .unwrap();
    let ids: Vec<String> = library.jobs.iter().map(|job| job.id.clone()).collect();
    let with = |id: &str| [ids.clone(), vec![id.to_owned()]].concat();
    let mut store = lock(&library.engine().store).unwrap();
    for (ids, to) in [
        (ids.clone(), library.config.series_root.join("Season 6")),
        (Vec::new(), new.clone()),
        (ids.clone(), old.clone()),
        (with(&elsewhere.id), new.clone()),
        (with(&busy.id), new.clone()),
    ] {
        assert!(store.move_library_folder(&ids, &old, &to, "moved").is_err());
    }
    drop(store);
    library.unchanged();
    assert_eq!(library.job(&elsewhere.id).imports, elsewhere.imports);
}
