//! A transfer whose requests were all cancelled pauses, unless it owes its
//! private swarm: it then finishes and seeds, and imports nothing. The
//! torrents are synthetic and name no tracker, on a client without DHT or
//! PEX, so nothing leaves the machine; validation runs in CI.
use super::{Engine, KEPT_SEEDING, lock};
use crate::{
    bencode::{self, Value as B},
    config::{self, Config},
    crypto::{random_bytes, sha1},
    json::Value,
    store::Request,
    torrent::{TorrentControl, index_handmade_transfer},
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "mynou-kept-seeding-{}",
            hex(&random_bytes::<8>().unwrap())
        )))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Native transfers on a peerless client (no DHT or PEX) with a loopback API.
fn config(directory: &Directory) -> Config {
    let mut value = config::default_json();
    value.insert("listen", "127.0.0.1:0");
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("enabled", true);
    downloads.insert("listen_port", 0_u32);
    downloads.insert("dht", false);
    downloads.insert("pex", false);
    // Every kept transfer of a test runs at once.
    downloads.insert("max_active", 8_u32);
    config::from_json(&value, &directory.0).unwrap()
}

/// Writes a state file as the native client keeps its own.
fn private_write(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// What a synthetic retained transfer is.
struct Kind {
    private: bool,
    /// Payload bytes its peers already sent, as its catalog counts them.
    downloaded: u64,
    user_paused: bool,
    /// Paused by the sweep of an earlier version, which paused every
    /// transfer whose requests were all cancelled.
    paused_before: bool,
}

/// Retains a transfer of a one-piece torrent that names no tracker, as an
/// earlier run of the native client left it; `order` is its queue place.
fn retained(cfg: &Config, name: &str, order: u64, kind: Kind) -> String {
    let payload = vec![7_u8; 16_384];
    let mut info = BTreeMap::from([
        (b"length".to_vec(), B::Int(16_384)),
        (b"name".to_vec(), B::Bytes(name.as_bytes().to_vec())),
        (b"piece length".to_vec(), B::Int(16_384)),
        (b"pieces".to_vec(), B::Bytes(sha1(&payload).to_vec())),
    ]);
    if kind.private {
        info.insert(b"private".to_vec(), B::Int(1));
    }
    let info = B::Dict(info);
    let id = hex(&sha1(&bencode::encode(&info)));
    let metainfo = bencode::encode(&B::Dict(BTreeMap::from([(b"info".to_vec(), info)])));
    let state = &cfg.downloads.state_dir;
    fs::create_dir_all(state).unwrap();
    private_write(&state.join(format!("{id}.torrent")), &metainfo);
    let mut control = TorrentControl::new(id.clone(), order).unwrap();
    control.downloaded_bytes = kind.downloaded;
    control.user_paused = kind.user_paused;
    private_write(
        &state.join(format!("{id}.control")),
        &control.encode().unwrap(),
    );
    if kind.paused_before {
        private_write(&marker(cfg, &id), b"paused\n");
    }
    index_handmade_transfer(&cfg.downloads, &id).unwrap();
    id
}

/// The file that keeps a transfer paused on Mynou's behalf.
fn marker(cfg: &Config, id: &str) -> PathBuf {
    cfg.downloads.state_dir.join(format!("{id}.paused"))
}

/// A request for a synthetic film, which `transfer` serves.
fn owner(engine: &Engine, transfer: &str, tmdb: u64) -> String {
    let mut store = lock(&engine.store).unwrap();
    let mut job = store
        .submit(Request {
            kind: "movie".into(),
            title: format!("Synthetic film {tmdb}"),
            year: 2026,
            season: 0,
            episode: 0,
            tmdb_id: Some(tmdb),
            source_path: None,
            source_url: None,
            runtime_minutes: None,
            source_numbering: None,
            original_language: None,
        })
        .unwrap();
    job.download_id = Some(transfer.into());
    store.update(job.clone()).unwrap();
    job.id
}

/// The sweep of transfers whose requests were all cancelled, which every
/// requester reconciliation round runs.
fn sweep(engine: &Engine) {
    for _ in 0..3 {
        engine
            .pause_unwanted_transfers(&mut lock(&engine.store).unwrap())
            .unwrap();
    }
}

fn flag(engine: &Engine, id: &str, name: &str) -> bool {
    engine.transfer(id).unwrap().get(name) == Some(&Value::Bool(true))
}

/// The transfer runs on for its swarm, and says why.
fn assert_kept(engine: &Engine, cfg: &Config, id: &str) {
    // It downloads: only a transfer its client admits gets a worker.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !flag(engine, id, "running") {
        assert!(Instant::now() < deadline, "{id} never ran");
        std::thread::sleep(Duration::from_millis(10));
    }
    let transfer = engine.transfer(id).unwrap();
    assert_eq!(transfer.get("paused"), Some(&Value::Bool(false)), "{id}");
    assert_eq!(transfer.get("user_paused"), Some(&Value::Bool(false)));
    assert_eq!(transfer.get("owes_seeding"), Some(&Value::Bool(true)));
    assert_eq!(transfer.get("kept_seeding"), Some(&Value::Bool(true)));
    assert_eq!(
        transfer.get("message").and_then(Value::as_str),
        Some(KEPT_SEEDING)
    );
    assert!(!marker(cfg, id).exists());
}

/// The transfer is paused on Mynou's behalf, and its files stay.
fn assert_paused(engine: &Engine, cfg: &Config, id: &str) {
    assert!(flag(engine, id, "paused"), "{id}");
    assert!(!flag(engine, id, "running"));
    assert!(!flag(engine, id, "user_paused"));
    assert!(!flag(engine, id, "kept_seeding"));
    assert_eq!(fs::read(marker(cfg, id)).unwrap(), b"paused\n");
    assert!(
        cfg.downloads
            .state_dir
            .join(format!("{id}.torrent"))
            .is_file()
    );
}

#[test]
fn a_cancelled_private_transfer_with_payload_runs_on_and_the_sweep_leaves_it() {
    let directory = Directory::new();
    let cfg = config(&directory);
    let kind = Kind {
        private: true,
        downloaded: 4_096,
        user_paused: false,
        paused_before: false,
    };
    let id = retained(&cfg, "Synthetic.Season.Pack", 1, kind);
    let engine = Engine::open(cfg.clone()).unwrap();
    let job = owner(&engine, &id, 7);
    assert!(!flag(&engine, &id, "kept_seeding"));
    assert!(flag(&engine, &id, "owes_seeding"));
    engine.cancel(&job).unwrap();
    assert_kept(&engine, &cfg, &id);
    sweep(&engine);
    assert_kept(&engine, &cfg, &id);
    // The transfer list says why the transfer still runs.
    let table = engine.transfer_table().unwrap();
    let row = table.rows.iter().find(|row| row.id == id).unwrap();
    assert!(!row.paused);
    assert_eq!(row.message, KEPT_SEEDING);
    // No request owns it any more: nothing is imported from it.
    let saved = lock(&engine.store).unwrap().get(&job).unwrap().unwrap();
    assert_eq!(saved.state, "cancelled");
    assert!(saved.imports.is_empty());
    assert!(!engine.tick().unwrap());
    drop(engine);
    // The rule rests on durable facts only: it holds after a restart.
    let engine = Engine::open(cfg.clone()).unwrap();
    assert_kept(&engine, &cfg, &id);
    sweep(&engine);
    assert_kept(&engine, &cfg, &id);
    // A request that takes the transfer over again owns it as before.
    owner(&engine, &id, 8);
    let transfer = engine.transfer(&id).unwrap();
    assert_eq!(transfer.get("kept_seeding"), Some(&Value::Bool(false)));
    assert_eq!(transfer.get("paused"), Some(&Value::Bool(false)));
}

#[test]
fn the_sweep_pauses_what_owes_nothing_and_never_resumes_a_pause_by_hand() {
    let directory = Directory::new();
    let cfg = config(&directory);
    let private = |downloaded, user_paused, paused_before| Kind {
        private: true,
        downloaded,
        user_paused,
        paused_before,
    };
    // Paused by an earlier version's sweep: it resumes under the new rule.
    let earlier = retained(&cfg, "Synthetic.Earlier", 1, private(4_096, false, true));
    let empty = retained(&cfg, "Synthetic.Empty", 2, private(0, false, false));
    let public = Kind {
        private: false,
        downloaded: 4_096,
        user_paused: false,
        paused_before: false,
    };
    let public = retained(&cfg, "Synthetic.Public", 3, public);
    let by_hand = retained(&cfg, "Synthetic.ByHand", 4, private(4_096, true, true));
    let management = Engine::open_for_management(cfg.clone()).unwrap();
    for (tmdb, id) in [(1, &earlier), (2, &empty), (3, &public), (4, &by_hand)] {
        let job = owner(&management, id, tmdb);
        lock(&management.store).unwrap().cancel(&job).unwrap();
    }
    drop(management);
    let check = |engine: &Engine| {
        assert_kept(engine, &cfg, &earlier);
        assert_paused(engine, &cfg, &empty);
        assert_paused(engine, &cfg, &public);
        assert!(flag(engine, &by_hand, "paused"));
        assert!(flag(engine, &by_hand, "user_paused"));
        assert!(!flag(engine, &by_hand, "kept_seeding"));
    };
    // Opening the client sweeps the first page of transfers.
    let engine = Engine::open(cfg.clone()).unwrap();
    check(&engine);
    sweep(&engine);
    check(&engine);
    drop(engine);
    let engine = Engine::open(cfg.clone()).unwrap();
    check(&engine);
    sweep(&engine);
    check(&engine);
    // Resumed by hand, the transfer that owes its swarm stays resumed.
    engine.resume_transfer(&by_hand).unwrap();
    sweep(&engine);
    assert_kept(&engine, &cfg, &by_hand);
}
