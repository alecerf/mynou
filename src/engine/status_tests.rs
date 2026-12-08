//! Status while a long operation holds a store, and the reasons and units its
//! inventory gives.
use super::{Engine, lock};
use crate::{config, crypto::random_bytes, json::Value, store::Request};
use std::{fs, path::PathBuf};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let suffix: String = random_bytes::<8>()
            .unwrap()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(std::env::temp_dir().join(format!("mynou-engine-status-{suffix}")))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Settings with native transfers on a peerless client (no DHT or PEX), then
/// `change` applied.
fn config(directory: &Directory, change: impl FnOnce(&mut Value)) -> config::Config {
    let mut value = config::default_json();
    value.insert("listen", "127.0.0.1:0");
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("listen_port", 0_u32);
    downloads.insert("seed", false);
    downloads.insert("dht", false);
    downloads.insert("pex", false);
    change(&mut value);
    config::from_json(&value, &directory.0).unwrap()
}

fn movie() -> Request {
    Request {
        kind: "movie".into(),
        title: "Synthetic status movie".into(),
        year: 2026,
        season: 0,
        episode: 0,
        tmdb_id: Some(7),
        source_path: None,
        source_url: None,
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
    }
}

fn fields(status: &Value) -> Vec<&str> {
    let names = status.get("stale_fields").and_then(Value::as_array);
    names.unwrap().iter().filter_map(Value::as_str).collect()
}

fn unit<'a>(status: &'a Value, name: &str) -> &'a Value {
    status.get("inventory").unwrap().get(name).unwrap()
}

/// Status once no store is busy: the transfer worker holds the client's state
/// for moments only.
fn settled(engine: &Engine) -> Value {
    for _ in 0..500 {
        let status = engine.status().unwrap();
        if fields(&status).is_empty() {
            return status;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("a store stayed busy");
}

#[test]
fn counters_of_a_busy_store_keep_their_last_reading() {
    let directory = Directory::new();
    let engine = Engine::open_for_management(config(&directory, |_| {})).unwrap();
    lock(&engine.store).unwrap().submit(movie()).unwrap();
    let status = engine.status().unwrap();
    assert_eq!(status.get("active"), Some(&Value::Number(1.0)));
    assert_eq!(status.get("stale"), Some(&Value::Bool(false)));
    assert!(fields(&status).is_empty());

    let store = lock(&engine.store).unwrap();
    let series = lock(&engine.series_store).unwrap();
    let status = engine.status().unwrap();
    for (name, count) in [
        ("jobs", 1.0),
        ("active", 1.0),
        ("ready", 0.0),
        ("library", 0.0),
    ] {
        assert_eq!(status.get(name), Some(&Value::Number(count)), "{name}");
    }
    assert_eq!(status.get("monitored_series"), Some(&Value::Number(0.0)));
    assert_eq!(status.get("maintenance_error"), Some(&Value::Null));
    assert_eq!(status.get("stale"), Some(&Value::Bool(true)));
    assert_eq!(
        fields(&status).join(" "),
        "jobs active ready library maintenance_error monitored_series"
    );
    let read_at = status.get("stale_read_at").and_then(Value::as_u64);
    assert!(read_at.is_some_and(|at| at <= crate::store::now()));
    // The store's other readings still say that it is busy.
    let jobs = unit(&status, "jobs");
    assert_eq!(jobs.get("state"), Some(&Value::from("busy")));
    drop(series);
    drop(store);

    let status = engine.status().unwrap();
    assert_eq!(status.get("stale"), Some(&Value::Bool(false)));
    assert_eq!(status.get("stale_read_at"), Some(&Value::Null));
}

#[test]
fn transfer_totals_keep_their_last_reading_while_the_index_is_held() {
    let directory = Directory::new();
    let engine = Engine::open(config(&directory, |_| {})).unwrap();
    let client = engine.downloads.get().expect("native transfers opened");
    let status = settled(&engine);
    assert_eq!(status.get("torrents"), Some(&Value::Number(0.0)));
    assert_eq!(status.get("downloaded_bytes"), Some(&Value::from("0")));

    let held = client.hold_index();
    let status = engine.status().unwrap();
    assert_eq!(status.get("torrents"), Some(&Value::Number(0.0)));
    assert_eq!(status.get("downloaded_bytes"), Some(&Value::from("0")));
    assert_eq!(status.get("uploaded_bytes"), Some(&Value::from("0")));
    assert_eq!(
        fields(&status),
        ["torrents", "downloaded_bytes", "uploaded_bytes"]
    );
    let transfers = unit(&status, "transfers");
    assert_eq!(transfers.get("state"), Some(&Value::from("busy")));
    assert!(transfers.get("due_description").is_none());
    drop(held);

    // No stale figure does not yet mean the transfer queue was read again:
    // the transfer worker may hold the index for a moment of its own.
    let mut status = settled(&engine);
    for _ in 0..500 {
        if unit(&status, "transfers").get("state") != Some(&Value::from("busy")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        status = settled(&engine);
    }
    let transfers = unit(&status, "transfers");
    assert_eq!(
        transfers.get("unit"),
        Some(&Value::from("transfer_queue_scan"))
    );
    let text = transfers.get("due_description").and_then(Value::as_str);
    assert!(text.is_some_and(|text| text.contains("waiting for peers")));
}

#[test]
fn the_library_unit_says_why_it_looks_for_no_better_version() {
    let cases: [(bool, bool, bool, Option<&str>); 4] = [
        (false, true, true, Some("monitoring.enabled")),
        (true, false, true, Some("monitoring.search")),
        (true, true, false, Some("Downloads are off")),
        (true, true, true, None),
    ];
    for (enabled, search, downloads, reason) in cases {
        let directory = Directory::new();
        let settings = config(&directory, |value| {
            let monitoring = value.get_mut("monitoring").unwrap();
            monitoring.insert("enabled", enabled);
            monitoring.insert("search", search);
            let section = value.get_mut("downloads").unwrap();
            section.insert("enabled", downloads);
        });
        let engine = Engine::open_for_management(settings).unwrap();
        let status = engine.status().unwrap();
        let library = unit(&status, "library");
        let name = library.get("unit");
        assert_eq!(name, Some(&Value::from("library_upgrade_scan")));
        let state = library.get("state").and_then(Value::as_str);
        let text = library.get("reason").and_then(Value::as_str);
        match reason {
            Some(reason) => {
                assert_eq!(state, Some("disabled"));
                assert!(text.is_some_and(|text| text.contains(reason)), "{text:?}");
            }
            None => {
                assert_eq!(state, Some("ready"));
                assert_eq!(text, None);
            }
        }
        // How long ago the scan last completed, with or without a pass.
        assert!(library.get("last_completed_pass_age_secs").is_some());
    }
}
