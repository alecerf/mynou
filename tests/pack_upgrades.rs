//! Season packs upgrade library episodes through the pack path, with a
//! synthetic catalog, indexer, feed and local peers.
use crate::automatic_pack_support;
use crate::library_support;
use crate::series_support;
use crate::transfer_support;
use automatic_pack_support::*;
use library_support::{Directory, demo_lasting, library_ids, run_until};
use mynou::{
    config::Config,
    engine::{Engine, lock},
    json::Value,
    library::Adoption,
    store::Job,
};
use series_support::{Catalog, episode, id, request};
use std::{fs, path::PathBuf, sync::Arc};
use transfer_support::{Seeder, Torrent, engine_config};

const PACK: &str = "Fixture.Series.S01.1080p.WEB-DL";
const PROFILE: &str = r#"{"resolutions":[1080,720]}"#;

fn catalog(episodes: u32) -> Catalog {
    Catalog::open(
        (1..=episodes)
            .map(|n| episode(1, n, Some("2024-01-01"), "Catalog episode"))
            .collect(),
    )
}

/// A season pack holding `episodes`, and a file that is not a video.
fn torrent(directory: &Directory, name: &str, episodes: &[u32]) -> Torrent {
    let mut files: Vec<_> = episodes
        .iter()
        .map(|n| {
            (
                PathBuf::from(format!("S01E{n:02}.mp4")),
                include_bytes!("fixtures/demo.mp4").to_vec(),
            )
        })
        .collect();
    files.push(("notes.txt".into(), b"Fixture notes".to_vec()));
    Torrent::multiple(&directory.0.join(name), "Fixture.Series.S01", files)
}

/// An engine that downloads, with series packs on and one indexer.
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

fn tracked(engine: &Engine) -> String {
    id(&engine
        .track_series_with_policy(&request(), false, false, false)
        .unwrap())
    .into()
}

fn episode_request(number: u32) -> mynou::store::Request {
    let mut request = request();
    request.kind = "episode".into();
    request.season = 1;
    request.episode = number;
    request
}

/// An episode file another program put in the library, adopted with the
/// release it came from.
fn adopted(engine: &Engine, cfg: &Config, number: u32, release_title: &str) -> Job {
    let folder = cfg.series_root.join("Fixture Series (2024)/Season 01");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("Fixture Series - S01E{number:02}.mp4"));
    fs::write(&path, demo_lasting(30)).unwrap();
    let adoption = Adoption {
        request: episode_request(number),
        path: path.to_str().unwrap().into(),
        release_title: release_title.into(),
        monitored: true,
    };
    let report = engine.adopt(&[adoption], true).unwrap();
    let entry = &report.get("entries").unwrap().as_array().unwrap()[0];
    assert_eq!(entry.get("action").and_then(Value::as_str), Some("adopted"));
    let id = entry.get("job_id").and_then(Value::as_str).unwrap();
    lock(&engine.store).unwrap().get(id).unwrap().unwrap()
}

/// An episode Mynou imported from a file, with the release it came from.
fn imported(engine: &Arc<Engine>, directory: &Directory, number: u32, title: &str) -> Job {
    let name = format!("Fixture.Series.S01E{number:02}.mp4");
    let source = directory.0.join(name);
    fs::write(&source, demo_lasting(30)).unwrap();
    let mut request = episode_request(number);
    request.source_path = Some(source.to_str().unwrap().into());
    let id = engine.submit(request).unwrap().remove(0).id;
    run_until(engine, &id, "ready");
    engine.set_baseline(&id, title).unwrap()
}

fn children(engine: &Engine, parent: &str) -> Vec<Job> {
    lock(&engine.store)
        .unwrap()
        .list()
        .unwrap()
        .into_iter()
        .filter(|job| job.upgrade_parent.as_deref() == Some(parent))
        .collect()
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap()
}

fn rows<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).unwrap().as_array().unwrap()
}

fn metadata_read(provider: &Provider) -> bool {
    provider
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call.contains("/metadata"))
}

#[test]
fn a_season_pack_replaces_the_library_episodes_it_holds_once_each_is_imported() {
    let directory = Directory::new();
    let catalog = catalog(3);
    let provider = Provider::open();
    // Episode 3 is not in the pack.
    let pack = torrent(&directory, "pack", &[1, 2]);
    let seed = Seeder::open(&directory.0.join("seed"), &[&pack]);
    let magnet = pack.magnet(seed.client.listen_port());
    provider.releases(vec![release(PACK, &magnet, 5)]);
    let cfg = config(&directory, &catalog, &provider);
    let engine = Engine::open(cfg.clone()).unwrap();
    let series = tracked(&engine);
    let first = adopted(&engine, &cfg, 1, "Fixture.Series.S01E01.720p.WEB-DL");
    let second = imported(&engine, &directory, 2, "Fixture.Series.S01E02.720p.WEB-DL");
    let third = adopted(&engine, &cfg, 3, "Fixture.Series.S01E03.720p.WEB-DL");
    let kept = demo_lasting(30);

    let preview = engine.season_pack_upgrade(&series, 1, false).unwrap();
    no_sources(&preview);
    assert_eq!(rows(&preview, "library_episodes").len(), 3);
    assert_eq!(rows(&preview, "upgrades").len(), 2);
    assert_eq!(number(&preview, "queued"), 0);
    for parent in [&first, &second, &third] {
        assert!(children(&engine, &parent.id).is_empty());
    }

    let applied = engine.season_pack_upgrade(&series, 1, true).unwrap();
    no_sources(&applied);
    assert_eq!(number(&applied, "queued"), 2);
    assert!(children(&engine, &third.id).is_empty());
    for (parent, n) in [(&first, 1), (&second, 2)] {
        let child = children(&engine, &parent.id).remove(0);
        let file = format!("Fixture.Series.S01/S01E{n:02}.mp4");
        assert_eq!(child.pack_file.as_deref(), Some(file.as_str()));
        assert_eq!(child.pack_origin.as_ref().unwrap().torrent_id, pack.id);
        assert_eq!(child.release.as_ref().unwrap().title, PACK);
        assert_eq!(child.request.source_url.as_deref(), Some(magnet.as_str()));
        assert!(child.request.source_path.is_none());
        // Until its file from the pack is in place, the episode keeps its own.
        assert_eq!(fs::read(&parent.imports[0]).unwrap(), kept);
    }
    for parent in [&first, &second] {
        let child = children(&engine, &parent.id).remove(0);
        let ready = run_until(&engine, &child.id, "ready");
        // The pack's file takes the episode's place and name.
        assert_eq!(ready.imports, parent.imports);
        assert_eq!(
            fs::read(&ready.imports[0]).unwrap(),
            include_bytes!("fixtures/demo.mp4")
        );
    }
    let library = library_ids(&engine);
    assert!(!library.contains(&first.id));
    assert!(!library.contains(&second.id));
    assert!(library.contains(&third.id));
    // The episode the pack does not hold keeps its file.
    assert_eq!(fs::read(&third.imports[0]).unwrap(), kept);
    // A pack upgrades an episode once.
    let again = engine.season_pack_upgrade(&series, 1, true).unwrap();
    assert_eq!(number(&again, "queued"), 0);
    assert!(children(&engine, &third.id).is_empty());
}

#[test]
fn one_episode_the_pack_would_not_improve_rejects_it_for_the_season() {
    let directory = Directory::new();
    let catalog = catalog(2);
    let provider = Provider::open();
    let pack = torrent(&directory, "pack", &[1, 2]);
    let url = provider.metadata_url("pack", fs::read(&pack.path).unwrap());
    provider.releases(vec![release(PACK, &url, 5)]);
    let cfg = config(&directory, &catalog, &provider);
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    let series = tracked(&engine);
    let first = adopted(&engine, &cfg, 1, "Fixture.Series.S01E01.720p.WEB-DL");
    // The profile no longer takes 2160p, yet a 1080p pack is no better.
    let second = adopted(&engine, &cfg, 2, "Fixture.Series.S01E02.2160p.WEB-DL");
    let report = engine.season_pack_upgrade(&series, 1, true).unwrap();
    assert_eq!(number(&report, "queued"), 0);
    let candidate = &rows(&report, "candidates")[0];
    assert_eq!(
        candidate.get("decision").and_then(Value::as_str),
        Some("not_an_upgrade")
    );
    // Rejected by its name: the pack's file list is not even read.
    assert!(!metadata_read(&provider));
    assert!(children(&engine, &first.id).is_empty());
    assert!(children(&engine, &second.id).is_empty());
    // Monitoring's search judges the pack the same way.
    let checked = engine.check_upgrades(true).unwrap();
    assert_eq!(number(&checked, "queued"), 0);
    assert!(!metadata_read(&provider));
    assert!(children(&engine, &first.id).is_empty());
}

#[test]
fn monitoring_searches_a_season_pack_once_for_the_season() {
    let directory = Directory::new();
    let catalog = catalog(2);
    let provider = Provider::open();
    let pack = torrent(&directory, "pack", &[1, 2]);
    let url = provider.metadata_url("pack", fs::read(&pack.path).unwrap());
    provider.releases(vec![release(PACK, &url, 5)]);
    let cfg = config(&directory, &catalog, &provider);
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    tracked(&engine);
    let first = adopted(&engine, &cfg, 1, "Fixture.Series.S01E01.720p.WEB-DL");
    let second = adopted(&engine, &cfg, 2, "Fixture.Series.S01E02.720p.WEB-DL");
    let report = engine.check_upgrades(true).unwrap();
    assert_eq!(number(&report, "queued"), 2);
    let actions: Vec<_> = rows(&report, "entries")
        .iter()
        .filter_map(|entry| entry.get("action").and_then(Value::as_str))
        .collect();
    assert!(actions.contains(&"season_pack_queued"), "{actions:?}");
    for (parent, n) in [(&first, 1), (&second, 2)] {
        let child = children(&engine, &parent.id).remove(0);
        let file = format!("Fixture.Series.S01/S01E{n:02}.mp4");
        assert_eq!(child.pack_file.as_deref(), Some(file.as_str()));
        assert_eq!(child.pack_origin.as_ref().unwrap().torrent_id, pack.id);
    }
    // The next pass finds the pack used.
    let report = engine.check_upgrades(true).unwrap();
    assert_eq!(number(&report, "queued"), 0);
    assert_eq!(children(&engine, &first.id).len(), 1);
}

#[test]
fn a_feed_season_pack_upgrades_the_library_episodes_of_its_season() {
    let directory = Directory::new();
    let catalog = catalog(2);
    let provider = Provider::open();
    let pack = torrent(&directory, "pack", &[1, 2]);
    let url = provider.metadata_url("pack", fs::read(&pack.path).unwrap());
    provider.releases(Vec::new());
    let mut cfg = config(&directory, &catalog, &provider);
    cfg.sources[0].options.watch.enabled = true;
    cfg.monitoring.enabled = true;
    cfg.monitoring.search = false;
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    tracked(&engine);
    let first = adopted(&engine, &cfg, 1, "Fixture.Series.S01E01.720p.WEB-DL");
    let second = adopted(&engine, &cfg, 2, "Fixture.Series.S01E02.720p.WEB-DL");
    // The first poll only learns what the feed already lists.
    engine.feeds_poll(None, true).unwrap();
    let other = "http://127.0.0.1:1/other-season";
    provider.releases(vec![
        release("Fixture.Series.S02.1080p.WEB-DL", other, 5),
        release(PACK, &url, 5),
    ]);
    // The pack is read at the start of a window: a few polls route it.
    let mut queued = 0;
    for _ in 0..4 {
        let report = engine.feeds_poll(None, true).unwrap();
        let source = &rows(&report, "sources")[0];
        assert_eq!(source.get("outcome").and_then(Value::as_str), Some("ok"));
        queued += number(source, "upgrades_queued");
        if queued > 0 {
            break;
        }
    }
    assert_eq!(queued, 2);
    for parent in [&first, &second] {
        let child = children(&engine, &parent.id).remove(0);
        assert_eq!(child.release.as_ref().unwrap().title, PACK);
        assert!(child.pack_file.is_some() && child.pack_origin.is_some());
    }
}

#[test]
fn with_downloads_off_no_pack_is_searched_read_or_downloaded() {
    let directory = Directory::new();
    let catalog = catalog(2);
    let provider = Provider::open();
    let pack = torrent(&directory, "pack", &[1, 2]);
    let url = provider.metadata_url("pack", fs::read(&pack.path).unwrap());
    provider.releases(vec![release(PACK, &url, 5)]);
    let mut cfg = config(&directory, &catalog, &provider);
    cfg.downloads_enabled = false;
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    let series = tracked(&engine);
    let first = adopted(&engine, &cfg, 1, "Fixture.Series.S01E01.720p.WEB-DL");
    let calls = provider.calls.lock().unwrap().len();
    assert!(engine.season_pack_upgrade(&series, 1, false).is_err());
    assert!(engine.season_pack_upgrade(&series, 1, true).is_err());
    assert!(engine.feeds_poll(None, true).is_err());
    assert_eq!(provider.calls.lock().unwrap().len(), calls);
    assert!(children(&engine, &first.id).is_empty());
}
