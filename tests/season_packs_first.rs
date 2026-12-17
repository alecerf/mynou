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
    json::{self, Value},
    store::{Job, RecordedRelease, Request},
};
use std::{fs, path::PathBuf, sync::Arc};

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
