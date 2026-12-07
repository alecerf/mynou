//! Storage that does not answer: API answers that would wait behind it give
//! up with 503, and transfers that are still starting say so. A FIFO opened
//! for reading without a writer blocks `open()` the way a volume that does
//! not answer does.
use super::{Engine, Workers};
use crate::{
    config,
    json::Value,
    stopping,
    storage::{
        self, API_WAIT, Root,
        tests::{Directory, release, until},
    },
    store::open_tests::fifo,
};
use std::{
    fs,
    sync::{Arc, Mutex, atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

/// Native transfers on a peerless client (no DHT or PEX) with a loopback API.
fn config(directory: &Directory) -> config::Config {
    let mut value = config::default_json();
    value.insert("listen", "127.0.0.1:0");
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("enabled", true);
    downloads.insert("listen_port", 0_u32);
    downloads.insert("dht", false);
    downloads.insert("pex", false);
    config::from_json(&value, &directory.0).unwrap()
}

/// What the API answers to `GET path`.
fn get(engine: &Arc<Engine>, path: &str) -> (u16, Value) {
    match crate::server::route(engine, "GET", path, b"") {
        Ok(reply) => reply,
        Err(error) => (storage::status(&error), storage::failure(&error)),
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

#[test]
fn a_client_still_starting_is_not_reported_as_disabled() {
    let directory = Directory::new("engine-starting");
    // Validation has not run: the client is wanted but not open yet.
    let engine = Engine::open_serving(config(&directory)).unwrap();
    let error = engine.transfers().unwrap_err();
    assert!(error.starts_with(storage::STARTING), "{error}");
    for path in ["/api/transfers/rows", "/api/transfers"] {
        let (status, body) = get(&engine, path);
        assert_eq!(status, 503, "{path}");
        assert_eq!(text(&body, "code"), Some("starting"));
        assert_eq!(
            text(&body, "reason"),
            Some("waiting for startup validation")
        );
    }
    let status = engine.status().unwrap();
    let client = status.get("native_client").unwrap();
    assert_eq!(text(client, "state"), Some("validating"));
    assert_eq!(client.get("opening_since"), Some(&Value::Null));
    assert!(status.get("storage_blocked").is_some());
    assert!(engine.finish_startup().unwrap());
    let status = engine.status().unwrap();
    let client = status.get("native_client").unwrap();
    assert_eq!(text(client, "state"), Some("open"));
    assert_eq!(get(&engine, "/api/transfers/rows").0, 200);
    drop(engine);
    // Without native downloads, the transfers are off, as before.
    let management = Engine::open_for_management(config(&directory)).unwrap();
    let (status, body) = get(&management, "/api/transfers/rows");
    assert_eq!(status, 400);
    assert_eq!(text(&body, "error"), Some("Native downloads are disabled"));
    assert!(body.get("code").is_none());
    let status = management.status().unwrap();
    let client = status.get("native_client").unwrap();
    assert_eq!(text(client, "state"), Some("off"));
}

#[test]
fn answers_behind_a_lock_held_across_a_blocked_call_give_up_with_503() {
    let directory = Directory::new("engine-blocked-lock");
    let engine = Engine::open(config(&directory)).unwrap();
    let client = engine.downloads.get().unwrap();
    let volume = directory.0.join("volume");
    fifo(&volume);
    let (engine, volume) = (&engine, &volume);
    let paths = [
        "/api/transfers/rows",
        "/api/transfers",
        "/api/library/titles",
    ];
    thread::scope(|scope| {
        let (held, holding) = mpsc::channel();
        // Holds the transfer index and the library titles, then blocks on a
        // call that does not return, as a thread holding locks across a call
        // on a volume that hangs.
        let holder = scope.spawn(move || {
            let _index = client.hold_index();
            let _titles = engine.library_titles.lock().unwrap();
            held.send(()).unwrap();
            let _call = storage::enter(Root::Downloads);
            fs::File::open(volume).map(drop)
        });
        holding.recv().unwrap();
        let started = Instant::now();
        let answers: Vec<_> = paths
            .map(|path| scope.spawn(move || get(engine, path)))
            .into_iter()
            .map(|answer| answer.join().unwrap())
            .collect();
        let waited = started.elapsed();
        assert!(waited >= API_WAIT, "{waited:?}");
        assert!(waited < API_WAIT + Duration::from_secs(10), "{waited:?}");
        for (path, (status, body)) in paths.iter().zip(&answers) {
            assert_eq!(*status, 503, "{path}");
            assert_eq!(text(body, "code"), Some("busy"), "{path}");
        }
        let writer = release(volume);
        holder.join().unwrap().unwrap();
        drop(writer);
    });
    for path in paths {
        assert_eq!(get(engine, path).0, 200, "{path}");
    }
}

#[test]
fn a_library_disk_that_does_not_answer_holds_no_answer() {
    let directory = Directory::new("engine-library-disk");
    let config = config(&directory);
    let movies = config.movies_root.clone();
    fs::create_dir_all(movies.parent().unwrap()).unwrap();
    fifo(&movies);
    let engine = Engine::open_for_management(config).unwrap();
    let started = Instant::now();
    let (status, body) = get(&engine, "/api/library/titles");
    assert_eq!(status, 200);
    assert!(started.elapsed() < API_WAIT, "{:?}", started.elapsed());
    let free = body.get("free_bytes").unwrap();
    assert_eq!(free.get("movies"), Some(&Value::Null));
    assert!(matches!(free.get("series"), Some(Value::Number(_))));
    // The reading that does not return is noted on the library.
    assert!(crate::disk::reading(&movies));
    let blocked = storage::blocked_after(Duration::from_millis(100));
    assert!(
        blocked.iter().any(|b| b.root == Root::Library),
        "{blocked:?}"
    );
    // Asked again, the page answers at once, with no new reading waited for.
    let started = Instant::now();
    assert_eq!(get(&engine, "/api/library/titles").0, 200);
    assert!(started.elapsed() < Duration::from_millis(900));
    let writer = release(&movies);
    until(|| !crate::disk::reading(&movies));
    drop(writer);
}

#[test]
fn a_stop_gives_up_on_a_worker_blocked_on_a_volume_and_names_it() {
    let directory = Directory::new("engine-stop");
    let volume = directory.0.join("volume");
    fifo(&volume);
    let engine = Engine::open_for_management(config(&directory)).unwrap();
    // A worker blocked on a volume that does not answer, beside one that
    // stops with the engine.
    let stuck = {
        let volume = volume.clone();
        thread::spawn(move || {
            let _call = storage::enter(Root::Library);
            let _ = fs::File::open(volume);
        })
    };
    let quick = {
        let engine = engine.clone();
        thread::spawn(move || {
            while !engine.stopped.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
        })
    };
    let threads = vec![("library repair", stuck), ("maintenance", quick)];
    let workers = Workers {
        engine: engine.clone(),
        launcher: None,
        threads: Arc::new(Mutex::new(threads)),
    };
    let started = Instant::now();
    let unfinished = workers.stop_by(started + Duration::from_millis(500));
    let waited = started.elapsed();
    assert_eq!(unfinished, ["library repair"]);
    assert!(waited >= Duration::from_millis(500), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    assert!(engine.stopped.load(Ordering::Acquire));
    // The log names the part, never a path.
    let warning = stopping::warning(&unfinished, stopping::STOP_WITHIN);
    assert!(warning.contains("library repair did not stop"), "{warning}");
    assert!(!warning.contains(&*directory.0.to_string_lossy()));
    drop(release(&volume));
}
