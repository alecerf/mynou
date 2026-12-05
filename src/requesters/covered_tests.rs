//! Watchlist demands for media the operator's own work already covers, such
//! as the episodes of a followed series; validation runs in CI.
use super::{Account, Capture, ControlRequest, Demand, Destination, LedgerRead, Policy};
use crate::{
    config,
    crypto::random_bytes,
    engine::{Engine, lock},
    store::{Job, Request},
};
use std::{collections::BTreeSet, fs, path::PathBuf};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let suffix = super::digest(&random_bytes::<16>().unwrap());
        Self(std::env::temp_dir().join(format!("mynou-covered-demands-{suffix}")))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Global `hd`, `sd` and `uhd` for policies and bindings, one friend, and a
/// second library the friend may be sent to.
fn config(directory: &Directory) -> crate::config::Config {
    let mut value = config::default_json();
    value.get_mut("downloads").unwrap().insert("enabled", false);
    value.insert(
        "selection",
        crate::json::parse(
            r#"{"movie_profile":"hd","episode_profile":"hd","profiles":{
                "hd":{"resolutions":[1080]},
                "uhd":{"resolutions":[2160],"cutoff_resolution":2160},
                "sd":{"resolutions":[720]}}}"#,
        )
        .unwrap(),
    );
    let mut config = config::from_json(&value, &directory.0).unwrap();
    config.requesters.accounts.push(Account {
        id: "friend".into(),
        expected_user_id: "812".into(),
        token_env: "MYNOU_SYNTHETIC_COVERED".into(),
        identity_url: "http://127.0.0.1:1/identity".into(),
        watchlist_url: "http://127.0.0.1:1/watchlist".into(),
    });
    config.requesters.destinations.push(Destination {
        id: "family".into(),
        movies_root: directory.0.join("family/movies"),
        series_root: directory.0.join("family/series"),
    });
    config
}

/// An aired episode of a followed series.
fn episode(number: u32) -> Request {
    Request {
        kind: "episode".into(),
        title: "Synthetic followed show".into(),
        year: 2026,
        season: 1,
        episode: number,
        tmdb_id: Some(4242),
        source_path: None,
        source_url: None,
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
    }
}

/// Turns the friend's watchlist on under `policy`.
fn enable(engine: &Engine, policy: &Policy) {
    let mut ledger = lock(&engine.requester_store).unwrap();
    let mut patch = ledger.state.clone();
    patch.accounts.get_mut("friend").unwrap().policy = Policy {
        enabled: true,
        ..policy.clone()
    };
    ledger.save_patch(patch).unwrap();
}

/// The friend's demand for `request` in `state`, as a watchlist poll or the
/// former admission rule left it.
fn record(
    config: &crate::config::Config,
    policy: &Policy,
    request: Request,
    state: &str,
) -> Demand {
    Demand {
        id: Demand::identity("friend", &request),
        account_id: "friend".into(),
        origins: BTreeSet::from(["synthetic:watchlist".to_owned()]),
        capture: Capture::new(config, policy, &request.kind).unwrap(),
        request,
        revision: 1,
        state: state.into(),
        job_id: None,
        admitted_at: None,
        outcome: state.into(),
    }
}

fn save(engine: &Engine, demands: &[Demand]) {
    let mut ledger = lock(&engine.requester_store).unwrap();
    let mut patch = ledger.state.clone();
    for demand in demands {
        patch.demands.insert(demand.id.clone(), demand.clone());
    }
    ledger.save_patch(patch).unwrap();
}

/// One admission and outcome pass, as reconciliation runs it.
fn admit(engine: &Engine) {
    let mut ledger = lock(&engine.requester_store).unwrap();
    let mut jobs = lock(&engine.store).unwrap();
    engine
        .admit_requester_demand(&mut ledger, &mut jobs)
        .unwrap();
}

fn stored(engine: &Engine, id: &str) -> Demand {
    let ledger = lock(&engine.requester_store).unwrap();
    ledger.demand(id).unwrap().unwrap()
}

/// The operator's own request, as a followed series submits it.
fn submit(engine: &Engine, request: Request) -> Job {
    lock(&engine.store).unwrap().submit(request).unwrap()
}

/// Records `job` as its worker would, and reads it back.
fn update(engine: &Engine, job: Job) -> Job {
    let mut store = lock(&engine.store).unwrap();
    store.update(job.clone()).unwrap();
    store.get(&job.id).unwrap().unwrap()
}

fn jobs(engine: &Engine) -> Vec<Job> {
    lock(&engine.store).unwrap().list().unwrap()
}

#[test]
fn a_followed_series_episode_carries_a_friend_demand_while_fetching_and_once_ready() {
    let directory = Directory::new();
    let config = config(&directory);
    let engine = Engine::open_for_management(config.clone()).unwrap();
    let policy = Policy::initial(&config);
    enable(&engine, &policy);
    let operator = submit(&engine, episode(1));
    let demand = record(&config, &policy, episode(1), "pending");
    save(&engine, std::slice::from_ref(&demand));
    admit(&engine);
    let carried = stored(&engine, &demand.id);
    assert_eq!(carried.state, "active");
    assert_eq!(carried.outcome, "active");
    assert_eq!(carried.job_id.as_deref(), Some(operator.id.as_str()));
    assert!(carried.admitted_at.is_some());
    // No second acquisition, and the operator's request is untouched.
    assert_eq!(jobs(&engine), vec![operator.clone()]);

    // Plex lists the episode now, so the operator's request is ready.
    let mut ready = operator;
    ready.state = "ready".into();
    ready.progress = 1.0;
    let ready = update(&engine, ready);
    admit(&engine);
    let done = stored(&engine, &demand.id);
    assert_eq!(done.state, "ready");
    assert_eq!(done.outcome, "ready");
    assert_eq!(done.job_id.as_deref(), Some(ready.id.as_str()));
    assert_eq!(jobs(&engine), vec![ready]);
}

#[test]
fn a_title_binding_governs_a_friend_demand_and_the_operators_work_alike() {
    let directory = Directory::new();
    let config = config(&directory);
    let engine = Engine::open_for_management(config.clone()).unwrap();
    let policy = Policy {
        episode_profile: "sd".into(),
        ..Policy::initial(&config)
    };
    enable(&engine, &policy);
    let operator = submit(&engine, episode(1));
    let demand = record(&config, &policy, episode(1), "pending");
    save(&engine, std::slice::from_ref(&demand));
    // Unbound, the operator's work is selected under the global `hd`, not
    // the `sd` the friend asked for: the owner has to choose.
    admit(&engine);
    let unbound = stored(&engine, &demand.id);
    assert_eq!(unbound.state, "conflict");
    assert_eq!(unbound.outcome, "conflict");
    assert!(unbound.job_id.is_none());
    assert!(unbound.admitted_at.is_none());
    // Bound, both are selected under `uhd`, though the captures still differ.
    engine.bind_title_profile(&episode(1), "uhd").unwrap();
    admit(&engine);
    let bound = stored(&engine, &demand.id);
    assert_eq!(bound.capture.profile_name, "sd");
    assert_eq!(bound.state, "active");
    assert_eq!(bound.outcome, "active");
    assert_eq!(bound.job_id.as_deref(), Some(operator.id.as_str()));
    assert_eq!(jobs(&engine), vec![operator]);
}

#[test]
fn another_library_still_conflicts_without_touching_the_operators_work() {
    let directory = Directory::new();
    let config = config(&directory);
    let engine = Engine::open_for_management(config.clone()).unwrap();
    let family = Policy {
        destination: "family".into(),
        ..Policy::initial(&config)
    };
    enable(&engine, &family);
    let operator = submit(&engine, episode(1));
    // Even one profile for both cannot put the file in the other library.
    engine.bind_title_profile(&episode(1), "uhd").unwrap();
    let demand = record(&config, &family, episode(1), "pending");
    save(&engine, std::slice::from_ref(&demand));
    admit(&engine);
    admit(&engine);
    let row = stored(&engine, &demand.id);
    assert_eq!(row.state, "conflict");
    assert_eq!(row.outcome, "conflict");
    assert!(row.job_id.is_none());
    assert!(row.admitted_at.is_none());
    assert_eq!(jobs(&engine), vec![operator]);
}

#[test]
fn a_carried_demand_follows_the_operators_library_across_restarts() {
    let directory = Directory::new();
    let config = config(&directory);
    let engine = Engine::open_for_management(config.clone()).unwrap();
    let policy = Policy::initial(&config);
    enable(&engine, &policy);
    // A followed series' episode waiting for a release.
    let mut operator = submit(&engine, episode(1));
    operator.state = "wanted".into();
    let operator = update(&engine, operator);
    let demand = record(&config, &policy, episode(1), "pending");
    save(&engine, std::slice::from_ref(&demand));
    admit(&engine);
    assert_eq!(stored(&engine, &demand.id).state, "active");
    assert_eq!(stored(&engine, &demand.id).outcome, "active");
    drop(engine);

    // The operator's work now imports into another root than the demand
    // captured, so the demand no longer claims it.
    let mut moved = config.clone();
    moved.series_root = directory.0.join("moved-series");
    let engine = Engine::open_for_management(moved).unwrap();
    admit(&engine);
    let row = stored(&engine, &demand.id);
    assert_eq!(row.state, "conflict");
    assert_eq!(row.outcome, "conflict");
    assert_eq!(jobs(&engine), vec![operator.clone()]);
    drop(engine);

    // Back in place, the demand follows the work again, which is never
    // requeued for it, though it waits and the demand was linked before.
    let engine = Engine::open_for_management(config).unwrap();
    admit(&engine);
    let row = stored(&engine, &demand.id);
    assert_eq!(row.state, "active");
    assert_eq!(row.outcome, "active");
    assert_eq!(row.job_id.as_deref(), Some(operator.id.as_str()));
    let retry = ControlRequest {
        action: "retry".into(),
        policy: None,
        demand_id: Some(demand.id.clone()),
        apply: false,
        plan_id: None,
    };
    assert!(engine.requester_control("friend", &retry).is_err());
    assert_eq!(jobs(&engine), vec![operator]);
}

#[test]
fn conflicts_left_by_the_former_rule_attach_on_the_next_passes() {
    let directory = Directory::new();
    let config = config(&directory);
    let engine = Engine::open_for_management(config.clone()).unwrap();
    let policy = Policy::initial(&config);
    enable(&engine, &policy);
    // More demands than one pass admits.
    let mut operators = Vec::new();
    for number in 1..=70 {
        let mut job = submit(&engine, episode(number));
        if number % 2 == 0 {
            // Ready because Plex already lists it: no file was recorded.
            job.state = "ready".into();
            job.progress = 1.0;
            job = update(&engine, job);
        }
        operators.push(job);
    }
    // What the former rule left: never admitted, linked to nothing.
    let rows: Vec<_> = (1..=70)
        .map(|number| record(&config, &policy, episode(number), "conflict"))
        .collect();
    save(&engine, &rows);
    for _ in 0..3 {
        admit(&engine);
    }
    for (row, operator) in rows.iter().zip(&operators) {
        let attached = stored(&engine, &row.id);
        let expected = if operator.state == "ready" {
            "ready"
        } else {
            "active"
        };
        assert_eq!(attached.state, expected);
        assert_eq!(attached.outcome, expected);
        assert_eq!(attached.job_id.as_deref(), Some(operator.id.as_str()));
        assert!(attached.admitted_at.is_some());
    }
    let mut after = jobs(&engine);
    after.sort_by_key(|job| job.request.episode);
    assert_eq!(after, operators);
}
