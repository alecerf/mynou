//! Damaged library files through the HTTP API: adoption refuses them, the
//! library check lists them, and a replacement downloads a new copy that
//! takes a file's place only once it is in place. A replacement that fails or
//! is cancelled leaves the old file as it was. Synthetic titles and local
//! peers only.
use crate::automatic_pack_support::{Provider, SECRET, configure, release};
use crate::library_support::{Directory, demo_lasting, library_ids, run_until};
use crate::series_support::{Catalog, episode};
use crate::transfer_support::{Seeder, Torrent, engine_config};
use mynou::{
    config::Config,
    engine::{Engine, lock},
    json::{self, Value},
    net::HttpClient,
    server::Api,
    store::Job,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::Duration,
};

const PROFILE: &str = r#"{"resolutions":[1080,720]}"#;
const RELEASE: &str = "Fixture.Series.S01E02.1080p.WEB-DL";
const DEMO: &[u8] = include_bytes!("fixtures/demo.mp4");

struct Server {
    engine: Arc<Engine>,
    origin: String,
    thread: Option<JoinHandle<mynou::Result<()>>>,
}

impl Server {
    fn open(cfg: Config) -> Self {
        let engine = Engine::open(cfg).unwrap();
        let api = Api::bind(engine.clone()).unwrap();
        let origin = format!("http://{}", api.address().unwrap());
        Self {
            engine,
            origin,
            thread: Some(thread::spawn(move || api.run())),
        }
    }

    fn call(&self, method: &str, route: &str, body: Option<&str>) -> (u16, Value) {
        let headers = vec![("Content-Type".into(), "application/json".into())];
        let bytes = body.map_or_else(Vec::new, |text| text.as_bytes().to_vec());
        let response = HttpClient::new()
            .without_proxy()
            .with_timeout(Duration::from_secs(10))
            .with_max_body(4_194_304)
            .request(method, &format!("{}{route}", self.origin), &headers, &bytes)
            .unwrap();
        let text = std::str::from_utf8(&response.body).unwrap();
        for secret in ["magnet:", SECRET] {
            assert!(!text.contains(secret), "{route} exposed a source");
        }
        (response.status, json::parse(text).unwrap())
    }

    /// A call that must succeed.
    fn ok(&self, method: &str, route: &str, body: Option<&str>) -> Value {
        let (status, value) = self.call(method, route, body);
        assert_eq!(status, 200, "{route}: {}", json::stringify(&value));
        value
    }

    fn job(&self, id: &str) -> Job {
        lock(&self.engine.store).unwrap().get(id).unwrap().unwrap()
    }

    /// The replacement list, oldest first.
    fn replacements(&self) -> Vec<Value> {
        rows(
            &self.ok("GET", "/api/library/replace?limit=200", None),
            "items",
        )
        .to_vec()
    }

    /// Runs the background replacement work until it has nothing left to do.
    fn settle_replacements(&self) {
        for _ in 0..20 {
            if !self.engine.replacement_step().unwrap() {
                return;
            }
        }
        panic!("The replacements did not settle");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.engine.stopped.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) if !thread::panicking() => panic!("API fixture failed: {error}"),
                Err(error) if !thread::panicking() => std::panic::resume_unwind(error),
                _ => {}
            }
        }
    }
}

fn rows<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{key}: {}", json::stringify(value)))
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn quoted(path: &Path) -> String {
    json::stringify(&Value::String(path.to_str().unwrap().into()))
}

/// A video whose first blocks were never written: no container is left, and
/// whole blocks read as zeros.
fn damaged() -> Vec<u8> {
    let mut bytes = vec![0; 192 * 1024];
    bytes.extend_from_slice(DEMO);
    bytes
}

/// The demo video followed by a box of zeros: it plays, yet blocks of it
/// read as zeros, as a copy that lost them would.
fn damaged_download() -> Vec<u8> {
    let mut bytes = DEMO.to_vec();
    let free = 128 * 1024;
    bytes.extend_from_slice(&((free + 8) as u32).to_be_bytes());
    bytes.extend_from_slice(b"free");
    bytes.resize(bytes.len() + free, 0);
    bytes
}

/// An engine that downloads, with one indexer and a catalog.
fn config(directory: &Directory, catalog: &Catalog, provider: &Provider) -> Config {
    let engine = directory.0.join("engine");
    let mut cfg = configure(catalog.config(&engine), provider, PROFILE);
    cfg.downloads = engine_config(&engine).downloads;
    cfg.downloads_enabled = true;
    cfg.series_packs_enabled = true;
    cfg.max_attempts = 1;
    cfg.workers = 1;
    cfg
}

fn catalog() -> Catalog {
    Catalog::open(
        (1..=3)
            .map(|n| episode(1, n, Some("2024-01-01"), "Catalog episode"))
            .collect(),
    )
}

/// The season folder another program filled.
fn season(cfg: &Config) -> PathBuf {
    let folder = cfg.series_root.join("Fixture Series (2024)/Season 01");
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn adoption(number: u32, path: &Path) -> String {
    format!(
        r#"{{"request":{{"kind":"episode","title":"Fixture Series","year":2024,"season":1,"episode":{number},"tmdb_id":42}},"path":{},"release_title":"Fixture.Series.S01E{number:02}.720p.WEB-DL"}}"#,
        quoted(path)
    )
}

/// Episode 1 sound and adopted, episode 2 damaged and refused, through the
/// adoption API: the sound episode and the damaged file.
fn library(server: &Server, cfg: &Config) -> (Job, PathBuf) {
    let folder = season(cfg);
    let sound = folder.join("Fixture Series - S01E01.mp4");
    fs::write(&sound, demo_lasting(30)).unwrap();
    let broken = folder.join("Fixture Series - S01E02.mkv");
    fs::write(&broken, damaged()).unwrap();
    let body = format!(
        r#"{{"apply":true,"entries":[{},{}]}}"#,
        adoption(1, &sound),
        adoption(2, &broken)
    );
    let report = server.ok("POST", "/api/library/adopt", Some(&body));
    let entries = rows(&report, "entries");
    assert_eq!(text(&entries[0], "action"), "adopted");
    let refused = &entries[1];
    assert_eq!(
        text(refused, "action"),
        "damaged",
        "{}",
        json::stringify(refused)
    );
    assert!(text(refused, "reason").contains("hold only zero bytes"));
    let damage = refused.get("damage").unwrap();
    assert_eq!(text(damage, "kind"), "zero_blocks");
    assert_eq!(
        damage.get("first_zero_offset").and_then(Value::as_u64),
        Some(0)
    );
    assert!(text(damage, "container_error").starts_with("Unsupported media format"));
    assert!(refused.get("job_id").is_none());
    assert_eq!(report.get("adopted").and_then(Value::as_u64), Some(1));
    // Nothing was adopted for the damaged file, and it is as it was.
    assert_eq!(library_ids(&server.engine).len(), 1);
    assert_eq!(fs::read(&broken).unwrap(), damaged());
    let id = text(&entries[0], "job_id");
    (server.job(id), broken)
}

/// The engine's child of `parent`, the new version a replacement records.
fn child(server: &Server, parent: &str) -> Option<Job> {
    lock(&server.engine.store)
        .unwrap()
        .list()
        .unwrap()
        .into_iter()
        .find(|job| job.upgrade_parent.as_deref() == Some(parent))
}

fn replace(server: &Server, item: &str) -> Value {
    let body = format!(r#"{{"action":"replace","items":[{item}]}}"#);
    server.ok("POST", "/api/library/replace/control", Some(&body))
}

const EPISODE_2: &str = r#"{"kind":"episode","tmdb_id":42,"season":1,"episode":2}"#;

#[test]
fn adoption_and_the_library_check_tell_a_damaged_file_apart() {
    let directory = Directory::new();
    let (catalog, provider) = (catalog(), Provider::open());
    provider.releases(Vec::new());
    let cfg = config(&directory, &catalog, &provider);
    let server = Server::open(cfg.clone());
    let (sound, broken) = library(&server, &cfg);

    // A preview tells the same, and adopts nothing either.
    let body = format!(r#"{{"entries":[{}]}}"#, adoption(2, &broken));
    let preview = server.ok("POST", "/api/library/adopt", Some(&body));
    assert_eq!(text(&rows(&preview, "entries")[0], "action"), "damaged");

    let idle = server.ok("GET", "/api/library/check", None);
    assert_eq!(text(&idle, "state"), "idle");
    let started = server.ok(
        "POST",
        "/api/library/check/control",
        Some(r#"{"action":"start"}"#),
    );
    assert_eq!(text(&started, "state"), "listing");
    let (status, _) = server.call(
        "POST",
        "/api/library/check/control",
        Some(r#"{"action":"start"}"#),
    );
    assert_eq!(status, 400, "one check at a time");
    for _ in 0..20 {
        if !server.engine.library_check_step().unwrap() {
            break;
        }
    }
    let report = server.ok("GET", "/api/library/check?limit=10", None);
    assert_eq!(text(&report, "state"), "finished");
    assert_eq!(report.get("files").and_then(Value::as_u64), Some(2));
    assert_eq!(report.get("sound").and_then(Value::as_u64), Some(1));
    assert_eq!(report.get("damaged").and_then(Value::as_u64), Some(1));
    let found = rows(&report, "items");
    assert_eq!(found.len(), 1);
    let finding = &found[0];
    assert_eq!(text(finding, "path"), broken.to_str().unwrap());
    assert_eq!(text(finding.get("damage").unwrap(), "kind"), "zero_blocks");
    // Mynou never adopted it, yet its neighbour names its title and its
    // name the episode: the finding says how to replace it.
    assert_eq!(finding.get("job_id"), Some(&Value::Null));
    let media = finding.get("media").unwrap();
    assert_eq!(media.get("tmdb_id").and_then(Value::as_u64), Some(42));
    assert_eq!(media.get("episode").and_then(Value::as_u64), Some(2));
    let item = finding.get("replace").unwrap();
    assert_eq!(text(item, "kind"), "episode");
    assert_eq!(text(item, "path"), broken.to_str().unwrap());
    // Checking changed nothing.
    assert_eq!(fs::read(&broken).unwrap(), damaged());
    assert_eq!(fs::read(&sound.imports[0]).unwrap(), demo_lasting(30));

    // A check of one season, cancelled after its first file, resumes.
    let started = server.ok(
        "POST",
        "/api/library/check/control",
        Some(r#"{"action":"start","kind":"series","tmdb_id":42,"season":1}"#),
    );
    let run = started.get("run").and_then(Value::as_u64).unwrap();
    assert_eq!(run, 2);
    assert!(server.engine.library_check_step().unwrap());
    assert!(server.engine.library_check_step().unwrap());
    let cancelled = server.ok(
        "POST",
        "/api/library/check/control",
        Some(r#"{"action":"cancel"}"#),
    );
    assert_eq!(text(&cancelled, "state"), "cancelled");
    assert_eq!(cancelled.get("checked").and_then(Value::as_u64), Some(1));
    assert_eq!(cancelled.get("resumable"), Some(&Value::Bool(true)));
    assert!(!server.engine.library_check_step().unwrap());
    server.ok(
        "POST",
        "/api/library/check/control",
        Some(r#"{"action":"resume"}"#),
    );
    for _ in 0..20 {
        if !server.engine.library_check_step().unwrap() {
            break;
        }
    }
    let report = server.ok("GET", "/api/library/check", None);
    assert_eq!(text(&report, "state"), "finished");
    assert_eq!(report.get("checked").and_then(Value::as_u64), Some(2));
    assert_eq!(report.get("damaged").and_then(Value::as_u64), Some(1));
    // A cursor of the first check is refused.
    let (status, _) = server.call("GET", "/api/library/check?after=1.0", None);
    assert_eq!(status, 400);
}

#[test]
fn a_replacement_takes_the_damaged_files_place_only_once_it_is_in_place() {
    let directory = Directory::new();
    let (catalog, provider) = (catalog(), Provider::open());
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
    let server = Server::open(cfg.clone());
    let (_, broken) = library(&server, &cfg);
    let placed = broken.with_extension("mp4");

    // A preview names the file and queues nothing.
    let body = format!(r#"{{"action":"preview","items":[{EPISODE_2}]}}"#);
    let preview = server.ok("POST", "/api/library/replace/control", Some(&body));
    let listed = rows(&preview, "items");
    assert_eq!(listed.len(), 1);
    assert_eq!(text(&listed[0], "path"), broken.to_str().unwrap());
    assert_eq!(text(&listed[0], "title"), "Fixture Series");
    assert!(server.replacements().is_empty());

    let asked = replace(&server, EPISODE_2);
    assert_eq!(text(&rows(&asked, "items")[0], "status"), "waiting");
    server.settle_replacements();
    let entry = &server.replacements()[0];
    assert_eq!(
        text(entry, "status"),
        "queued",
        "{}",
        json::stringify(entry)
    );
    assert_eq!(text(entry, "release_title"), RELEASE);
    assert_eq!(text(entry.get("damage").unwrap(), "kind"), "zero_blocks");
    // The file Mynou did not know was adopted where it is, as the parent of
    // its replacement.
    let parent = server.job(text(entry, "parent_job_id"));
    assert_eq!(parent.imports, [broken.to_str().unwrap()]);
    let new = server.job(text(entry, "replacement_job_id"));
    assert!(new.replacement);
    assert_eq!(new.upgrade_parent.as_deref(), Some(parent.id.as_str()));
    assert_eq!(new.release.as_ref().unwrap().title, RELEASE);

    // Until the new copy is in place, the damaged file stays as it is.
    for _ in 0..4_000 {
        if !placed.exists() {
            assert_eq!(fs::read(&broken).unwrap(), damaged());
        }
        if server.job(&new.id).state == "ready" {
            break;
        }
        assert_ne!(server.job(&new.id).state, "failed");
        server.engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    let ready = run_until(&server.engine, &new.id, "ready");
    assert_eq!(ready.imports, [placed.to_str().unwrap()]);
    assert_eq!(fs::read(&placed).unwrap(), DEMO);
    // Then the damaged file, of another name, is gone.
    assert!(!broken.exists());
    let library = library_ids(&server.engine);
    assert!(library.contains(&new.id) && !library.contains(&parent.id));
    assert_eq!(text(&server.replacements()[0], "status"), "replaced");
    // No temporary file is left beside it.
    let names: Vec<_> = fs::read_dir(placed.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().all(|name| !name.starts_with('.')), "{names:?}");
}

#[test]
fn a_season_replaces_only_its_damaged_files() {
    let directory = Directory::new();
    let (catalog, provider) = (catalog(), Provider::open());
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
    let server = Server::open(cfg.clone());
    let (sound, broken) = library(&server, &cfg);
    let asked = replace(
        &server,
        r#"{"kind":"season","tmdb_id":42,"season":1,"title":"Fixture Series","year":2024}"#,
    );
    assert_eq!(rows(&asked, "items").len(), 2);
    server.settle_replacements();
    let entries = server.replacements();
    let by_path = |path: &Path| {
        entries
            .iter()
            .find(|entry| text(entry, "path") == path.to_str().unwrap())
            .unwrap()
    };
    // The sound episode is checked and kept; no season pack is looked for
    // a series Mynou does not follow, so the damaged one is searched alone.
    assert_eq!(
        text(by_path(Path::new(&sound.imports[0])), "status"),
        "sound"
    );
    let damaged_entry = by_path(broken.as_path());
    assert_eq!(text(damaged_entry, "status"), "queued");
    assert!(child(&server, &sound.id).is_none());
    let new = text(damaged_entry, "replacement_job_id").to_owned();
    run_until(&server.engine, &new, "ready");
    assert_eq!(fs::read(&sound.imports[0]).unwrap(), demo_lasting(30));
    assert_eq!(fs::read(broken.with_extension("mp4")).unwrap(), DEMO);
}

#[test]
fn a_failed_or_cancelled_replacement_leaves_the_file_as_it_was() {
    let directory = Directory::new();
    let (catalog, provider) = (catalog(), Provider::open());
    // The only release is damaged too.
    let bad = Torrent::single(
        &directory.0.join("bad"),
        &format!("{RELEASE}.mp4"),
        damaged_download(),
    );
    let seed = Seeder::open(&directory.0.join("seed"), &[&bad]);
    provider.releases(vec![release(
        RELEASE,
        &bad.magnet(seed.client.listen_port()),
        5,
    )]);
    let cfg = config(&directory, &catalog, &provider);
    let server = Server::open(cfg.clone());
    let (_, broken) = library(&server, &cfg);
    let placed = broken.with_extension("mp4");

    // Cancelled before its check: nothing is searched or recorded.
    replace(&server, EPISODE_2);
    let cancel = server.ok(
        "POST",
        "/api/library/replace/control",
        Some(r#"{"action":"cancel"}"#),
    );
    assert_eq!(
        cancel.get("downloads_cancelled").and_then(Value::as_u64),
        Some(0)
    );
    assert!(!server.engine.replacement_step().unwrap());
    assert_eq!(text(&server.replacements()[0], "status"), "cancelled");
    assert_eq!(lock(&server.engine.store).unwrap().list().unwrap().len(), 1);

    // The download is damaged too: its import is refused.
    replace(&server, EPISODE_2);
    server.settle_replacements();
    let entry = server.replacements().pop().unwrap();
    assert_eq!(
        text(&entry, "status"),
        "queued",
        "{}",
        json::stringify(&entry)
    );
    let new = text(&entry, "replacement_job_id").to_owned();
    let parent = text(&entry, "parent_job_id").to_owned();
    run_until_settled(&server, &new);
    let failed = server.job(&new);
    assert_eq!(failed.state, "failed");
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("damaged_download")),
        "{:?}",
        failed.last_error
    );
    assert_eq!(fs::read(&broken).unwrap(), damaged());
    assert!(!placed.exists());
    assert!(library_ids(&server.engine).contains(&parent));
    // The release is refused for the title: the next search passes over it.
    assert!(
        server
            .job(&parent)
            .rejected_releases
            .contains(&RELEASE.to_owned())
    );
    let entry = server.replacements().pop().unwrap();
    assert_eq!(text(&entry, "status"), "failed");
    replace(&server, EPISODE_2);
    server.settle_replacements();
    let entry = server.replacements().pop().unwrap();
    assert_eq!(
        text(&entry, "status"),
        "no_release",
        "{}",
        json::stringify(&entry)
    );
    assert_eq!(fs::read(&broken).unwrap(), damaged());
}

#[test]
fn cancelling_a_queued_replacement_cancels_its_download_and_keeps_the_file() {
    let directory = Directory::new();
    let (catalog, provider) = (catalog(), Provider::open());
    // No peer answers on that port: the download could never finish.
    let fresh = Torrent::single(
        &directory.0.join("fresh"),
        &format!("{RELEASE}.mp4"),
        DEMO.to_vec(),
    );
    provider.releases(vec![release(RELEASE, &fresh.magnet(1), 5)]);
    let cfg = config(&directory, &catalog, &provider);
    let server = Server::open(cfg.clone());
    let (_, broken) = library(&server, &cfg);
    replace(&server, EPISODE_2);
    server.settle_replacements();
    let entry = server.replacements().pop().unwrap();
    assert_eq!(text(&entry, "status"), "queued");
    let new = text(&entry, "replacement_job_id").to_owned();
    let id = entry.get("id").and_then(Value::as_u64).unwrap();
    let cancel = server.ok(
        "POST",
        "/api/library/replace/control",
        Some(&format!(r#"{{"action":"cancel","ids":[{id}]}}"#)),
    );
    assert_eq!(
        cancel.get("downloads_cancelled").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(server.job(&new).state, "cancelled");
    assert_eq!(text(&server.replacements()[0], "status"), "cancelled");
    for _ in 0..5 {
        server.engine.tick().unwrap();
    }
    assert_eq!(server.job(&new).state, "cancelled");
    assert_eq!(fs::read(&broken).unwrap(), damaged());
    assert!(!broken.with_extension("mp4").exists());
}

#[test]
fn an_excluded_title_is_not_replaced() {
    let directory = Directory::new();
    let (catalog, provider) = (catalog(), Provider::open());
    provider.releases(Vec::new());
    let cfg = config(&directory, &catalog, &provider);
    let server = Server::open(cfg.clone());
    let (sound, broken) = library(&server, &cfg);
    server.ok(
        "POST",
        "/api/exclusions/control",
        Some(r#"{"action":"add","items":[{"kind":"series","tmdb_id":42}]}"#),
    );
    for item in [
        EPISODE_2.to_owned(),
        r#"{"kind":"season","tmdb_id":42,"season":1}"#.to_owned(),
        format!(r#"{{"job_id":"{}"}}"#, sound.id),
    ] {
        let body = format!(r#"{{"action":"replace","items":[{item}]}}"#);
        let (status, reply) = server.call("POST", "/api/library/replace/control", Some(&body));
        assert_eq!(status, 409, "{item}: {}", json::stringify(&reply));
        assert!(text(&reply, "error").starts_with("Excluded:"));
    }
    assert!(server.replacements().is_empty());
    assert!(!server.engine.replacement_step().unwrap());
    assert_eq!(fs::read(&broken).unwrap(), damaged());

    // Lifted, the same request is accepted.
    server.ok(
        "POST",
        "/api/exclusions/control",
        Some(r#"{"action":"remove","items":[{"kind":"series","tmdb_id":42}]}"#),
    );
    let asked = replace(&server, EPISODE_2);
    assert_eq!(rows(&asked, "items").len(), 1);
}

/// Ticks until the job `id` is ready, failed or cancelled.
fn run_until_settled(server: &Server, id: &str) {
    for _ in 0..4_000 {
        let state = server.job(id).state;
        if matches!(state.as_str(), "ready" | "failed" | "cancelled") {
            return;
        }
        server.engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    panic!("Job {id} did not settle");
}
