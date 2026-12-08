//! An indexer's `enabled` setting drives its runtime source policy, in both
//! directions and across restarts. Loopback indexers only; no real source is
//! contacted.
use crate::library_support::{self, Directory, INDEXER_SECRET, Indexer};
use mynou::{
    config::{self, Config},
    crypto::sha256,
    engine::Engine,
    indexers::ControlRequest,
    integrations,
    inventory::{Change, Index, Key},
    json::{self, Value},
};
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};

/// One configured source: its stable ID, its fixture and its `enabled` setting.
type Source<'a> = (&'a str, &'a Indexer, Option<bool>);

fn config(directory: &Path, sources: &[Source<'_>]) -> Config {
    let mut value = library_support::configuration(None, "{}");
    let sources = sources
        .iter()
        .map(|(id, indexer, enabled)| {
            let mut source = Value::object();
            source.insert("id", *id);
            source.insert("name", format!("fixture {id}"));
            source.insert("kind", "json");
            source.insert(
                "url",
                format!("{}/indexer?apikey={INDEXER_SECRET}", indexer.url),
            );
            source.insert("api_key_env", "MYNOU_POLICY_ABSENT_FIXTURE_KEY_419");
            if let Some(enabled) = enabled {
                source.insert("enabled", *enabled);
            }
            source
        })
        .collect();
    value.insert("indexers", Value::Array(sources));
    config::from_json(&value, directory).unwrap()
}

/// A source left at its default next to one whose setting the test changes.
fn pair<'a>(steady: &'a Indexer, toggled: &'a Indexer, enabled: bool) -> [Source<'a>; 2] {
    [
        ("steady", steady, None),
        ("toggled", toggled, Some(enabled)),
    ]
}

fn open(directory: &Directory, sources: &[Source<'_>]) -> Arc<Engine> {
    Engine::open_for_management(config(&directory.0, sources)).unwrap()
}

fn fixture() -> Indexer {
    Indexer::open(Value::Array(Vec::new()))
}

fn calls(indexer: &Indexer) -> usize {
    indexer.calls.load(Ordering::Relaxed)
}

/// The reported policy of one source: enabled, revision and last action.
fn policy(engine: &Engine, id: &str) -> (bool, String, String) {
    let report = engine.indexers().unwrap();
    let row = report
        .get("sources")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
        .unwrap();
    let text = |key| row.get(key).and_then(Value::as_str).unwrap().to_owned();
    let enabled = row.get("enabled") == Some(&Value::Bool(true));
    (enabled, text("policy_revision"), text("last_action"))
}

fn expected(enabled: bool, revision: &str, action: &str) -> (bool, String, String) {
    (enabled, revision.into(), action.into())
}

/// The configured and failed source counts of one search.
fn search(engine: &Engine) -> (u64, u64) {
    let request = library_support::movie("Fixture Movie");
    let report = integrations::search_report(&engine.config(), &request).unwrap();
    let indexers = report.get("indexers").unwrap();
    let count = |key| indexers.get(key).and_then(Value::as_u64).unwrap();
    (count("configured"), count("failed"))
}

fn control(engine: &Engine, id: &str, action: &str) {
    let mut request = ControlRequest {
        action: action.into(),
        apply: false,
        plan_id: None,
    };
    let preview = engine.indexer_control(id, &request).unwrap();
    request.plan_id = Some(preview.get("plan_id").unwrap().as_str().unwrap().into());
    request.apply = true;
    engine.indexer_control(id, &request).unwrap();
}

fn key(id: &str) -> Key {
    let mut key = [0; 64];
    key[0] = 0x10;
    key[1..33].copy_from_slice(&sha256(id.as_bytes()));
    key
}

fn stored(index: &mut Index, id: &str) -> Value {
    let bytes = index.get(&key(id)).unwrap().unwrap();
    json::parse(std::str::from_utf8(&bytes).unwrap()).unwrap()
}

#[test]
fn a_changed_enabled_setting_reaches_the_runtime_policy() {
    let directory = Directory::new();
    let (steady, toggled) = (fixture(), fixture());

    let engine = open(&directory, &pair(&steady, &toggled, true));
    assert_eq!(policy(&engine, "toggled"), expected(true, "1", "initial"));
    assert_eq!(search(&engine), (2, 0));
    assert_eq!(calls(&toggled), 1);
    drop(engine);

    // Turning it off pauses it: it is neither asked nor counted as a failure.
    let engine = open(&directory, &pair(&steady, &toggled, false));
    assert_eq!(policy(&engine, "toggled"), expected(false, "2", "pause"));
    assert_eq!(search(&engine), (1, 0));
    assert_eq!(calls(&toggled), 1);
    assert_eq!(calls(&steady), 2);
    drop(engine);

    // A restart with the same setting leaves the policy as it is.
    let engine = open(&directory, &pair(&steady, &toggled, false));
    assert_eq!(policy(&engine, "toggled"), expected(false, "2", "pause"));
    drop(engine);

    let engine = open(&directory, &pair(&steady, &toggled, true));
    assert_eq!(policy(&engine, "toggled"), expected(true, "3", "enable"));
    assert_eq!(search(&engine), (2, 0));
    assert_eq!(calls(&toggled), 2);
}

#[test]
fn an_operator_control_lasts_until_the_setting_changes() {
    let directory = Directory::new();
    let indexer = fixture();

    let engine = open(&directory, &[("paused", &indexer, Some(true))]);
    control(&engine, "paused", "pause");
    assert_eq!(policy(&engine, "paused"), expected(false, "2", "pause"));
    drop(engine);

    // The setting did not change: the operator's pause outlives the restart.
    let engine = open(&directory, &[("paused", &indexer, Some(true))]);
    assert_eq!(policy(&engine, "paused"), expected(false, "2", "pause"));
    drop(engine);

    // The setting now agrees with the pause: nothing to apply.
    let engine = open(&directory, &[("paused", &indexer, Some(false))]);
    assert_eq!(policy(&engine, "paused"), expected(false, "2", "pause"));
    drop(engine);

    // A changed setting wins over the earlier control.
    let engine = open(&directory, &[("paused", &indexer, Some(true))]);
    assert_eq!(policy(&engine, "paused"), expected(true, "3", "enable"));
}

#[test]
fn a_source_created_disabled_can_be_enabled_removed_and_added_again() {
    let directory = Directory::new();
    let (steady, toggled) = (fixture(), fixture());

    let engine = open(&directory, &pair(&steady, &toggled, false));
    assert_eq!(policy(&engine, "toggled"), expected(false, "1", "initial"));
    assert_eq!(search(&engine), (1, 0));
    assert_eq!(calls(&toggled), 0);
    drop(engine);

    let engine = open(&directory, &pair(&steady, &toggled, true));
    assert_eq!(policy(&engine, "toggled"), expected(true, "2", "enable"));
    assert_eq!(search(&engine), (2, 0));
    assert_eq!(calls(&toggled), 1);
    drop(engine);

    // Removed, then added back disabled under the same ID.
    drop(open(&directory, &[("steady", &steady, None)]));
    let engine = open(&directory, &pair(&steady, &toggled, false));
    assert_eq!(policy(&engine, "toggled"), expected(false, "3", "pause"));
    assert_eq!(search(&engine), (1, 0));
    assert_eq!(calls(&toggled), 1);
}

#[test]
fn a_policy_stored_by_an_earlier_version_follows_the_setting() {
    let directory = Directory::new();
    let (steady, toggled) = (fixture(), fixture());
    let first = config(&directory.0, &pair(&steady, &toggled, true));
    drop(Engine::open_for_management(first.clone()).unwrap());

    // Rewrite both policies as an earlier version stored them: without the
    // setting they last applied.
    let path = first.store_dir.join("indexers.idx");
    let mut index = Index::open(&path, false).unwrap();
    for id in ["steady", "toggled"] {
        let mut row = stored(&mut index, id);
        let Value::Object(fields) = &mut row else {
            panic!("policy record");
        };
        assert_eq!(fields.remove("configured"), Some(Value::Bool(true)));
        let bytes = json::stringify(&row).into_bytes();
        index.commit(vec![Change::Put(key(id), bytes)]).unwrap();
    }
    drop(index);

    // A read-only engine reports what a start would apply, and writes nothing.
    let settings = config(&directory.0, &pair(&steady, &toggled, false));
    let preview = Engine::open_for_preview(settings).unwrap();
    assert_eq!(policy(&preview, "toggled"), expected(false, "2", "pause"));
    assert_eq!(policy(&preview, "steady"), expected(true, "1", "initial"));
    drop(preview);
    let mut index = Index::open(&path, true).unwrap();
    assert!(stored(&mut index, "toggled").get("configured").is_none());
    drop(index);

    let engine = open(&directory, &pair(&steady, &toggled, false));
    assert_eq!(policy(&engine, "toggled"), expected(false, "2", "pause"));
    // A policy that already matched its setting only records it.
    assert_eq!(policy(&engine, "steady"), expected(true, "1", "initial"));
    assert_eq!(search(&engine), (1, 0));
    assert_eq!(calls(&toggled), 0);
    drop(engine);
    let mut index = Index::open(&path, true).unwrap();
    let row = stored(&mut index, "toggled");
    assert_eq!(row.get("configured"), Some(&Value::Bool(false)));
    let row = stored(&mut index, "steady");
    assert_eq!(row.get("configured"), Some(&Value::Bool(true)));
}
