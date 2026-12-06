//! Imports that finish together: the episodes of one season pack take turns
//! for the library folder instead of failing, and a replacement that failed
//! once its download was complete imports that download when asked again,
//! whether a single release or a season pack, without refusing its release
//! or looking for another one.
//! Synthetic titles, a synthetic catalog and indexer, and local peers only.
use crate::automatic_pack_support::{Provider, configure, release};
use crate::library_support::{Directory, demo_lasting, library_ids, run_until};
use crate::series_support::{Catalog, episode, id, request};
use crate::transfer_support::{Seeder, Torrent, engine_config};
use mynou::{
    config::Config,
    engine::{Engine, lock},
    json::{self, Value},
    library::Adoption,
    store::Job,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const PACK: &str = "Fixture.Series.S01.1080p.WEB-DL";
const RELEASE: &str = "Fixture.Series.S01E02.1080p.WEB-DL";
const PROFILE: &str = r#"{"resolutions":[1080,720]}"#;
const DEMO: &[u8] = include_bytes!("fixtures/demo.mp4");
const BUSY: &str = "another import is in progress";

fn catalog(episodes: u32) -> Catalog {
    Catalog::open(
        (1..=episodes)
            .map(|n| episode(1, n, Some("2024-01-01"), "Catalog episode"))
            .collect(),
    )
}

/// An engine that downloads, with several workers, series packs on and one
/// indexer. One attempt only: any failure would be final.
fn config(directory: &Directory, catalog: &Catalog, provider: &Provider) -> Config {
    let engine = directory.0.join("engine");
    let mut cfg = configure(catalog.config(&engine), provider, PROFILE);
    cfg.downloads = engine_config(&engine).downloads;
    cfg.downloads_enabled = true;
    cfg.series_packs_enabled = true;
    cfg.max_attempts = 1;
    cfg.workers = 3;
    cfg
}

fn season_folder(cfg: &Config) -> PathBuf {
    let folder = cfg.series_root.join("Fixture Series (2024)/Season 01");
    fs::create_dir_all(&folder).unwrap();
    folder
}

/// An episode file another program put in the library, adopted with the
/// release it came from.
fn adopted(engine: &Engine, cfg: &Config, number: u32) -> Job {
    let path = season_folder(cfg).join(format!("Fixture Series - S01E{number:02}.mp4"));
    fs::write(&path, demo_lasting(30)).unwrap();
    let mut request = request();
    request.kind = "episode".into();
    request.season = 1;
    request.episode = number;
    let adoption = Adoption {
        request,
        path: path.to_str().unwrap().into(),
        release_title: format!("Fixture.Series.S01E{number:02}.720p.WEB-DL"),
        monitored: true,
    };
    let report = engine.adopt(&[adoption], true).unwrap();
    let entry = &report.get("entries").unwrap().as_array().unwrap()[0];
    assert_eq!(entry.get("action").and_then(Value::as_str), Some("adopted"));
    job(engine, entry.get("job_id").and_then(Value::as_str).unwrap())
}

fn job(engine: &Engine, id: &str) -> Job {
    lock(&engine.store).unwrap().get(id).unwrap().unwrap()
}

fn child_of(engine: &Engine, parent: &str) -> Job {
    lock(&engine.store)
        .unwrap()
        .list()
        .unwrap()
        .into_iter()
        .find(|job| job.upgrade_parent.as_deref() == Some(parent))
        .unwrap()
}

/// Whether `ready` became true within `limit`.
fn wait_until(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !ready() {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Holds the import lock of a library folder, as an import in progress does.
fn hold_library(root: &Path) -> fs::File {
    fs::create_dir_all(root).unwrap();
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".organizer.lock"))
        .unwrap();
    file.lock().unwrap();
    file
}

#[test]
fn episodes_of_one_pack_that_finish_together_take_turns_to_import() {
    let directory = Directory::new();
    let catalog = catalog(3);
    let provider = Provider::open();
    let files = (1..=3)
        .map(|n| (PathBuf::from(format!("S01E{n:02}.mp4")), DEMO.to_vec()))
        .collect();
    let pack = Torrent::multiple(&directory.0.join("pack"), "Fixture.Series.S01", files);
    let seed = Seeder::open(&directory.0.join("seed"), &[&pack]);
    provider.releases(vec![release(
        PACK,
        &pack.magnet(seed.client.listen_port()),
        5,
    )]);
    let cfg = config(&directory, &catalog, &provider);
    let engine = Engine::open(cfg.clone()).unwrap();
    let series = id(&engine
        .track_series_with_policy(&request(), false, false, false)
        .unwrap())
    .to_owned();
    let parents: Vec<Job> = (1..=3).map(|n| adopted(&engine, &cfg, n)).collect();
    let applied = engine.season_pack_upgrade(&series, 1, true).unwrap();
    assert_eq!(applied.get("queued").and_then(Value::as_u64), Some(3));
    let children: Vec<String> = parents
        .iter()
        .map(|parent| child_of(&engine, &parent.id).id)
        .collect();

    // Another import holds the series folder while the three episodes of the
    // pack finish, each on its own worker.
    let busy = hold_library(&cfg.series_root);
    let done = AtomicBool::new(false);
    let (waited, seen, imported) = thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    engine.tick().unwrap();
                    thread::sleep(Duration::from_millis(5));
                }
            });
        }
        // Each one reaches its import and waits; one that waited its whole
        // bound is put back to try again.
        let waited = wait_until(Duration::from_secs(90), || {
            let jobs: Vec<Job> = children.iter().map(|id| job(&engine, id)).collect();
            jobs.iter().all(|job| job.state == "importing")
                && jobs.iter().any(|job| {
                    job.last_error
                        .as_deref()
                        .is_some_and(|e| e.starts_with(BUSY))
                })
        });
        let seen: Vec<Job> = children.iter().map(|id| job(&engine, id)).collect();
        // The other import finishes: they all import, one after another.
        let _ = busy.unlock();
        let imported = wait_until(Duration::from_secs(90), || {
            children.iter().all(|id| {
                let state = job(&engine, id).state;
                state == "ready" || state == "failed"
            })
        });
        done.store(true, Ordering::Release);
        (waited, seen, imported)
    });
    assert!(waited, "the imports did not wait: {seen:?}");
    for job in &seen {
        // Waiting for the library is no failure: no attempt is spent.
        assert_eq!(job.state, "importing", "{:?}", job.last_error);
        assert_eq!(job.attempts, 0);
        assert!(job.imports.is_empty());
    }
    assert!(imported);
    for (parent, child) in parents.iter().zip(&children) {
        let ready = job(&engine, child);
        assert_eq!(ready.state, "ready", "{:?}", ready.last_error);
        assert_eq!(ready.attempts, 0);
        // The pack's file took the episode's place and name.
        assert_eq!(ready.imports, parent.imports);
        assert_eq!(fs::read(&ready.imports[0]).unwrap(), DEMO);
    }
    let library = library_ids(&engine);
    assert!(children.iter().all(|child| library.contains(child)));
}

/// A video whose first blocks were never written.
fn damaged() -> Vec<u8> {
    let mut bytes = vec![0; 192 * 1024];
    bytes.extend_from_slice(DEMO);
    bytes
}

fn control(engine: &Engine, body: &str) -> Value {
    engine
        .replacement_control(&json::parse(body).unwrap())
        .unwrap()
}

/// The newest replacement of the list.
fn last_replacement(engine: &Engine) -> Value {
    let page = engine.replacements("limit=200").unwrap();
    page.get("items")
        .and_then(Value::as_array)
        .and_then(|items| items.last())
        .cloned()
        .unwrap()
}

fn settle_replacements(engine: &Engine) {
    for _ in 0..20 {
        if !engine.replacement_step().unwrap() {
            return;
        }
    }
    panic!("The replacements did not settle");
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[test]
fn a_replacement_that_failed_after_its_download_imports_it_when_asked_again() {
    let directory = Directory::new();
    let catalog = catalog(3);
    let provider = Provider::open();
    let fresh = Torrent::single(
        &directory.0.join("fresh"),
        &format!("{RELEASE}.mp4"),
        DEMO.to_vec(),
    );
    let seed = Seeder::open(&directory.0.join("seed"), &[&fresh]);
    provider.releases(vec![release(
        RELEASE,
        &fresh.magnet(seed.client.listen_port()),
        5,
    )]);
    let cfg = config(&directory, &catalog, &provider);
    let engine = Engine::open(cfg.clone()).unwrap();
    let folder = season_folder(&cfg);
    let broken = folder.join("Fixture Series - S01E02.mkv");
    fs::write(&broken, damaged()).unwrap();
    // Another file holds the name the new copy takes: its import is refused.
    let placed = broken.with_extension("mp4");
    fs::write(&placed, demo_lasting(30)).unwrap();
    let item = format!(
        r#"{{"kind":"episode","tmdb_id":42,"season":1,"episode":2,"title":"Fixture Series","year":2024,"path":{}}}"#,
        json::stringify(&Value::String(broken.to_str().unwrap().into()))
    );
    let body = format!(r#"{{"action":"replace","items":[{item}]}}"#);
    control(&engine, &body);
    settle_replacements(&engine);
    let entry = last_replacement(&engine);
    assert_eq!(
        text(&entry, "status"),
        "queued",
        "{}",
        json::stringify(&entry)
    );
    let first = text(&entry, "replacement_job_id").to_owned();
    for _ in 0..4_000 {
        let state = job(&engine, &first).state;
        if state == "failed" || state == "ready" {
            break;
        }
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    let failed = job(&engine, &first);
    assert_eq!(failed.state, "failed");
    assert!(!failed.files.is_empty(), "the download was complete");
    assert_eq!(failed.next_attempt_at, 0);
    assert_eq!(fs::read(&broken).unwrap(), damaged());
    assert_eq!(text(&last_replacement(&engine), "status"), "failed");

    // Once the name is free, asking again imports the download it holds:
    // no search and no peer.
    fs::remove_file(&placed).unwrap();
    drop(seed);
    let searches = provider.calls.lock().unwrap().len();
    control(&engine, &body);
    settle_replacements(&engine);
    let entry = last_replacement(&engine);
    assert_eq!(
        text(&entry, "status"),
        "queued",
        "{}",
        json::stringify(&entry)
    );
    assert_eq!(text(&entry, "replacement_job_id"), first);
    assert_eq!(provider.calls.lock().unwrap().len(), searches);
    let ready = run_until(&engine, &first, "ready");
    assert_eq!(ready.imports, [placed.to_str().unwrap()]);
    assert_eq!(fs::read(&placed).unwrap(), DEMO);
    assert!(!broken.exists());
    assert_eq!(text(&last_replacement(&engine), "status"), "replaced");
}

/// The replacement of the damaged files of season 1.
const SEASON: &str = concat!(
    r#"{"action":"replace","items":[{"kind":"season","tmdb_id":42,"season":1,"#,
    r#""title":"Fixture Series","year":2024}]}"#
);

/// Three damaged episodes a season pack replaces, each new version waiting
/// for the library folder another import holds once its download is done.
struct PackReplacement {
    engine: Arc<Engine>,
    seed: Option<Seeder>,
    busy: fs::File,
    provider: Provider,
    /// The damaged files, by episode.
    broken: Vec<PathBuf>,
    /// The new versions, by episode.
    children: Vec<String>,
    _catalog: Catalog,
    _pack: Torrent,
    // Dropped last: the temporary folder the others use.
    _directory: Directory,
}

impl PackReplacement {
    fn start() -> Self {
        let directory = Directory::new();
        let catalog = catalog(3);
        let provider = Provider::open();
        let files = (1..=3)
            .map(|n| (PathBuf::from(format!("S01E{n:02}.mp4")), DEMO.to_vec()))
            .collect();
        let pack = Torrent::multiple(&directory.0.join("pack"), "Fixture.Series.S01", files);
        let seed = Seeder::open(&directory.0.join("seed"), &[&pack]);
        provider.releases(vec![release(
            PACK,
            &pack.magnet(seed.client.listen_port()),
            5,
        )]);
        let cfg = config(&directory, &catalog, &provider);
        let engine = Engine::open(cfg.clone()).unwrap();
        engine
            .track_series_with_policy(&request(), false, false, false)
            .unwrap();
        // Where Mynou's own layout puts the season: the replacement finds the
        // files of a title it knows nothing of there.
        let folder = cfg.series_root.join("Fixture Series/Season 01");
        fs::create_dir_all(&folder).unwrap();
        let broken: Vec<PathBuf> = (1..=3)
            .map(|n| {
                let path = folder.join(format!("Fixture Series - S01E{n:02}.mkv"));
                fs::write(&path, damaged()).unwrap();
                path
            })
            .collect();
        let asked = control(&engine, SEASON);
        let listed = asked
            .get("items")
            .and_then(Value::as_array)
            .map_or(0, <[Value]>::len);
        assert_eq!(listed, 3, "{}", json::stringify(&asked));
        settle_replacements(&engine);
        let children = broken
            .iter()
            .map(|path| {
                let entry = entry_for(&engine, path);
                assert_eq!(
                    text(&entry, "detail"),
                    "A season pack replaces it",
                    "{}",
                    json::stringify(&entry)
                );
                text(&entry, "replacement_job_id").to_owned()
            })
            .collect::<Vec<_>>();

        // Another import holds the series folder while the three episodes of
        // the pack finish, each on its own worker.
        let busy = hold_library(&cfg.series_root);
        let done = AtomicBool::new(false);
        let waiting = thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !done.load(Ordering::Acquire) {
                        engine.tick().unwrap();
                        thread::sleep(Duration::from_millis(5));
                    }
                });
            }
            let waiting = wait_until(Duration::from_secs(90), || {
                children
                    .iter()
                    .all(|id| job(&engine, id).state == "importing")
            });
            done.store(true, Ordering::Release);
            waiting
        });
        assert!(waiting, "the new versions did not reach their import");
        Self {
            engine,
            seed: Some(seed),
            busy,
            provider,
            broken,
            children,
            _catalog: catalog,
            _pack: pack,
            _directory: directory,
        }
    }

    /// Records the new version `id` as failed with `error` and its one
    /// attempt spent, as imports that lost the library folder were before
    /// they took turns; without `keep_files`, as one that failed before its
    /// files were verified.
    fn fail(&self, id: &str, error: &str, keep_files: bool) {
        let mut lost = job(&self.engine, id);
        lost.state = "failed".into();
        lost.attempts = 1;
        lost.next_attempt_at = 0;
        lost.last_error = Some(error.into());
        if !keep_files {
            lost.files.clear();
        }
        lock(&self.engine.store).unwrap().update(lost).unwrap();
    }

    /// Lets the library folder go and imports the new versions still queued.
    fn import(&self, ready: &[usize]) {
        let _ = self.busy.unlock();
        for &at in ready {
            let child = run_until(&self.engine, &self.children[at], "ready");
            assert_eq!(fs::read(&child.imports[0]).unwrap(), DEMO);
            assert!(!self.broken[at].exists());
        }
    }

    fn jobs(&self) -> usize {
        lock(&self.engine.store).unwrap().list().unwrap().len()
    }

    fn searches(&self) -> usize {
        self.provider.calls.lock().unwrap().len()
    }
}

/// The newest entry of the replacement list for the file at `path`.
fn entry_for(engine: &Engine, path: &Path) -> Value {
    let page = engine.replacements("limit=200").unwrap();
    page.get("items")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .rev()
                .find(|entry| text(entry, "path") == path.to_str().unwrap())
        })
        .cloned()
        .unwrap_or_else(|| panic!("{}: {}", path.display(), json::stringify(&page)))
}

#[test]
fn a_pack_whose_imports_lost_the_library_imports_the_rest_from_its_transfer_when_asked_again() {
    let mut fixture = PackReplacement::start();
    let lost = format!("{BUSY}: lock acquisition failed because the operation would block");
    // Two of the three imports lost the library folder and failed, as they
    // did before imports took turns; the first one imports.
    fixture.fail(&fixture.children[1], &lost, true);
    fixture.fail(&fixture.children[2], &lost, true);
    fixture.import(&[0]);
    let engine = &fixture.engine;
    let first = job(engine, &fixture.children[0]);
    for (at, broken) in fixture.broken.iter().enumerate().skip(1) {
        let failed = job(engine, &fixture.children[at]);
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.download_id, first.download_id, "one transfer");
        assert_eq!(text(&entry_for(engine, broken), "status"), "failed");
        // A busy library refuses no release, and the damaged file's own
        // release is still the one it came from, not the pack.
        let parent = job(engine, failed.upgrade_parent.as_deref().unwrap());
        assert!(failed.rejected_releases.is_empty());
        assert!(parent.rejected_releases.is_empty());
        assert_ne!(parent.release.as_ref().unwrap().title, PACK);
        assert_eq!(fs::read(broken).unwrap(), damaged());
    }

    // Asked again with no peer left: the sound episode is kept, the other
    // two import what the transfer holds, with no search and no new version.
    drop(fixture.seed.take());
    let (searches, jobs) = (fixture.searches(), fixture.jobs());
    control(engine, SEASON);
    settle_replacements(engine);
    let sound = entry_for(engine, &fixture.broken[0].with_extension("mp4"));
    assert_eq!(text(&sound, "status"), "sound");
    for (at, broken) in fixture.broken.iter().enumerate().skip(1) {
        let entry = entry_for(engine, broken);
        assert_eq!(
            text(&entry, "status"),
            "queued",
            "{}",
            json::stringify(&entry)
        );
        assert_eq!(text(&entry, "replacement_job_id"), fixture.children[at]);
    }
    assert_eq!(fixture.searches(), searches);
    assert_eq!(fixture.jobs(), jobs);
    fixture.import(&[1, 2]);
    for (at, broken) in fixture.broken.iter().enumerate() {
        let ready = job(engine, &fixture.children[at]);
        assert_eq!(ready.download_id, first.download_id);
        assert_eq!(text(&entry_for(engine, broken), "status"), "replaced");
    }
}

#[test]
fn a_season_pack_an_earlier_replacement_failed_with_is_taken_again() {
    let fixture = PackReplacement::start();
    // One new version failed before its files were verified, for a reason
    // that is not its release; the two others import.
    fixture.fail(
        &fixture.children[2],
        "the transfer stopped before its files were verified",
        false,
    );
    fixture.import(&[0, 1]);
    let engine = &fixture.engine;
    let first = job(engine, &fixture.children[0]);

    // Asked again: the season pack is searched for, and the pack of the
    // earlier attempt is neither used up nor refused. The earlier attempt
    // goes on with its transfer: no new version is recorded.
    let jobs = fixture.jobs();
    control(engine, SEASON);
    settle_replacements(engine);
    let entry = entry_for(engine, &fixture.broken[2]);
    assert_eq!(
        text(&entry, "detail"),
        "A season pack replaces it",
        "{}",
        json::stringify(&entry)
    );
    assert_eq!(text(&entry, "replacement_job_id"), fixture.children[2]);
    assert_eq!(fixture.jobs(), jobs);
    fixture.import(&[2]);
    let ready = job(engine, &fixture.children[2]);
    assert_eq!(ready.download_id, first.download_id);
    assert_eq!(
        text(&entry_for(engine, &fixture.broken[2]), "status"),
        "replaced"
    );
}
