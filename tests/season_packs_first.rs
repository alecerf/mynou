//! Season packs first, whoever asked for the episode: synthetic catalog,
//! indexer, accounts and local peers only.
use crate::automatic_pack_support::{Provider, apply, configure, preview, release};
use crate::library_support::{Directory, run_until};
use crate::requester_support;
use crate::series_support::{Catalog, episode, id, request};
use crate::transfer_support::{Seeder, Torrent, engine_config};
use mynou::{
    config::Config,
    engine::{Engine, lock},
    exclusions,
    indexers::Authentication,
    json::{self, Value},
    numbering::{EpisodeNumber, SourceNumber},
    store::{Job, RecordedRelease, Request},
};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

const HD: &str = r#"{"resolutions":[1080,720]}"#;

struct Stage {
    directory: Directory,
    catalog: Catalog,
    provider: Provider,
}

impl Stage {
    /// A series whose first season has `aired` episodes out, then `upcoming`.
    fn open(aired: u32, upcoming: u32) -> Self {
        let stage = Self {
            directory: Directory::new(),
            catalog: Catalog::open(Vec::new()),
            provider: Provider::open(),
        };
        stage.season(aired, upcoming);
        stage
    }
    fn season(&self, aired: u32, upcoming: u32) {
        let day = |n| {
            if n <= aired {
                "2024-01-01"
            } else {
                "2100-01-01"
            }
        };
        self.catalog.episodes(
            1,
            (1..=aired + upcoming)
                .map(|n| episode(1, n, Some(day(n)), "Catalog episode"))
                .collect(),
        );
    }
    fn torrent(&self, name: &str, episodes: &[u32]) -> Torrent {
        Torrent::multiple(
            &self.directory.0.join(name),
            "Fixture.Series.S01",
            episodes
                .iter()
                .map(|n| {
                    (
                        PathBuf::from(format!("S01E{n:02}.mp4")),
                        include_bytes!("fixtures/demo.mp4").to_vec(),
                    )
                })
                .collect(),
        )
    }
    /// The link of a pack of these episodes, whose file list can be read.
    fn pack(&self, name: &str, episodes: &[u32]) -> String {
        let torrent = self.torrent(name, episodes);
        self.provider
            .metadata_url(name, fs::read(&torrent.path).unwrap())
    }
    fn settings(&self, name: &str) -> Config {
        let root = self.directory.0.join(name);
        self.adjust(self.catalog.config(&root), name)
    }
    /// Downloads on, the indexer, and season packs preferred.
    fn adjust(&self, config: Config, name: &str) -> Config {
        let mut config = configure(config, &self.provider, HD);
        config.downloads = engine_config(&self.directory.0.join(name)).downloads;
        config.downloads_enabled = true;
        config.series_packs_enabled = true;
        config.workers = 1;
        config
    }
    /// How many times the indexer was searched.
    fn searches(&self) -> usize {
        self.calls("/indexer")
    }
    fn calls(&self, path: &str) -> usize {
        let calls = self.provider.calls.lock().unwrap();
        calls.iter().filter(|call| call.contains(path)).count()
    }
}

fn single(number: u32) -> Request {
    let mut request = request();
    request.kind = "episode".into();
    request.season = 1;
    request.episode = number;
    request
}
fn jobs(engine: &Engine) -> Vec<Job> {
    let mut jobs = lock(&engine.store).unwrap().list().unwrap();
    jobs.sort_by_key(|job| job.request.episode);
    jobs
}
/// Runs every queued request once. Requests of one second run in any order.
fn run_queued(engine: &Arc<Engine>) {
    while jobs(engine).iter().any(|job| job.state == "queued") {
        assert!(engine.tick().unwrap());
    }
}
fn job(engine: &Engine, id: &str) -> Job {
    lock(&engine.store).unwrap().get(id).unwrap().unwrap()
}
/// The release title and the pack file of a request.
fn taken(job: &Job) -> (Option<&str>, Option<&str>) {
    (
        job.release.as_ref().map(|release| release.title.as_str()),
        job.pack_file.as_deref(),
    )
}
fn file(number: u32) -> String {
    format!("Fixture.Series.S01/S01E{number:02}.mp4")
}
/// A stored request says the same once read again.
fn round_trip(job: &Job) {
    assert_eq!(Job::from_json(&job.to_json()).unwrap(), *job);
}

const PACK: &str = "Fixture.Series.S01.1080p.WEB-DL";

#[test]
fn a_watchlist_takes_one_pack_for_a_finished_season_and_keeps_its_account() {
    let stage = Stage::open(3, 0);
    let accounts = requester_support::Accounts::open();
    let torrent = stage.torrent("media", &[1, 2, 3]);
    let seed = Seeder::open(&stage.directory.0.join("seed"), &[&torrent]);
    let magnet = torrent.magnet(seed.client.listen_port());
    stage.provider.releases(vec![
        release(PACK, &magnet, 2),
        release(
            "Fixture.Series.S01E01.1080p.WEB-DL",
            "magnet:?xt=urn:btih:1111111111111111111111111111111111111111",
            900,
        ),
    ]);
    let root = stage.directory.0.join("engine");
    let mut cfg = accounts.config(&root);
    cfg.catalog = stage.catalog.config(&root).catalog;
    let cfg = stage.adjust(cfg, "engine");
    let engine = Engine::open(cfg.clone()).unwrap();
    let mut policy = requester_support::policy(&engine, "alice");
    policy.enabled = true;
    policy.destination = "family".into();
    requester_support::apply(&engine, "alice", requester_support::policy_query(policy));
    accounts.watchlist("alice", vec![requester_support::show()]);
    engine.sync_requesters().unwrap();
    let asked = jobs(&engine);
    assert_eq!(asked.len(), 3);
    assert!(asked.iter().all(|job| job.requester.is_some()));
    // The first search finds the pack for the three requests at once.
    assert!(engine.tick().unwrap());
    let bound = jobs(&engine);
    for (before, job) in asked.iter().zip(&bound) {
        assert_eq!(
            taken(job),
            (Some(PACK), Some(file(job.request.episode).as_str()))
        );
        assert_eq!(job.acquisition_url.as_deref(), Some(magnet.as_str()));
        // Still the same request, of the same account.
        assert_eq!((&job.id, &job.key), (&before.id, &before.key));
        assert_eq!(job.request, before.request);
        assert_eq!(job.requester, before.requester);
        assert_eq!(job.origin, before.origin);
        let origin = job.pack_origin.as_ref().unwrap();
        assert_eq!(origin.torrent_id, torrent.id);
        let length = include_bytes!("fixtures/demo.mp4").len() as u64;
        assert_eq!(job.release.as_ref().unwrap().size_bytes, Some(length));
        round_trip(job);
    }
    assert_eq!(stage.searches(), 1);
    // A restart loses nothing of it.
    drop(engine);
    let engine = Engine::open(cfg.clone()).unwrap();
    let family = &cfg.requesters.destinations[0].series_root;
    for job in &bound {
        let ready = run_until(&engine, &job.id, "ready");
        assert!(ready.imports[0].starts_with(&*family.to_string_lossy()));
        assert_eq!(
            fs::read(&ready.imports[0]).unwrap(),
            include_bytes!("fixtures/demo.mp4")
        );
        assert_eq!(ready.download_id.as_deref(), Some(torrent.id.as_str()));
    }
    assert_eq!(engine.transfers().unwrap().as_array().unwrap().len(), 1);
    assert_eq!(stage.searches(), 1);
    engine.sync_requesters().unwrap();
    assert!(
        requester_support::demands(&engine, "alice")
            .iter()
            .all(|demand| demand.get("state").and_then(Value::as_str) == Some("ready"))
    );
}

#[test]
fn one_episode_asked_by_hand_comes_from_a_pack_even_for_a_series_mynou_does_not_know() {
    let stage = Stage::open(2, 0);
    let pack = stage.pack("full", &[1, 2]);
    stage.provider.releases(vec![
        release(PACK, &pack, 1),
        release("Fixture.Series.S01E02.1080p.WEB-DL", &pack, 900),
    ]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    let asked = engine.submit(single(2)).unwrap().remove(0);
    assert!(engine.tick().unwrap());
    let found = job(&engine, &asked.id);
    assert_eq!(taken(&found), (Some(PACK), Some(file(2).as_str())));
    assert_eq!(found.state, "downloading");
    // No other episode is asked for, and no series is followed.
    assert_eq!(jobs(&engine).len(), 1);
    let series = engine.series_page(None, 10).unwrap();
    assert!(series.get("series").unwrap().as_array().unwrap().is_empty());
}

#[test]
fn a_wanted_episode_and_the_new_ones_of_a_followed_series_share_a_pack() {
    let stage = Stage::open(1, 1);
    stage.provider.releases(Vec::new());
    let engine = Engine::open(stage.settings("engine")).unwrap();
    let series = id(&engine.track_series(&request(), false, false).unwrap()).to_owned();
    assert!(engine.tick().unwrap());
    // While the season airs its first episode is wanted on its own: no pack
    // is searched, only the episode.
    let waiting = jobs(&engine);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, "wanted");
    assert_eq!(stage.searches(), 1);
    stage.season(2, 0);
    let pack = stage.pack("full", &[1, 2]);
    stage.provider.releases(vec![
        release(PACK, &pack, 1),
        release("Fixture.Series.S01E02.1080p.WEB-DL", &pack, 900),
    ]);
    engine.refresh_series(&series).unwrap();
    assert!(engine.tick().unwrap());
    let found = jobs(&engine);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].id, waiting[0].id);
    for job in &found {
        assert_eq!(
            taken(job),
            (Some(PACK), Some(file(job.request.episode).as_str()))
        );
        assert_ne!(job.state, "wanted");
    }
    assert_eq!(stage.calls("/metadata-full"), 2, "one read, one download");
}

#[test]
fn episodes_asked_later_take_the_pack_their_season_already_uses() {
    let stage = Stage::open(3, 0);
    let pack = stage.pack("full", &[1, 2, 3]);
    stage.provider.releases(vec![release(PACK, &pack, 1)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    let asked = |engine: &Arc<Engine>, number| {
        let id = engine.submit(single(number)).unwrap().remove(0).id;
        run_queued(engine);
        taken(&job(engine, &id)).0.map(str::to_owned)
    };
    assert_eq!(asked(&engine, 1).as_deref(), Some(PACK));
    assert_eq!(asked(&engine, 2).as_deref(), Some(PACK));
    assert_eq!(stage.searches(), 1, "the season was searched a moment ago");
    // After a restart the season is searched again, and its pack preferred to
    // one that ranks better.
    drop(engine);
    let better = stage.pack("better", &[1, 2, 3]);
    stage.provider.releases(vec![
        release("Fixture.Series.S01.Complete.1080p.WEB-DL", &better, 900),
        release(PACK, &pack, 1),
    ]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    assert_eq!(asked(&engine, 3).as_deref(), Some(PACK));
    assert_eq!(stage.searches(), 2);
}

#[test]
fn without_a_fitting_pack_the_season_is_searched_once_and_each_episode_on_its_own() {
    let stage = Stage::open(3, 0);
    let unnumbered = Torrent::multiple(
        &stage.directory.0.join("unnumbered"),
        "Pack",
        vec![("001.mp4".into(), vec![1]), ("002.mp4".into(), vec![1])],
    );
    let bad = stage
        .provider
        .metadata_url("unnumbered", fs::read(&unnumbered.path).unwrap());
    let lone = stage.pack("lone", &[1]);
    stage.provider.releases(vec![
        release(PACK, &bad, 900),
        release("Fixture.Series.S01E01.1080p.WEB-DL", &lone, 1),
    ]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    run_queued(&engine);
    let found = jobs(&engine);
    assert_eq!(
        taken(&found[0]),
        (Some("Fixture.Series.S01E01.1080p.WEB-DL"), None)
    );
    assert_eq!(found[1].state, "wanted");
    assert_eq!(found[2].state, "wanted");
    assert!(found.iter().all(|job| job.pack_origin.is_none()));
    // One pack search for the season, one search for each episode.
    assert_eq!(stage.searches(), 4);
    assert_eq!(stage.calls("/metadata-unnumbered"), 1);
}

#[test]
fn a_pack_without_every_episode_still_serves_those_it_holds() {
    let stage = Stage::open(3, 0);
    let part = stage.pack("part", &[1, 2]);
    stage.provider.releases(vec![release(PACK, &part, 5)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    run_queued(&engine);
    let found = jobs(&engine);
    for job in &found[..2] {
        assert_eq!(
            taken(job),
            (Some(PACK), Some(file(job.request.episode).as_str()))
        );
    }
    assert_eq!(
        (taken(&found[2]), found[2].state.as_str()),
        ((None, None), "wanted")
    );
    // A fuller pack wins over a better ranked one that lacks an episode.
    let stage = Stage::open(3, 0);
    let part = stage.pack("part", &[1, 2]);
    let full = stage.pack("full", &[1, 2, 3]);
    let complete = "Fixture.Series.S01.Complete.1080p.WEB-DL";
    stage
        .provider
        .releases(vec![release(PACK, &part, 900), release(complete, &full, 1)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    assert!(engine.tick().unwrap());
    assert!(
        jobs(&engine)
            .iter()
            .all(|job| taken(job).0 == Some(complete))
    );
}

#[test]
fn a_refused_pack_is_given_back_and_the_episode_comes_on_its_own() {
    let stage = Stage::open(2, 0);
    let pack = stage.pack("full", &[1, 2]);
    let lone = stage.pack("lone", &[1, 2]);
    let own = |number| format!("Fixture.Series.S01E{number:02}.1080p.WEB-DL");
    stage.provider.releases(vec![
        release(PACK, &pack, 900),
        release(&own(1), &lone, 1),
        release(&own(2), &lone, 1),
    ]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    assert!(engine.tick().unwrap());
    let bound = jobs(&engine);
    assert!(bound.iter().all(|job| taken(job).0 == Some(PACK)));
    // The link of the pack dies before the other episode starts.
    stage
        .provider
        .response("/metadata-full", 410, b"gone".to_vec());
    let first = bound.iter().find(|job| job.state != "queued").unwrap();
    let late = bound.iter().find(|job| job.state == "queued").unwrap();
    while job(&engine, &late.id).acquisition_url.is_some() {
        assert!(engine.tick().unwrap());
    }
    let mut refused = job(&engine, &late.id);
    assert_eq!(
        (taken(&refused), refused.state.as_str()),
        ((None, None), "queued")
    );
    assert!(refused.pack_origin.is_none());
    assert_eq!(refused.rejected_releases, [PACK]);
    round_trip(&refused);
    refused.next_attempt_at = 0;
    lock(&engine.store).unwrap().update(refused).unwrap();
    run_queued(&engine);
    assert_eq!(
        taken(&job(&engine, &late.id)),
        (Some(own(late.request.episode).as_str()), None)
    );
    // The first episode keeps the pack it already downloads.
    assert_eq!(taken(&job(&engine, &first.id)).0, Some(PACK));
}

#[test]
fn a_request_on_a_pack_can_be_retried_or_given_a_release_by_hand() {
    let stage = Stage::open(2, 0);
    let pack = stage.pack("full", &[1, 2]);
    stage.provider.releases(vec![release(PACK, &pack, 5)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    assert!(engine.tick().unwrap());
    let bound = jobs(&engine);
    let first = bound.iter().find(|job| job.state != "queued").unwrap();
    let second = bound.iter().find(|job| job.state == "queued").unwrap();
    let mut store = lock(&engine.store).unwrap();
    store.cancel(&first.id).unwrap();
    let retried = store.retry(&first.id).unwrap();
    assert_eq!(
        (taken(&retried), retried.state.as_str()),
        ((None, None), "queued")
    );
    assert!(retried.pack_origin.is_none() && retried.acquisition_url.is_none());
    round_trip(&retried);
    let chosen = RecordedRelease {
        source_id: None,
        size_bytes: None,
        title: "Fixture.Series.S01E0X.720p.WEB-DL".into(),
        profile: "pack".into(),
    };
    let grabbed = store
        .grab(second.request.clone(), "magnet:?chosen".into(), chosen)
        .unwrap();
    assert_eq!(grabbed.id, second.id);
    assert_eq!(
        taken(&grabbed),
        (Some("Fixture.Series.S01E0X.720p.WEB-DL"), None)
    );
    round_trip(&grabbed);
    drop(store);
    // The retried episode finds the pack again.
    while taken(&job(&engine, &first.id)).0.is_none() {
        assert!(engine.tick().unwrap());
    }
    assert_eq!(taken(&job(&engine, &first.id)).0, Some(PACK));
}

#[test]
fn a_pack_serves_only_the_requests_whose_profile_takes_it() {
    let stage = Stage::open(2, 0);
    let pack = stage.pack("full", &[1, 2]);
    let accounts = requester_support::Accounts::open();
    stage
        .provider
        .releases(vec![release("Fixture.Series.S01.720p.WEB-DL", &pack, 5)]);
    let root = stage.directory.0.join("engine");
    let mut cfg = accounts.config(&root);
    cfg.catalog = stage.catalog.config(&root).catalog;
    let mut cfg = stage.adjust(cfg, "engine");
    cfg.selection.profiles.insert(
        "sharp".into(),
        mynou::selection::Profile::from_json(&json::parse(r#"{"resolutions":[1080]}"#).unwrap())
            .unwrap(),
    );
    let engine = Engine::open(cfg).unwrap();
    // The operator asks for the first episode, the account for both.
    let mine = engine.submit(single(1)).unwrap().remove(0);
    let mut policy = requester_support::policy(&engine, "alice");
    policy.enabled = true;
    policy.episode_profile = "sharp".into();
    requester_support::apply(&engine, "alice", requester_support::policy_query(policy));
    accounts.watchlist("alice", vec![requester_support::show()]);
    engine.sync_requesters().unwrap();
    run_queued(&engine);
    let found = jobs(&engine);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].id, mine.id);
    assert_eq!(taken(&found[0]).1, Some(file(1).as_str()));
    assert_eq!(
        (taken(&found[1]), found[1].state.as_str()),
        ((None, None), "wanted")
    );
}

#[test]
fn an_excluded_episode_takes_no_file_of_the_pack() {
    let stage = Stage::open(3, 0);
    let pack = stage.pack("full", &[1, 2, 3]);
    stage.provider.releases(vec![release(PACK, &pack, 5)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    let query = json::parse(
        r#"{"action":"add","items":[{"kind":"episode","tmdb_id":42,"season":1,"episode":3,"title":"Fixture Series"}]}"#,
    )
    .unwrap();
    engine
        .exclusion_control(&exclusions::ControlRequest::from_json(&query).unwrap())
        .unwrap();
    assert!(engine.tick().unwrap());
    let found = jobs(&engine);
    assert!(found[..2].iter().all(|job| taken(job).0 == Some(PACK)));
    assert_eq!(
        (taken(&found[2]), found[2].state.as_str()),
        ((None, None), "cancelled")
    );
}

#[test]
fn episodes_come_one_by_one_while_the_season_airs_or_the_option_is_off() {
    let check = |stage: &Stage, cfg: Config| {
        let pack = stage.pack("full", &[1, 2]);
        let lone = stage.pack("lone", &[1]);
        stage.provider.releases(vec![
            release(PACK, &pack, 900),
            release("Fixture.Series.S01E01.1080p.WEB-DL", &lone, 1),
        ]);
        let engine = Engine::open(cfg).unwrap();
        engine.track_series(&request(), false, false).unwrap();
        run_queued(&engine);
        let found = jobs(&engine);
        assert_eq!(
            taken(&found[0]),
            (Some("Fixture.Series.S01E01.1080p.WEB-DL"), None)
        );
        assert_eq!(stage.searches(), found.len());
        assert_eq!(stage.calls("/metadata-full"), 0);
    };
    let airing = Stage::open(1, 1);
    check(&airing, airing.settings("engine"));
    let off = Stage::open(2, 0);
    let mut cfg = off.settings("engine");
    cfg.series_packs_enabled = false;
    check(&off, cfg);
}

#[test]
fn a_pack_chosen_by_hand_serves_the_episodes_that_still_wait() {
    let stage = Stage::open(2, 0);
    let mut cfg = stage.settings("engine");
    cfg.series_packs_enabled = false;
    stage.provider.releases(Vec::new());
    let engine = Engine::open(cfg).unwrap();
    let series = id(&engine.track_series(&request(), false, false).unwrap()).to_owned();
    while engine.tick().unwrap() {}
    let waiting = jobs(&engine);
    assert!(waiting.iter().all(|job| job.state == "wanted"));
    let pack = stage.pack("full", &[1, 2]);
    stage.provider.releases(vec![release(PACK, &pack, 5)]);
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    assert_eq!(report.get("scope_empty"), Some(&Value::Bool(false)));
    let applied = engine.search_packs(&series, &apply(&report)).unwrap();
    let submission = applied.get("submission").unwrap();
    assert_eq!(submission.get("submitted"), Some(&Value::Number(2.0)));
    assert_eq!(submission.get("reused"), Some(&Value::Number(0.0)));
    for (before, job) in waiting.iter().zip(&jobs(&engine)) {
        assert_eq!(job.id, before.id);
        assert_eq!(
            (taken(job), job.state.as_str()),
            (
                (Some(PACK), Some(file(job.request.episode).as_str())),
                "queued"
            )
        );
        round_trip(job);
    }
    // Nothing waits any more: another search has nothing to bring.
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    assert_eq!(report.get("scope_empty"), Some(&Value::Bool(true)));
}

/// An engine whose indexer is also watched as a feed, polled once so that
/// later entries are new.
fn watching(stage: &Stage) -> Arc<Engine> {
    let mut cfg = stage.settings("engine");
    cfg.sources[0].options.watch.enabled = true;
    stage.provider.releases(Vec::new());
    let engine = Engine::open(cfg).unwrap();
    engine.feeds_poll(None, true).unwrap();
    engine
}

#[test]
fn a_feed_leaves_a_new_episode_to_its_pack_search() {
    let stage = Stage::open(2, 0);
    let engine = watching(&stage);
    engine.track_series(&request(), false, false).unwrap();
    let pack = stage.pack("full", &[1, 2]);
    stage.provider.releases(vec![
        release(PACK, &pack, 1),
        release("Fixture.Series.S01E01.1080p.WEB-DL", &pack, 900),
    ]);
    engine.feeds_poll(None, true).unwrap();
    assert!(
        jobs(&engine)
            .iter()
            .all(|job| job.acquisition_url.is_none())
    );
    assert!(engine.tick().unwrap());
    assert!(jobs(&engine).iter().all(|job| taken(job).0 == Some(PACK)));
}

#[test]
fn a_pack_in_a_feed_searches_the_wanted_episodes_of_its_season_at_once() {
    let stage = Stage::open(2, 0);
    let engine = watching(&stage);
    engine.track_series(&request(), false, false).unwrap();
    while engine.tick().unwrap() {}
    assert!(jobs(&engine).iter().all(|job| job.state == "wanted"));
    // A pack the profile refuses changes nothing.
    let pack = stage.pack("full", &[1, 2]);
    let blurry = release("Fixture.Series.S01.480p.WEB-DL", &pack, 900);
    stage.provider.releases(vec![blurry.clone()]);
    engine.feeds_poll(None, true).unwrap();
    assert!(jobs(&engine).iter().all(|job| job.state == "wanted"));
    // One it takes sends the episodes back to search, where the pack is found
    // although the season was searched a moment ago.
    stage
        .provider
        .releases(vec![blurry, release(PACK, &pack, 1)]);
    engine.feeds_poll(None, true).unwrap();
    assert!(jobs(&engine).iter().all(|job| job.state == "queued"));
    assert!(engine.tick().unwrap());
    assert!(jobs(&engine).iter().all(|job| taken(job).0 == Some(PACK)));
}

fn own(number: u32) -> String {
    format!("Fixture.Series.S01E{number:02}.1080p.WEB-DL")
}
fn account(stage: &Stage, accounts: &requester_support::Accounts) -> Config {
    let root = stage.directory.0.join("engine");
    let mut cfg = accounts.config(&root);
    cfg.catalog = stage.catalog.config(&root).catalog;
    stage.adjust(cfg, "engine")
}
fn asked_by_alice(engine: &Engine, accounts: &requester_support::Accounts) {
    requester_support::enable(engine, "alice");
    accounts.watchlist("alice", vec![requester_support::show()]);
    engine.sync_requesters().unwrap();
}

#[test]
fn episodes_plex_already_has_give_their_file_of_the_pack_back() {
    let stage = Stage::open(3, 0);
    let torrent = stage.torrent("media", &[1, 2, 3]);
    let seed = Seeder::open(&stage.directory.0.join("seed"), &[&torrent]);
    let magnet = torrent.magnet(seed.client.listen_port());
    stage.provider.releases(vec![release(PACK, &magnet, 2)]);
    for (path, answer) in [
        (
            "/library/sections/2/all",
            r#"{"MediaContainer":{"size":1,"Metadata":[{"title":"Fixture Series","year":2024,"ratingKey":"17","Guid":[{"id":"tmdb://42"}]}]}}"#,
        ),
        (
            "/library/metadata/17/allLeaves",
            r#"{"MediaContainer":{"size":2,"Metadata":[{"parentIndex":1,"index":2,"Media":[{"Part":[{"file":"/tv/s01e02.mp4"}]}]},{"parentIndex":1,"index":3,"Media":[{"Part":[{"file":"/tv/s01e03.mp4"}]}]}]}}"#,
        ),
    ] {
        let answer = json::parse(answer).unwrap();
        stage.catalog.response(path, 200, answer);
    }
    let mut cfg = stage.settings("engine");
    cfg.plex.enabled = true;
    cfg.plex.url = stage.catalog.url.clone();
    cfg.plex.token_override = Some("fixture".into());
    let engine = Engine::open(cfg).unwrap();
    for n in 1..=3 {
        engine.submit(single(n)).unwrap();
    }
    run_queued(&engine);
    let found = jobs(&engine);
    assert_eq!(taken(&found[0]), (Some(PACK), Some(file(1).as_str())));
    for job in &found[1..] {
        assert_eq!(job.state, "ready");
        assert_eq!(taken(job), (None, None));
        assert!(job.acquisition_url.is_none() && job.pack_origin.is_none());
        assert!(job.download_id.is_none() && job.imports.is_empty());
        round_trip(job);
    }
}

#[test]
fn a_request_left_to_an_irc_rule_takes_no_pack_others_found() {
    let stage = Stage::open(3, 0);
    let accounts = requester_support::Accounts::open();
    let pack = stage.pack("full", &[1, 2, 3]);
    stage.provider.releases(vec![release(PACK, &pack, 900)]);
    let mut cfg = account(&stage, &accounts);
    cfg.irc = crate::irc_routing_support::configuration(&stage.directory.0, 1).irc;
    cfg.irc.rules[0].kind = "episode".into();
    cfg.irc.rules[0].profile = "pack".into();
    cfg.irc.rules[0].requester = Some("alice".into());
    let engine = Engine::open(cfg).unwrap();
    engine.submit(single(1)).unwrap();
    asked_by_alice(&engine, &accounts);
    assert!(engine.tick().unwrap());
    let found = jobs(&engine);
    assert_eq!(found.len(), 3);
    assert_eq!(taken(&found[0]).0, Some(PACK));
    assert!(found[1..].iter().all(|job| taken(job) == (None, None)));
}

#[test]
fn a_request_with_its_own_numbering_takes_no_file_by_the_catalog_numbers() {
    let stage = Stage::open(3, 0);
    let pack = stage.pack("full", &[1, 2, 3]);
    stage
        .provider
        .releases(vec![release(PACK, &pack, 900), release(&own(3), &pack, 1)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    let mut request = single(1);
    request.source_numbering = Some(SourceNumber::SeasonEpisode(EpisodeNumber {
        season: 1,
        episode: 3,
    }));
    engine.submit(request).unwrap();
    engine.submit(single(2)).unwrap();
    run_queued(&engine);
    let found = jobs(&engine);
    assert_eq!(taken(&found[0]), (Some(own(3).as_str()), None));
    assert_eq!(taken(&found[1]).0, Some(PACK));
}

#[test]
fn a_pack_one_episode_refused_still_serves_the_others() {
    let stage = Stage::open(3, 0);
    let pack = stage.pack("full", &[1, 2, 3]);
    stage
        .provider
        .releases(vec![release(PACK, &pack, 900), release(&own(1), &pack, 1)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    let mut first = engine.submit(single(1)).unwrap().remove(0);
    first.rejected_releases = vec![PACK.into()];
    lock(&engine.store).unwrap().update(first).unwrap();
    // It is searched before the others are asked for, or after.
    engine.submit(single(2)).unwrap();
    run_queued(&engine);
    engine.submit(single(3)).unwrap();
    run_queued(&engine);
    let found = jobs(&engine);
    assert_eq!(taken(&found[0]), (Some(own(1).as_str()), None));
    assert!(found[1..].iter().all(|job| taken(job).0 == Some(PACK)));
}

/// Has a waiting request searched now.
fn due(engine: &Engine, id: &str) {
    let mut next = job(engine, id);
    next.state = "queued".into();
    next.next_attempt_at = 0;
    lock(&engine.store).unwrap().update(next).unwrap();
}

#[test]
fn an_indexer_or_a_link_that_does_not_answer_is_asked_once_more_before_single_episodes() {
    for (trouble, recovers) in [
        ("/indexer", true),
        ("/metadata-full", true),
        ("/metadata-full", false),
    ] {
        let stage = Stage::open(2, 0);
        let pack = stage.pack("full", &[1, 2]);
        let metadata = fs::read(&stage.torrent("again", &[1, 2]).path).unwrap();
        let lone = stage.pack("lone", &[1, 2]);
        let offers = vec![
            release(PACK, &pack, 900),
            release(&own(1), &lone, 1),
            release(&own(2), &lone, 1),
        ];
        stage.provider.releases(offers.clone());
        let mut cfg = stage.settings("engine");
        // What a search finds is kept for half of it.
        cfg.wanted.interval_secs = 4;
        let mut other = cfg.sources[0].clone();
        other.name = "Other".into();
        other.url = other.url.replace("/indexer", "/other");
        cfg.sources.push(other);
        stage.provider.response("/other", 200, b"[]".to_vec());
        stage.provider.response(trouble, 503, b"busy".to_vec());
        let engine = Engine::open(cfg).unwrap();
        for n in 1..=2 {
            engine.submit(single(n)).unwrap();
        }
        assert!(engine.tick().unwrap() && engine.tick().unwrap());
        let found = jobs(&engine);
        let soon = mynou::store::now() + 61;
        for job in &found {
            assert_eq!((job.state.as_str(), taken(job)), ("queued", (None, None)));
            assert!((1..=soon).contains(&job.next_attempt_at));
        }
        if recovers {
            stage.provider.releases(offers);
            stage.provider.response("/metadata-full", 200, metadata);
        }
        std::thread::sleep(Duration::from_millis(2_100));
        for job in &found {
            due(&engine, &job.id);
        }
        assert!(engine.tick().unwrap());
        if recovers {
            assert!(jobs(&engine).iter().all(|job| taken(job).0 == Some(PACK)));
        } else {
            // The link still does not answer: the episodes wait no longer.
            assert!(engine.tick().unwrap());
            assert!(jobs(&engine).iter().all(|job| taken(job).1.is_none()));
            assert!(jobs(&engine).iter().any(|job| taken(job).0.is_some()));
        }
    }
}

#[test]
fn an_episode_is_searched_on_its_own_after_its_packs_at_a_paced_indexer() {
    let stage = Stage::open(2, 0);
    let lone = stage.pack("lone", &[1]);
    stage.provider.releases(vec![release(&own(1), &lone, 5)]);
    let mut cfg = stage.settings("engine");
    cfg.sources[0].options.min_interval_ms = 1_000;
    let engine = Engine::open(cfg).unwrap();
    let id = engine.submit(single(1)).unwrap().remove(0).id;
    assert!(engine.tick().unwrap());
    assert_eq!(taken(&job(&engine, &id)), (Some(own(1).as_str()), None));
    assert_eq!(stage.searches(), 2);
}

#[test]
fn the_file_list_of_a_pack_is_not_downloaded_at_every_search() {
    let stage = Stage::open(2, 0);
    let packs: Vec<_> = (0..3)
        .map(|n| {
            let link = stage.pack(&format!("part{n}"), &[1]);
            release(&format!("Fixture.Series.S01.V{n}.1080p.WEB-DL"), &link, 9)
        })
        .collect();
    stage.provider.releases(packs.clone());
    let mut cfg = stage.settings("engine");
    cfg.wanted.interval_secs = 2;
    let engine = Engine::open(cfg).unwrap();
    let id = engine.submit(single(2)).unwrap().remove(0).id;
    run_queued(&engine);
    assert_eq!(job(&engine, &id).state, "wanted");
    assert_eq!(stage.calls("/metadata-part"), 3);
    // A new pack is the only one read by the next search.
    let full = stage.pack("full", &[1, 2]);
    let mut offers = packs;
    offers.push(release(PACK, &full, 1));
    stage.provider.releases(offers);
    std::thread::sleep(Duration::from_millis(1_100));
    due(&engine, &id);
    assert!(engine.tick().unwrap());
    assert_eq!(taken(&job(&engine, &id)).0, Some(PACK));
    assert_eq!(stage.calls("/metadata-part"), 3);
    // Once to read its files, once to download it.
    assert_eq!(stage.calls("/metadata-full"), 2);
}

#[test]
fn a_kept_series_that_is_not_followed_has_its_plan_read_again() {
    let stage = Stage::open(1, 1);
    stage.provider.releases(Vec::new());
    let engine = Engine::open(stage.settings("engine")).unwrap();
    engine
        .track_series_with_policy(&request(), false, false, false)
        .unwrap();
    // The season has ended since.
    stage.season(2, 0);
    let pack = stage.pack("full", &[1, 2]);
    stage
        .provider
        .releases(vec![release(PACK, &pack, 1), release(&own(1), &pack, 900)]);
    let id = engine.submit(single(1)).unwrap().remove(0).id;
    assert!(engine.tick().unwrap());
    assert_eq!(taken(&job(&engine, &id)).0, Some(PACK));
}

#[test]
fn a_pack_in_a_feed_serves_a_series_mynou_does_not_keep() {
    let stage = Stage::open(2, 0);
    let engine = watching(&stage);
    let id = engine.submit(single(1)).unwrap().remove(0).id;
    while engine.tick().unwrap() {}
    assert_eq!(job(&engine, &id).state, "wanted");
    let pack = stage.pack("full", &[1, 2]);
    stage.provider.releases(vec![release(PACK, &pack, 1)]);
    engine.feeds_poll(None, true).unwrap();
    assert_eq!(job(&engine, &id).state, "queued");
    assert!(engine.tick().unwrap());
    assert_eq!(taken(&job(&engine, &id)).0, Some(PACK));
}

#[test]
fn a_single_episode_in_a_feed_waits_for_a_pack_search_unless_one_just_ran() {
    let stage = Stage::open(2, 0);
    let engine = watching(&stage);
    engine.track_series(&request(), false, false).unwrap();
    while engine.tick().unwrap() {}
    let cfg = (*engine.config()).clone();
    let lone = stage.pack("lone", &[1]);
    let pack = stage.pack("full", &[1, 2]);
    // The season was searched for packs a moment ago: the feed's release is good.
    stage.provider.releases(vec![release(&own(1), &lone, 5)]);
    engine.feeds_poll(None, true).unwrap();
    assert_eq!(taken(&jobs(&engine)[0]).0, Some(own(1).as_str()));
    drop(engine);
    // After a restart nothing is known of its packs.
    let engine = Engine::open(cfg).unwrap();
    stage
        .provider
        .releases(vec![release(&own(2), &lone, 5), release(&own(1), &lone, 5)]);
    engine.feeds_poll(None, true).unwrap();
    let second = jobs(&engine)[1].clone();
    assert_eq!(
        (second.state.as_str(), taken(&second)),
        ("queued", (None, None))
    );
    stage
        .provider
        .releases(vec![release(PACK, &pack, 1), release(&own(2), &lone, 5)]);
    while job(&engine, &second.id).state == "queued" && taken(&job(&engine, &second.id)).0.is_none()
    {
        assert!(engine.tick().unwrap());
    }
    assert_eq!(taken(&job(&engine, &second.id)).0, Some(PACK));
}

#[test]
fn a_file_mapped_by_hand_is_not_given_to_another_episode() {
    let stage = Stage::open(2, 0);
    let pack = stage.pack("full", &[1, 2]);
    stage.provider.releases(vec![release(PACK, &pack, 900)]);
    let engine = Engine::open(stage.settings("engine")).unwrap();
    let first = engine.submit(single(1)).unwrap().remove(0).id;
    assert!(engine.tick().unwrap());
    lock(&engine.store).unwrap().cancel(&first).unwrap();
    engine.remap_pack(&first, file(2)).unwrap();
    let second = engine.submit(single(2)).unwrap().remove(0).id;
    while job(&engine, &second).state == "queued" {
        assert!(engine.tick().unwrap());
    }
    assert_eq!(job(&engine, &first).pack_file.as_deref(), Some(&*file(2)));
    let second = job(&engine, &second);
    assert_eq!(
        (second.state.as_str(), taken(&second)),
        ("wanted", (None, None))
    );
}

#[test]
fn a_pack_chosen_by_hand_knows_its_files_and_outlives_the_account_that_asked() {
    let stage = Stage::open(3, 0);
    let accounts = requester_support::Accounts::open();
    stage.provider.releases(Vec::new());
    let engine = Engine::open(account(&stage, &accounts)).unwrap();
    asked_by_alice(&engine, &accounts);
    while engine.tick().unwrap() {}
    // The pack lacks an episode: the request for it goes on searching.
    let pack = stage.pack("part", &[1, 2]);
    stage.provider.releases(vec![release(PACK, &pack, 5)]);
    let page = engine.series_page(None, 10).unwrap();
    let series = id(&page.get("series").unwrap().as_array().unwrap()[0]).to_owned();
    let report = engine.search_packs(&series, &preview(1)).unwrap();
    engine.search_packs(&series, &apply(&report)).unwrap();
    let found = jobs(&engine);
    let length = include_bytes!("fixtures/demo.mp4").len() as u64;
    for job in &found[..2] {
        assert_eq!((job.state.as_str(), taken(job).0), ("queued", Some(PACK)));
        assert_eq!(job.release.as_ref().unwrap().size_bytes, Some(length));
    }
    assert_eq!(found[2].state, "wanted");
    accounts.watchlist("alice", Vec::new());
    for _ in 0..3 {
        engine.sync_requesters().unwrap();
    }
    let states: Vec<_> = jobs(&engine).into_iter().map(|job| job.state).collect();
    assert_eq!(states, ["queued", "queued", "cancelled"]);
}

/// A server that answers each request, its path and head, after `delay`.
fn serve(
    delay: Duration,
    answer: impl Fn(&str, &str) -> (u16, Vec<u8>) + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let answer = answer.clone();
            thread::spawn(move || {
                let mut stream = stream.unwrap();
                let (mut head, mut byte) = (Vec::new(), [0]);
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                let path = head.split(' ').nth(1).unwrap_or_default();
                let (status, body) = answer(path, &head);
                thread::sleep(delay);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            });
        }
    });
    url
}

#[test]
fn a_pack_link_that_needs_the_session_of_its_indexer_is_read_with_it() {
    let stage = Stage::open(2, 0);
    let torrent = fs::read(&stage.torrent("media", &[1, 2]).path).unwrap();
    let url = serve(Duration::ZERO, move |path, head| {
        if !head.contains("authorization:") {
            return (401, b"login".to_vec());
        }
        if !path.starts_with("/indexer") {
            return (200, torrent.clone());
        }
        let host = head.split("host: ").nth(1).unwrap().lines().next().unwrap();
        let link = format!("http://{host}/link");
        let offers = vec![release(PACK, &link, 9), release(&own(1), &link, 1)];
        (200, json::stringify(&Value::Array(offers)).into_bytes())
    });
    let mut cfg = stage.settings("engine");
    cfg.sources[0].url = format!("{url}/indexer");
    cfg.sources[0].options.authentication = Authentication::Bearer {
        token_env: "MYNOU_TEST_SECRET_A".into(),
    };
    let engine = Engine::open(cfg).unwrap();
    let id = engine.submit(single(1)).unwrap().remove(0).id;
    assert!(engine.tick().unwrap());
    assert_eq!(taken(&job(&engine, &id)).0, Some(PACK));
}

#[test]
fn two_seasons_searched_at_once_both_take_their_pack() {
    let stage = Stage::open(2, 0);
    let series = r#"{"id":42,"name":"Fixture Series","first_air_date":"2024-01-01","seasons":[{"season_number":1},{"season_number":2}]}"#;
    let series = json::parse(series).unwrap();
    stage.catalog.response("/3/tv/42", 200, series);
    let second = (1..=2).map(|n| episode(2, n, Some("2024-06-01"), "Catalog episode"));
    stage.catalog.episodes(2, second.collect());
    let one = stage.pack("one", &[1, 2]);
    let files = (1..=2).map(|n| (format!("S02E{n:02}.mp4").into(), vec![1]));
    let two = Torrent::multiple(
        &stage.directory.0.join("two"),
        "Fixture.Series.S02",
        files.collect(),
    );
    let two = stage
        .provider
        .metadata_url("two", fs::read(&two.path).unwrap());
    let mut offers = vec![
        release(PACK, &one, 900),
        release("Fixture.Series.S02.1080p.WEB-DL", &two, 900),
    ];
    for season in 1..=2 {
        for n in 1..=2 {
            let title = format!("Fixture.Series.S{season:02}E{n:02}.1080p.WEB-DL");
            offers.push(release(&title, &one, 1));
        }
    }
    let offers = json::stringify(&Value::Array(offers)).into_bytes();
    // One indexer has everything, the other nothing; both take their time.
    let url = serve(Duration::from_millis(300), move |path, _| {
        let found = path.starts_with("/first");
        (
            200,
            if found {
                offers.clone()
            } else {
                b"[]".to_vec()
            },
        )
    });
    let mut cfg = stage.settings("engine");
    cfg.workers = 2;
    let mut other = cfg.sources[0].clone();
    cfg.sources[0].url = format!("{url}/first");
    other.name = "Other".into();
    other.url = format!("{url}/other");
    cfg.sources.push(other);
    let engine = Engine::open(cfg).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while Instant::now() < end && jobs(&engine).iter().any(|job| job.release.is_none())
                {
                    if !engine.tick().unwrap() {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            });
        }
    });
    let found = jobs(&engine);
    assert_eq!(found.len(), 4);
    assert!(found.iter().all(|job| job.pack_file.is_some()));
}

/// An indexer whose search and feed list different releases, as right after a
/// publication.
#[derive(Clone, Default)]
struct Lists {
    search: Arc<Mutex<Vec<Value>>>,
    feed: Arc<Mutex<Vec<Value>>>,
}
impl Lists {
    fn watched(&self, stage: &Stage) -> Config {
        let lists = self.clone();
        let url = serve(Duration::ZERO, move |path, _| {
            let searched = path.contains("q=");
            let list = if searched { &lists.search } else { &lists.feed };
            let offers = list.lock().unwrap().clone();
            (200, json::stringify(&Value::Array(offers)).into_bytes())
        });
        let mut cfg = stage.settings("engine");
        cfg.sources[0].url = format!("{url}/indexer");
        cfg.sources[0].options.watch.enabled = true;
        cfg
    }
}

#[test]
fn what_a_feed_offers_is_not_lost_when_the_search_does_not_list_it_yet() {
    // Whether the episode is queued or wanted, and a release of its own or a
    // pack of its season.
    for (queued, offered) in [(true, 1), (false, 1), (true, 2), (false, 2)] {
        let stage = Stage::open(2, 0);
        let lists = Lists::default();
        let cfg = lists.watched(&stage);
        let engine = Engine::open(cfg.clone()).unwrap();
        engine.feeds_poll(None, true).unwrap();
        engine.track_series(&request(), false, false).unwrap();
        if !queued {
            run_queued(&engine);
        }
        // Nothing is known of the season's packs after a restart.
        drop(engine);
        let engine = Engine::open(cfg).unwrap();
        let link = stage.pack("media", &[1, 2]);
        let (title, taken_by) = match offered {
            1 => (own(1), 1),
            _ => (PACK.to_owned(), 2),
        };
        *lists.feed.lock().unwrap() = vec![release(&title, &link, 5)];
        engine.feeds_poll(None, true).unwrap();
        run_queued(&engine);
        let found = jobs(&engine);
        for job in &found[..taken_by] {
            assert_eq!(taken(job).0, Some(title.as_str()), "{queued} {offered}");
        }
        assert!(found[taken_by..].iter().all(|job| job.state == "wanted"));
    }
}

#[test]
fn a_pack_offered_while_its_season_is_searched_is_not_missed() {
    let stage = Stage::open(2, 0);
    let lists = Lists::default();
    let cfg = lists.watched(&stage);
    let engine = Engine::open(cfg.clone()).unwrap();
    engine.feeds_poll(None, true).unwrap();
    engine.track_series(&request(), false, false).unwrap();
    run_queued(&engine);
    drop(engine);
    let engine = Engine::open(cfg).unwrap();
    // A worker reads a pack that does not fit.
    let wrong = stage.pack("wrong", &[7]);
    let wrong = release("Fixture.Series.S01.V2.1080p.WEB-DL", &wrong, 900);
    let lone = release(&own(2), &stage.pack("lone", &[2]), 1);
    *lists.search.lock().unwrap() = vec![wrong, lone];
    stage.provider.blocked.store(true, Ordering::SeqCst);
    engine.retry(&jobs(&engine)[0].id).unwrap();
    thread::scope(|scope| {
        let worker = scope.spawn(|| engine.tick().unwrap());
        stage.provider.wait_metadata();
        let good = release(PACK, &stage.pack("good", &[1, 2]), 500);
        lists.search.lock().unwrap().push(good.clone());
        *lists.feed.lock().unwrap() = vec![good];
        engine.feeds_poll(None, true).unwrap();
        stage.provider.blocked.store(false, Ordering::SeqCst);
        worker.join().unwrap();
    });
    for job in jobs(&engine) {
        if taken(&job).0.is_none() {
            due(&engine, &job.id);
        }
    }
    run_queued(&engine);
    assert!(jobs(&engine).iter().all(|job| taken(job).0 == Some(PACK)));
}

#[test]
fn a_pack_that_cannot_be_read_yet_is_tried_again_and_delays_the_season_once() {
    let stage = Stage::open(1, 1);
    stage.season(2, 0);
    let page = b"<html>log in</html>".to_vec();
    let link = stage.provider.metadata_url("full", page);
    stage.provider.releases(vec![release(PACK, &link, 9)]);
    let mut cfg = stage.settings("engine");
    cfg.wanted.interval_secs = 2;
    let engine = Engine::open(cfg).unwrap();
    let id = engine.submit(single(1)).unwrap().remove(0).id;
    // Unsure at first, then the episode is searched on its own.
    for state in ["queued", "wanted", "wanted"] {
        due(&engine, &id);
        assert!(engine.tick().unwrap());
        assert_eq!(job(&engine, &id).state, state);
        thread::sleep(Duration::from_millis(1_100));
    }
    assert_eq!(stage.calls("/metadata-full"), 3);
    let torrent = fs::read(&stage.torrent("media", &[1, 2]).path).unwrap();
    stage.provider.response("/metadata-full", 200, torrent);
    due(&engine, &id);
    assert!(engine.tick().unwrap());
    assert_eq!(taken(&job(&engine, &id)).0, Some(PACK));
}

#[test]
fn a_release_refused_since_does_not_hide_what_a_feed_offers_next() {
    let stage = Stage::open(2, 0);
    let lists = Lists::default();
    let mut cfg = lists.watched(&stage);
    cfg.wanted.interval_secs = 2;
    let engine = Engine::open(cfg).unwrap();
    engine.feeds_poll(None, true).unwrap();
    let series = engine.track_series(&request(), false, false).unwrap();
    assert!(!id(&series).is_empty());
    let first = jobs(&engine)[0].id.clone();
    let dead = format!("{}/metadata-dead", stage.provider.url);
    let next = "Fixture.Series.S01E01.720p.WEB-DL";
    let lone = stage.pack("lone", &[1]);
    *lists.feed.lock().unwrap() = vec![release(&own(1), &dead, 900)];
    engine.feeds_poll(None, true).unwrap();
    while job(&engine, &first).rejected_releases.is_empty() {
        due(&engine, &first);
        assert!(engine.tick().unwrap());
    }
    assert_eq!(job(&engine, &first).rejected_releases, [own(1)]);
    due(&engine, &first);
    *lists.feed.lock().unwrap() = vec![release(next, &lone, 5)];
    engine.feeds_poll(None, true).unwrap();
    assert_eq!(taken(&job(&engine, &first)).0, None);
    thread::sleep(Duration::from_millis(1_100));
    while job(&engine, &first).state == "queued" {
        due(&engine, &first);
        assert!(engine.tick().unwrap());
    }
    assert_eq!(taken(&job(&engine, &first)).0, Some(next));
}

#[test]
fn a_pack_a_feed_offers_takes_its_place_among_those_the_search_lists() {
    let pack = |stage: &Stage, title: &str, episodes: &[u32]| {
        let link = stage.pack(&title.replace('.', "-"), episodes);
        release(title, &link, 5)
    };
    let low = "Fixture.Series.S01.720p.WEB-DL";
    // It is better than the one listed; then it comes after eight others, none
    // of which holds the second episode.
    for listed in [1, 8] {
        let stage = Stage::open(2, 0);
        let lists = Lists::default();
        let engine = Engine::open(lists.watched(&stage)).unwrap();
        engine.feeds_poll(None, true).unwrap();
        engine.track_series(&request(), false, false).unwrap();
        run_queued(&engine);
        *lists.search.lock().unwrap() = match listed {
            1 => vec![pack(&stage, low, &[1, 2])],
            _ => (0..listed)
                .map(|n| {
                    pack(
                        &stage,
                        &format!("Fixture.Series.S01.V{n}.1080p.WEB-DL"),
                        &[1],
                    )
                })
                .collect(),
        };
        *lists.feed.lock().unwrap() = vec![pack(&stage, PACK, &[1, 2])];
        engine.feeds_poll(None, true).unwrap();
        run_queued(&engine);
        assert_eq!(taken(&jobs(&engine)[1]).0, Some(PACK), "{listed}");
    }
}
