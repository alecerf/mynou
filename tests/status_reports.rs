//! What `GET /api/status` says while a long operation holds a store, why an
//! inventory unit is off, and what a transfer's due age measures. Temporary
//! folders, a loopback API and a peerless client only.
use crate::api_support::Server;
use crate::library_support::{self, Directory};
use crate::transfer_support::{Scratch, engine_config};

use mynou::{
    config,
    engine::{Engine, lock},
    json::{self, Value},
    torrent::Client,
};
use std::{thread, time::Duration};

fn status(server: &Server) -> Value {
    let reply = server.call("GET", "/api/status", &[], "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    json::parse(&reply.body).unwrap()
}

fn unit<'a>(status: &'a Value, name: &str) -> &'a Value {
    status.get("inventory").unwrap().get(name).unwrap()
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn seconds(value: &Value, key: &str) -> u64 {
    text(value, key).unwrap().parse().unwrap()
}

#[test]
fn status_answers_with_the_last_counters_while_the_job_store_is_held() {
    let directory = Directory::new();
    let value = library_support::configuration(None, "{}");
    let server = Server::open(config::from_json(&value, &directory.0).unwrap());
    let movie = library_support::movie("Synthetic Status Film");
    lock(&server.engine.store).unwrap().submit(movie).unwrap();
    let current = status(&server);
    assert_eq!(current.get("active"), Some(&Value::Number(1.0)));
    assert_eq!(current.get("stale"), Some(&Value::Bool(false)));

    // A long pass holds the store: the reply neither waits nor empties.
    let held = lock(&server.engine.store).unwrap();
    let busy = status(&server);
    for name in ["jobs", "active", "ready", "library"] {
        assert_eq!(busy.get(name), current.get(name), "{name}");
    }
    assert_eq!(busy.get("stale"), Some(&Value::Bool(true)));
    let fields = json::stringify(busy.get("stale_fields").unwrap());
    assert!(fields.contains("\"active\""), "{fields}");
    let read_at = busy.get("stale_read_at").and_then(Value::as_u64);
    assert!(read_at.is_some());
    assert_eq!(text(unit(&busy, "jobs"), "state"), Some("busy"));
    drop(held);

    let after = status(&server);
    assert_eq!(after.get("stale"), Some(&Value::Bool(false)));
    assert_eq!(after.get("active"), Some(&Value::Number(1.0)));
}

#[test]
fn the_library_unit_names_the_setting_that_turns_it_off() {
    let directory = Directory::new();
    let mut value = library_support::configuration(None, "{}");
    let settings = config::from_json(&value, &directory.0).unwrap();
    let engine = Engine::open_for_management(settings).unwrap();
    let report = engine.status().unwrap();
    let library = unit(&report, "library");
    assert_eq!(text(library, "state"), Some("disabled"));
    assert_eq!(text(library, "unit"), Some("library_upgrade_scan"));
    let reason = text(library, "reason").unwrap();
    assert!(reason.contains("monitoring.enabled"), "{reason}");
    drop(engine);

    // Monitoring on, but downloads off: nothing is searched for either.
    let monitoring = value.get_mut("monitoring").unwrap();
    monitoring.insert("enabled", true);
    let settings = config::from_json(&value, &directory.0).unwrap();
    let engine = Engine::open_for_management(settings).unwrap();
    let report = engine.status().unwrap();
    let library = unit(&report, "library");
    assert_eq!(text(library, "state"), Some("disabled"));
    assert_eq!(
        text(library, "reason"),
        Some("Downloads are off, so no better version is searched for")
    );
}

#[test]
fn an_unfinished_transfer_stays_due_while_the_queue_scan_keeps_up() {
    let scratch = Scratch::new();
    let cfg = engine_config(&scratch.0);
    // A transfer whose swarm has no peer: it waits and never completes.
    let client = Client::open(cfg.downloads.clone()).unwrap();
    client
        .ensure(&format!("magnet:?xt=urn:btih:{:040x}", 7))
        .unwrap();
    drop(client);
    let engine = Engine::open(cfg).unwrap();
    let transfers = || unit(&engine.status().unwrap(), "transfers").clone();
    let mut report = transfers();
    for _ in 0..500 {
        if text(&report, "last_completed_pass_at").is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
        report = transfers();
    }
    assert_eq!(text(&report, "unit"), Some("transfer_queue_scan"));
    assert_eq!(text(&report, "due"), Some("1"));
    let description = text(&report, "due_description").unwrap();
    assert!(description.contains("waiting for peers"), "{description}");
    let since = text(&report, "oldest_due_at").unwrap().to_owned();

    // The scan keeps up: its last pass is recent. The transfer keeps the time
    // it became due, so its due age grows while it waits.
    thread::sleep(Duration::from_millis(1_100));
    let report = transfers();
    assert_eq!(text(&report, "due"), Some("1"));
    assert_eq!(text(&report, "oldest_due_at"), Some(since.as_str()));
    assert!(seconds(&report, "oldest_due_age_secs") >= 1);
    let checkpoint = seconds(&report, "freshness_checkpoint_secs");
    let age = seconds(&report, "last_completed_pass_age_secs");
    assert!(age <= checkpoint, "{age}");
}
