//! Automatic pack acquisition uses synthetic catalog/indexer metadata and local peers.
use crate::automatic_pack_support;
use crate::library_support;
use crate::series_support;
use crate::torrent_network_support;
use crate::transfer_support;
use automatic_pack_support::*;
use library_support::{Directory, run_until};
use mynou::{
    engine::{Engine, lock},
    integrations,
    json::Value,
    pack::AutoPackRequest,
};
use series_support::{Catalog, episode, id, request};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};
use transfer_support::{BLOCK, RecordingProxy, Seeder, Torrent, engine_config, payload, wait};

fn catalog() -> Catalog {
    Catalog::open(
        (1..=2)
            .map(|n| episode(1, n, Some("2024-01-01"), "Catalog episode"))
            .collect(),
    )
}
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
    files.push(("unneeded.bin".into(), payload(BLOCK * 8, 71)));
    files.push(("untouched.txt".into(), payload(BLOCK, 79)));
    Torrent::multiple(&directory.0.join(name), "Fixture.Series.S01", files)
}
fn tracked(engine: &Engine) -> String {
    id(&engine
        .track_series_with_policy(&request(), false, false, false)
        .unwrap())
    .into()
}

#[test]
fn ranking_and_metadata_fallback_cover_every_missing_episode_without_mutation() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let missing = torrent(&directory, "missing", &[1]);
    let complete = torrent(&directory, "complete", &[1, 2]);
    let wrong = provider.metadata_url("missing", fs::read(&missing.path).unwrap());
    let good = provider.metadata_url("complete", fs::read(&complete.path).unwrap());
    provider.releases(vec![
        release("Fixture.Series.S01.1080p", &wrong, 900),
        release("Fixture.Series.S01.Complete.1080p", &good, 2),
        release("Fixture.Series.S01.Complete.720p", &good, 999),
        release("Fixture.Series.S02.1080p", &good, 1000),
        release("Fixture.Series.S01E01.1080p", &good, 1000),
        release("Fixture.Series.2023.S01.1080p", &good, 1000),
    ]);
    let cfg = configure(
        catalog.config(&directory.0.join("engine")),
        &provider,
        r#"{"resolutions":[1080,720]}"#,
    );
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    let series = tracked(&engine);
    let before = snapshot(&cfg.store_dir);
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    assert_eq!(selected_title(&report), "Fixture.Series.S01.Complete.1080p");
    assert_eq!(
        report
            .get("metadata_decisions")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(report.get("mapping").unwrap().as_array().unwrap().len(), 2);
    assert_eq!(report.get("rejected").unwrap().as_array().unwrap().len(), 3);
    no_sources(&report);
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
    assert_eq!(snapshot(&cfg.store_dir), before);
    let mut ordinary = request();
    ordinary.kind = "episode".into();
    ordinary.season = 1;
    ordinary.episode = 1;
    let normal = integrations::search_report(&cfg, &ordinary).unwrap();
    assert_eq!(normal.get("accepted").unwrap().as_array().unwrap().len(), 1);
    assert!(
        normal.get("accepted").unwrap().as_array().unwrap()[0]
            .get("title")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("S01E01")
    );
}

#[test]
fn magnet_preview_requests_only_metadata_then_bound_jobs_import_from_one_partial_transfer() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let torrent = torrent(&directory, "media", &[1, 2]);
    let seed = Seeder::open(&directory.0.join("seed"), &[&torrent]);
    let proxy = RecordingProxy::open(seed.client.listen_port());
    provider.releases(vec![release(
        "Fixture.Series.S01.Complete.1080p",
        &torrent.magnet(proxy.port),
        8,
    )]);
    let mut cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    cfg.downloads = engine_config(&directory.0.join("engine")).downloads;
    cfg.downloads_enabled = true;
    cfg.max_attempts = 1;
    cfg.workers = 1;
    let engine = Engine::open(cfg.clone()).unwrap();
    let series = tracked(&engine);
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    assert!(proxy.requests.lock().unwrap().is_empty());
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
    assert!(engine.transfers().unwrap().as_array().unwrap().is_empty());
    no_sources(&report);
    let applied = engine.search_packs(&series, &apply(&report)).unwrap();
    assert_eq!(
        applied.get("submission").unwrap().get("submitted"),
        Some(&Value::Number(2.0))
    );
    let jobs = lock(&engine.store).unwrap().list().unwrap();
    assert_eq!(jobs.len(), 2);
    for job in &jobs {
        let origin = job.pack_origin.as_ref().unwrap();
        assert_eq!(origin.series_id, series);
        assert_eq!(origin.torrent_id, torrent.id);
        assert_eq!(
            origin.candidate_id,
            report
                .get("selected_candidate_id")
                .unwrap()
                .as_str()
                .unwrap()
        );
        assert!(job.release.is_none());
        assert!(job.download_id.is_none());
        assert_eq!(mynou::store::Job::from_json(&job.to_json()).unwrap(), *job);
    }
    assert!(proxy.requests.lock().unwrap().is_empty());
    wait(|| {
        engine.tick().unwrap();
        lock(&engine.store)
            .unwrap()
            .list()
            .unwrap()
            .iter()
            .all(|job| job.download_id.is_some())
    });
    proxy.payloads_enabled.store(true, Ordering::Release);
    for job in jobs {
        let ready = run_until(&engine, &job.id, "ready");
        assert_eq!(
            fs::read(&ready.imports[0]).unwrap(),
            include_bytes!("fixtures/demo.mp4")
        );
        assert!(ready.release.is_none());
    }
    let transfer = engine.transfer(&torrent.id).unwrap();
    assert_eq!(transfer.get("selected_ready"), Some(&Value::Bool(true)));
    assert_eq!(transfer.get("ready"), Some(&Value::Bool(false)));
    assert!(
        !cfg.downloads
            .data_dir
            .join(&torrent.id)
            .join("Fixture.Series.S01/untouched.txt")
            .exists()
    );
    let saved = lock(&engine.store).unwrap().list().unwrap();
    drop(engine);
    proxy.wait_idle();
    let engine = Engine::open(cfg).unwrap();
    assert_eq!(lock(&engine.store).unwrap().list().unwrap(), saved);
    let calls = provider.calls.lock().unwrap().len();
    let empty = engine
        .search_packs(
            &series,
            &AutoPackRequest {
                apply: true,
                ..preview(1)
            },
        )
        .unwrap();
    assert_eq!(empty.get("scope_empty"), Some(&Value::Bool(true)));
    assert_eq!(provider.calls.lock().unwrap().len(), calls);
}

#[test]
fn policy_and_existing_terminal_requests_restrict_the_scope_without_resurrection() {
    let directory = Directory::new();
    let provider = Provider::open();
    let catalog = Catalog::open(vec![
        episode(1, 1, Some("2024-01-01"), "Earlier"),
        episode(1, 2, Some("2024-01-02"), "Excluded"),
        episode(1, 3, Some("2024-01-03"), "Missing"),
        episode(1, 4, Some("2100-01-01"), "Future"),
        episode(1, 5, None, "Undated"),
    ]);
    let torrent = torrent(&directory, "media", &[1, 2, 3, 4, 5]);
    let url = provider.metadata_url("policy", fs::read(&torrent.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &url, 1)]);
    let engine = Engine::open_for_management(configure(
        catalog.config(&directory.0.join("engine")),
        &provider,
        "{}",
    ))
    .unwrap();
    let series = tracked(&engine);
    engine
        .configure_series(&series, None, None, Some(Some("2024-01-02".into())))
        .unwrap();
    engine.monitor_series_episode(&series, 1, 2, false).unwrap();
    let mut existing = request();
    existing.kind = "episode".into();
    existing.season = 1;
    existing.episode = 3;
    let queued = engine.submit(existing).unwrap().remove(0);
    engine.cancel(&queued.id).unwrap();
    let calls = provider.calls.lock().unwrap().len();
    let report = engine
        .search_packs(
            &series,
            &AutoPackRequest {
                apply: true,
                ..preview(1)
            },
        )
        .unwrap();
    assert_eq!(report.get("scope_empty"), Some(&Value::Bool(true)));
    assert_eq!(provider.calls.lock().unwrap().len(), calls);
    assert_eq!(
        lock(&engine.store)
            .unwrap()
            .get(&queued.id)
            .unwrap()
            .unwrap()
            .state,
        "cancelled"
    );
    assert_eq!(lock(&engine.store).unwrap().list().unwrap().len(), 1);
}

#[test]
fn changed_policy_during_metadata_discards_the_entire_acquisition() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let torrent = torrent(&directory, "media", &[1, 2]);
    let url = provider.metadata_url("race", fs::read(&torrent.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &url, 1)]);
    let engine = Engine::open_for_management(configure(
        catalog.config(&directory.0.join("engine")),
        &provider,
        "{}",
    ))
    .unwrap();
    let series = tracked(&engine);
    provider.blocked.store(true, Ordering::Release);
    let worker = engine.clone();
    let worker_id = series.clone();
    let handle = thread::spawn(move || {
        worker.search_packs(
            &worker_id,
            &AutoPackRequest {
                apply: true,
                ..preview(1)
            },
        )
    });
    provider.wait_metadata();
    engine.monitor_series_episode(&series, 1, 2, false).unwrap();
    provider.blocked.store(false, Ordering::Release);
    assert!(
        handle
            .join()
            .unwrap()
            .unwrap_err()
            .contains("scope changed")
    );
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
}

#[test]
fn a_catalog_refresh_without_a_revision_change_also_invalidates_the_captured_scope() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let torrent = torrent(&directory, "media", &[1, 2]);
    let url = provider.metadata_url("catalog-race", fs::read(&torrent.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &url, 1)]);
    let engine = Engine::open_for_management(configure(
        catalog.config(&directory.0.join("engine")),
        &provider,
        "{}",
    ))
    .unwrap();
    let series = tracked(&engine);
    let before = engine.series_record(&series).unwrap();
    provider.blocked.store(true, Ordering::Release);
    let worker = engine.clone();
    let worker_id = series.clone();
    let handle = thread::spawn(move || {
        worker.search_packs(
            &worker_id,
            &AutoPackRequest {
                apply: true,
                ..preview(1)
            },
        )
    });
    provider.wait_metadata();
    catalog.episodes(
        1,
        vec![
            episode(1, 1, Some("2024-01-01"), "Changed title"),
            episode(1, 2, Some("2024-01-01"), "Catalog episode"),
        ],
    );
    let refreshed = engine.refresh_series(&series).unwrap();
    assert_eq!(before.get("revision"), refreshed.get("revision"));
    provider.blocked.store(false, Ordering::Release);
    assert!(
        handle
            .join()
            .unwrap()
            .unwrap_err()
            .contains("scope changed")
    );
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
}

#[test]
fn changed_metadata_breaks_preview_guards_and_queued_hash_binding_before_payload() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let original = torrent(&directory, "original", &[1, 2]);
    let changed = Torrent::multiple(
        &directory.0.join("changed"),
        "Fixture.Series.S01",
        vec![
            ("S01E01.mp4".into(), payload(BLOCK, 3)),
            ("S01E02.mp4".into(), payload(BLOCK, 5)),
        ],
    );
    let url = provider.metadata_url("mutable", fs::read(&original.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &url, 1)]);
    let mut cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    cfg.downloads = engine_config(&directory.0.join("engine")).downloads;
    cfg.downloads_enabled = true;
    cfg.max_attempts = 1;
    let engine = Engine::open(cfg.clone()).unwrap();
    let series = tracked(&engine);
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    provider.response("/metadata-mutable", 200, fs::read(&changed.path).unwrap());
    assert!(
        engine
            .search_packs(&series, &apply(&report))
            .unwrap_err()
            .contains("candidate changed")
    );
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
    engine
        .search_packs(
            &series,
            &AutoPackRequest {
                apply: true,
                ..preview(1)
            },
        )
        .unwrap();
    let jobs = lock(&engine.store).unwrap().list().unwrap();
    let mut forged = jobs[0].clone();
    forged.pack_origin = None;
    assert!(
        lock(&engine.store)
            .unwrap()
            .update(forged)
            .unwrap_err()
            .contains("immutable")
    );
    provider.response("/metadata-mutable", 200, fs::read(&original.path).unwrap());
    for job in jobs {
        let failed = run_until(&engine, &job.id, "failed");
        assert!(
            failed
                .last_error
                .unwrap()
                .contains("Torrent identity differs")
        );
        assert_eq!(failed.pack_origin.unwrap().torrent_id, changed.id);
    }
    assert!(engine.transfers().unwrap().as_array().unwrap().is_empty());
    let saved = lock(&engine.store).unwrap().list().unwrap();
    drop(engine);
    let engine = Engine::open(cfg).unwrap();
    assert_eq!(lock(&engine.store).unwrap().list().unwrap(), saved);
}

#[test]
fn metadata_work_obeys_the_shared_deadline_and_read_only_apply_rejects_before_io() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let torrent = torrent(&directory, "media", &[1, 2]);
    let url = provider.metadata_url("deadline", fs::read(&torrent.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &url, 1)]);
    let cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    let series = tracked(&engine);
    let before = snapshot(&cfg.store_dir);
    provider.blocked.store(true, Ordering::Release);
    let result = engine.search_packs_before(
        &series,
        &AutoPackRequest {
            apply: true,
            ..preview(1)
        },
        Instant::now() + Duration::from_millis(150),
    );
    provider.blocked.store(false, Ordering::Release);
    assert!(result.is_err());
    assert_eq!(snapshot(&cfg.store_dir), before);
    drop(engine);
    // Closing checkpoints each index's redo log; the preview writes nothing.
    let before = snapshot(&cfg.store_dir);
    let readonly = Engine::open_for_preview(cfg.clone()).unwrap();
    let calls = provider.calls.lock().unwrap().len();
    assert!(
        readonly
            .search_packs(
                &series,
                &AutoPackRequest {
                    apply: true,
                    ..preview(1)
                }
            )
            .unwrap_err()
            .contains("writable")
    );
    assert_eq!(provider.calls.lock().unwrap().len(), calls);
    let report = readonly.search_packs(&series, &preview(1)).unwrap();
    no_sources(&report);
    assert_eq!(snapshot(&cfg.store_dir), before);
}

#[test]
fn metadata_candidate_limit_is_explicit_and_does_not_reach_a_ninth_pack() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let missing = torrent(&directory, "missing", &[1]);
    let complete = torrent(&directory, "complete", &[1, 2]);
    let wrong = provider.metadata_url("missing", fs::read(&missing.path).unwrap());
    let good = provider.metadata_url("complete", fs::read(&complete.path).unwrap());
    let mut releases: Vec<_> = (1..=8)
        .map(|n| {
            release(
                &format!("Fixture.Series.S01.1080p.Group{n}"),
                &wrong,
                100 - n,
            )
        })
        .collect();
    releases.push(release("Fixture.Series.S01.1080p.Last", &good, 1));
    provider.releases(releases);
    let engine = Engine::open_for_management(configure(
        catalog.config(&directory.0.join("engine")),
        &provider,
        "{}",
    ))
    .unwrap();
    let series = tracked(&engine);
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    assert_eq!(report.get("selected_candidate_id"), Some(&Value::Null));
    assert_eq!(
        report
            .get("metadata_decisions")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        8
    );
    assert!(
        !provider
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.contains("metadata-complete"))
    );
    no_sources(&report);
    assert!(
        engine
            .search_packs(
                &series,
                &AutoPackRequest {
                    apply: true,
                    ..preview(1)
                }
            )
            .is_err()
    );
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
}

#[test]
fn torznab_pack_search_queries_a_season_without_an_episode_parameter() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let torrent = torrent(&directory, "media", &[1, 2]);
    let url = provider.metadata_url("torznab", fs::read(&torrent.path).unwrap());
    provider.response("/indexer", 200, format!("<rss><channel><item><title>Fixture.Series.S01.1080p</title><enclosure url=\"{}\"/><seeders>5</seeders></item></channel></rss>", url.replace('&', "&amp;")).into_bytes());
    let mut cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    cfg.sources[0].kind = "torznab".into();
    let engine = Engine::open_for_management(cfg).unwrap();
    let series = tracked(&engine);
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    assert_eq!(selected_title(&report), "Fixture.Series.S01.1080p");
    let calls = provider.calls.lock().unwrap();
    let query = calls
        .iter()
        .find(|request| request.contains("/indexer"))
        .unwrap();
    assert!(query.contains("t=tvsearch"));
    assert!(query.contains("season=1"));
    assert!(!query.contains("&ep="));
    no_sources(&report);
}

#[test]
fn opt_in_series_monitoring_prefers_a_resolved_pack_and_defaults_keep_individual_requests() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let torrent = torrent(&directory, "media", &[1, 2]);
    let url = provider.metadata_url("monitoring", fs::read(&torrent.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &url, 1)]);
    let normal = Engine::open_for_management(configure(
        catalog.config(&directory.0.join("normal")),
        &provider,
        "{}",
    ))
    .unwrap();
    let record = normal.track_series(&request(), false, false).unwrap();
    assert_eq!(record.get("submitted"), Some(&Value::Number(2.0)));
    assert!(
        lock(&normal.store)
            .unwrap()
            .list()
            .unwrap()
            .iter()
            .all(|job| job.pack_origin.is_none() && job.request.source_url.is_none())
    );
    assert!(provider.calls.lock().unwrap().is_empty());
    // While downloads are off, preferring packs searches nothing.
    let mut paused = configure(catalog.config(&directory.0.join("paused")), &provider, "{}");
    paused.series_packs_enabled = true;
    let paused = Engine::open_for_management(paused).unwrap();
    let record = paused.track_series(&request(), false, false).unwrap();
    assert_eq!(record.get("submitted"), Some(&Value::Number(2.0)));
    assert!(provider.calls.lock().unwrap().is_empty());
    let mut cfg = configure(catalog.config(&directory.0.join("packs")), &provider, "{}");
    cfg.series_packs_enabled = true;
    cfg.downloads_enabled = true;
    let engine = Engine::open_for_management(cfg).unwrap();
    let record = engine.track_series(&request(), false, false).unwrap();
    assert_eq!(record.get("submitted"), Some(&Value::Number(2.0)));
    assert!(
        lock(&engine.store)
            .unwrap()
            .list()
            .unwrap()
            .iter()
            .all(|job| job.pack_origin.is_some()
                && job.request.source_url.as_deref() == Some(url.as_str()))
    );
}

#[test]
fn monitored_pack_preference_waits_for_a_finished_season_and_falls_back_for_unresolved_packs() {
    let directory = Directory::new();
    let provider = Provider::open();
    let catalog = Catalog::open(vec![
        episode(1, 1, Some("2100-01-01"), "Future first"),
        episode(1, 2, Some("2100-01-02"), "Future second"),
    ]);
    let torrent = torrent(&directory, "media", &[1, 2]);
    let url = provider.metadata_url("newly-aired", fs::read(&torrent.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &url, 1)]);
    let mut cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    cfg.series_packs_enabled = true;
    cfg.downloads_enabled = true;
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    let record = engine.track_series(&request(), false, false).unwrap();
    let series = id(&record).to_owned();
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
    assert!(provider.calls.lock().unwrap().is_empty());
    catalog.episodes(
        1,
        vec![
            episode(1, 1, Some("2024-01-01"), "Aired first"),
            episode(1, 2, Some("2100-01-02"), "Future second"),
        ],
    );
    // The season still airs: its first episode comes on its own, without a pack search.
    let refreshed = engine.refresh_series(&series).unwrap();
    assert_eq!(refreshed.get("submitted"), Some(&Value::Number(1.0)));
    let job = lock(&engine.store).unwrap().list().unwrap().remove(0);
    assert_eq!(job.request.episode, 1);
    assert!(job.pack_origin.is_none());
    assert!(
        !provider
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.contains("metadata-newly-aired"))
    );
    let calls = provider.calls.lock().unwrap().len();
    assert_eq!(
        engine.refresh_series(&series).unwrap().get("submitted"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(provider.calls.lock().unwrap().len(), calls);
    let absolute = Torrent::multiple(
        &directory.0.join("absolute"),
        "Pack",
        vec![("001.mp4".into(), vec![1]), ("002.mp4".into(), vec![1])],
    );
    let bad = provider.metadata_url("absolute", fs::read(&absolute.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.1080p", &bad, 1)]);
    // Once the season has aired, a pack is tried; one that does not resolve falls back.
    catalog.episodes(
        1,
        vec![
            episode(1, 1, Some("2024-01-01"), "Aired first"),
            episode(1, 2, Some("2024-01-02"), "Aired second"),
        ],
    );
    cfg.store_dir = directory.0.join("fallback");
    let fallback = Engine::open_for_management(cfg).unwrap();
    fallback.track_series(&request(), false, false).unwrap();
    assert!(
        lock(&fallback.store)
            .unwrap()
            .list()
            .unwrap()
            .iter()
            .all(|job| job.pack_origin.is_none() && job.request.source_url.is_none())
    );
    assert_eq!(lock(&fallback.store).unwrap().list().unwrap().len(), 2);
    assert!(
        provider
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.contains("metadata-absolute"))
    );
}

#[test]
fn monitoring_bounds_combined_pack_and_episode_submissions_to_sixty_four_per_pass() {
    let directory = Directory::new();
    let provider = Provider::open();
    let catalog = Catalog::open(
        (1..=40)
            .map(|n| episode(1, n, Some("2024-01-01"), "First season"))
            .collect(),
    );
    catalog.response("/3/tv/42",200,mynou::json::parse(r#"{"id":42,"name":"Fixture Series","first_air_date":"2024-01-01","seasons":[{"season_number":1},{"season_number":2}]}"#).unwrap());
    catalog.episodes(
        2,
        (1..=40)
            .map(|n| episode(2, n, Some("2024-01-01"), "Second season"))
            .collect(),
    );
    let first = Torrent::multiple(
        &directory.0.join("season1"),
        "Fixture.Series.S01",
        (1..=40)
            .map(|n| (format!("S01E{n:02}.mp4").into(), vec![1]))
            .collect(),
    );
    let second = Torrent::multiple(
        &directory.0.join("season2"),
        "Fixture.Series.S02",
        (1..=40)
            .map(|n| (format!("S02E{n:02}.mp4").into(), vec![1]))
            .collect(),
    );
    let first_url = provider.metadata_url("season1", fs::read(&first.path).unwrap());
    let second_url = provider.metadata_url("season2", fs::read(&second.path).unwrap());
    provider.releases(vec![
        release("Fixture.Series.S01.1080p", &first_url, 1),
        release("Fixture.Series.S02.1080p", &second_url, 1),
    ]);
    let mut cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    cfg.series_packs_enabled = true;
    cfg.downloads_enabled = true;
    let engine = Engine::open_for_management(cfg).unwrap();
    let record = engine.track_series(&request(), false, false).unwrap();
    assert_eq!(record.get("submitted"), Some(&Value::Number(64.0)));
    let jobs = lock(&engine.store).unwrap().list().unwrap();
    assert_eq!(jobs.len(), 64);
    assert_eq!(
        jobs.iter().filter(|job| job.pack_origin.is_some()).count(),
        40
    );
    assert!(
        !provider
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.contains("metadata-season2"))
    );
    let refreshed = engine.refresh_series(id(&record)).unwrap();
    assert_eq!(refreshed.get("submitted"), Some(&Value::Number(16.0)));
    let jobs = lock(&engine.store).unwrap().list().unwrap();
    assert_eq!(jobs.len(), 80);
    assert_eq!(
        jobs.iter().filter(|job| job.pack_origin.is_some()).count(),
        56
    );
}

#[test]
fn series_pack_preference_is_strictly_optional_and_disabled_for_legacy_configuration() {
    let mut value = mynou::config::default_json();
    assert!(
        !mynou::config::from_json(&value, std::path::Path::new("."))
            .unwrap()
            .series_packs_enabled
    );
    if let Value::Object(fields) = &mut value {
        fields.remove("series_packs");
    }
    assert!(
        !mynou::config::from_json(&value, std::path::Path::new("."))
            .unwrap()
            .series_packs_enabled
    );
    value.insert(
        "series_packs",
        mynou::json::parse(r#"{"enabled":true}"#).unwrap(),
    );
    assert!(
        mynou::config::from_json(&value, std::path::Path::new("."))
            .unwrap()
            .series_packs_enabled
    );
    for text in [r#"{"enabled":"true"}"#, r#"[]"#, r#"null"#] {
        value.insert("series_packs", mynou::json::parse(text).unwrap());
        assert!(mynou::config::from_json(&value, std::path::Path::new(".")).is_err());
    }
}

#[test]
fn a_revoked_torrent_generation_discards_delayed_pack_previews_and_acquisition_without_workers() {
    for apply in [false, true] {
        let directory = Directory::new();
        let catalog = catalog();
        let provider = Provider::open();
        let complete = torrent(&directory, "complete", &[1, 2]);
        let url = provider.metadata_url("complete", fs::read(&complete.path).unwrap());
        provider.releases(vec![release("Fixture.Series.S01.Complete.1080p", &url, 2)]);
        let cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
        let gate = std::sync::Arc::new(torrent_network_support::Revocable::default());
        let engine =
            Engine::open_with_network(cfg.clone(), torrent_network_support::network(&gate), false)
                .unwrap();
        let series = tracked(&engine);
        let mut query = preview(1);
        query.apply = apply;
        let before = snapshot(&cfg.store_dir);
        gate.arm();
        let worker = {
            let engine = engine.clone();
            thread::spawn(move || engine.search_packs(&series, &query))
        };
        gate.wait();
        gate.revoke_and_release();
        assert!(worker.join().unwrap().is_err());
        assert_eq!(snapshot(&cfg.store_dir), before);
        assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
    }
}

#[test]
fn automatic_pack_candidate_cannot_authorize_apply_in_a_replacement_torrent_generation() {
    let directory = Directory::new();
    let catalog = catalog();
    let provider = Provider::open();
    let complete = torrent(&directory, "complete", &[1, 2]);
    let url = provider.metadata_url("complete", fs::read(&complete.path).unwrap());
    provider.releases(vec![release("Fixture.Series.S01.Complete.1080p", &url, 2)]);
    let cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    let gate = std::sync::Arc::new(torrent_network_support::Revocable::default());
    let engine =
        Engine::open_with_network(cfg.clone(), torrent_network_support::network(&gate), false)
            .unwrap();
    let series = tracked(&engine);
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    let query = apply(&report);
    let before = snapshot(&cfg.store_dir);
    gate.generation.fetch_add(1, Ordering::AcqRel);
    assert!(
        engine
            .search_packs(&series, &query)
            .unwrap_err()
            .contains("candidate changed")
    );
    assert_eq!(snapshot(&cfg.store_dir), before);
}

#[test]
fn unresolvable_packs_leave_time_to_request_every_missing_episode() {
    let directory = Directory::new();
    let catalog = Catalog::open(vec![episode(1, 1, Some("2024-01-01"), "One")]);
    catalog.response("/3/tv/42",200,mynou::json::parse(r#"{"id":42,"name":"Fixture Series","first_air_date":"2024-01-01","seasons":[{"season_number":1},{"season_number":2}]}"#).unwrap());
    catalog.episodes(2, vec![episode(2, 1, Some("2024-01-01"), "Two")]);
    let provider = Provider::open();
    // Peers that accept and never answer: every pack's metadata times out.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in silent.incoming() {
            held.push(stream);
        }
    });
    provider.releases(
        (0..8)
            .flat_map(|n| {
                [1, 2].map(|season| {
                    release(
                        &format!("Fixture.Series.S0{season}.1080p.v{n}"),
                        &format!("http://127.0.0.1:{port}/s{season}-{n}.torrent"),
                        1,
                    )
                })
            })
            .collect(),
    );
    let mut cfg = configure(catalog.config(&directory.0.join("engine")), &provider, "{}");
    cfg.series_packs_enabled = true;
    cfg.downloads_enabled = true;
    let engine = Engine::open_for_management(cfg).unwrap();
    let record = engine.track_series(&request(), false, false).unwrap();
    assert_eq!(record.get("submitted"), Some(&Value::Number(2.0)));
    let jobs = lock(&engine.store).unwrap().list().unwrap();
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().all(|job| job.pack_origin.is_none()));
}

#[test]
fn pack_preview_uses_covered_runtime_and_a_temporary_profile() {
    let directory = Directory::new();
    let mut episodes: Vec<_> = (1..=2)
        .map(|n| episode(1, n, Some("2024-01-01"), "Episode"))
        .collect();
    for ep in &mut episodes {
        ep.insert("runtime", 30_u32);
    }
    let catalog = Catalog::open(episodes);
    let provider = Provider::open();
    let complete = torrent(&directory, "hourly", &[1, 2]);
    let url = provider.metadata_url("hourly", fs::read(&complete.path).unwrap());
    let mut row = release("Fixture.Series.S01.1080p", &url, 10);
    row.insert("size", 1_200_000_000_u32);
    provider.releases(vec![row]);
    let cfg = configure(
        catalog.config(&directory.0.join("engine")),
        &provider,
        r#"{"resolutions":[1080],"max_mb_per_hour":1000}"#,
    );
    let engine = Engine::open_for_management(cfg).unwrap();
    let series = tracked(&engine);
    let original = engine.search_packs(&series, &preview(1)).unwrap();
    assert_eq!(
        original.get("runtime_minutes").and_then(Value::as_u64),
        Some(60)
    );
    assert_eq!(original.get("selected_candidate_id"), Some(&Value::Null));
    let rejected = original.get("rejected").unwrap().as_array().unwrap();
    assert_eq!(
        rejected[0].get("mb_per_hour").and_then(Value::as_u64),
        Some(1200)
    );
    assert_eq!(rejected[0].get("lost_on"), Some(&Value::Null));
    let profile = mynou::selection::Profile::from_json(
        &mynou::json::parse(r#"{"resolutions":[1080],"max_mb_per_hour":2000}"#).unwrap(),
    )
    .unwrap();
    let changed = engine
        .search_packs_with(&series, &preview(1), Some(&profile))
        .unwrap();
    assert_eq!(selected_title(&changed), "Fixture.Series.S01.1080p");
    assert_eq!(
        changed.get("accepted").unwrap().as_array().unwrap()[0].get("lost_on"),
        Some(&Value::Null)
    );
    assert!(lock(&engine.store).unwrap().list().unwrap().is_empty());
    assert_eq!(
        engine
            .config()
            .selection
            .profile("episode")
            .unwrap()
            .1
            .max_mb_per_hour,
        Some(1000)
    );
    let mut apply = preview(1);
    apply.apply = true;
    assert!(
        engine
            .search_packs_with(&series, &apply, Some(&profile))
            .is_err()
    );
}
