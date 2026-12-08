use crate::{config, engine::Engine, json, server::route};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);
/// Loading settings replaces the process-wide secrets; these tests take turns.
static SECRETS: Mutex<()> = Mutex::new(());

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "mynou-settings-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Opens the saved settings without binding the default BitTorrent port.
fn open(dir: &Directory) -> std::sync::Arc<Engine> {
    let mut config = config::load(&dir.0).unwrap();
    config.downloads_enabled = false;
    Engine::open(config).unwrap()
}

fn call(engine: &std::sync::Arc<Engine>, method: &str, path: &str, body: &str) -> json::Value {
    // Reports may carry secret names: keep them out of panic messages.
    let Ok((200..=299, value)) = route(engine, method, path, body.as_bytes()) else {
        panic!("{method} {path} failed");
    };
    value
}

#[test]
fn saved_settings_are_validated_and_survive_reopening() {
    let _turn = SECRETS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Directory::new();
    let engine = open(&dir);
    // Folders show as full paths, under the data directory by default.
    let defaults = super::full_folders(config::default_json(), &engine.config().data_dir).unwrap();
    let movies = engine.config().data_dir.join("library/movies");
    assert_eq!(
        defaults.get("library").and_then(|l| l.get("movies_root")),
        Some(&json::Value::String(movies.to_string_lossy().into_owned()))
    );
    let report = call(&engine, "GET", "/api/settings", "");
    assert_eq!(report.get("settings"), Some(&defaults));
    assert_eq!(report.get("applying"), Some(&json::Value::Bool(false)));
    // Invalid documents are refused and change nothing.
    for body in [
        r#"{"settings":{"schema_version":1,"bogus":true}}"#,
        r#"{"settings":[]}"#,
    ] {
        assert!(route(&engine, "POST", "/api/settings", body.as_bytes()).is_err());
    }
    assert_eq!(
        call(&engine, "GET", "/api/settings", "").get("settings"),
        Some(&defaults)
    );
    let mut document = config::default_json();
    document.insert("workers", 3_u32);
    // A folder must not be a file.
    let mut library = json::Value::object();
    library.insert("movies_root", "~");
    library.insert("series_root", "/etc/hosts");
    let mut file = document.clone();
    file.insert("library", library);
    let mut body = json::Value::object();
    body.insert("settings", file);
    assert!(
        route(
            &engine,
            "POST",
            "/api/settings",
            json::stringify(&body).as_bytes()
        )
        .is_err()
    );
    let mut body = json::Value::object();
    body.insert("settings", document.clone());
    let reply = call(&engine, "POST", "/api/settings", &json::stringify(&body));
    assert_eq!(
        reply.get("state").and_then(json::Value::as_str),
        Some("saved")
    );
    drop(engine);
    let config = config::load(&dir.0).unwrap();
    assert_eq!(config.workers, 3);
    // Saved with full folder paths.
    assert_eq!(
        config.document,
        super::full_folders(document, &config.data_dir).unwrap()
    );
    assert_eq!(config.store_dir, dir.0.join("state/jobs"));
}

#[test]
fn secrets_are_write_only_and_apply_at_once() {
    let _turn = SECRETS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Directory::new();
    let engine = open(&dir);
    let name = "MYNOU_SETTINGS_TEST_TOKEN";
    let saved = call(
        &engine,
        "POST",
        "/api/secrets",
        &format!(r#"{{"name":"{name}","value":"value-never-returned"}}"#),
    );
    let text = json::stringify(&saved);
    assert!(text.contains(name) && text.contains("stored"));
    assert!(!text.contains("value-never-returned"));
    // The log hides a saved value wherever it appears.
    assert_eq!(
        crate::logs::redact("tracker answered value-never-returned"),
        "tracker answered [redacted]"
    );
    assert!(!json::stringify(&call(&engine, "GET", "/api/settings", "")).contains("value-never"));
    assert_eq!(config::secret(name).unwrap(), "value-never-returned");
    for body in [
        r#"{"name":"lower","value":"x"}"#,
        r#"{"name":"MYNOU_X","value":""}"#,
        r#"{"name":"MYNOU_X","value":"a\nb"}"#,
        r#"{"name":"MYNOU_X","value":"x","extra":1}"#,
    ] {
        assert!(route(&engine, "POST", "/api/secrets", body.as_bytes()).is_err());
    }
    drop(engine);
    config::install_secrets(Default::default());
    // Saved secrets load with the settings.
    config::load(&dir.0).unwrap();
    assert_eq!(config::secret(name).unwrap(), "value-never-returned");
    let engine = open(&dir);
    call(
        &engine,
        "POST",
        "/api/secrets",
        &format!(r#"{{"name":"{name}","value":null}}"#),
    );
    assert!(config::secret(name).is_err());
    assert!(json::stringify(&call(&engine, "GET", "/api/secrets", "")).contains("missing"));
}

#[test]
fn updates_are_automatic_by_default_and_only_a_staged_one_installs() {
    let _turn = SECRETS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Directory::new();
    let engine = open(&dir);
    assert!(engine.config().updates_automatic);
    let mut document = config::default_json();
    document.insert("updates", json::parse(r#"{"automatic":false}"#).unwrap());
    assert!(
        !config::from_json(&document, &dir.0)
            .unwrap()
            .updates_automatic
    );
    let report = call(&engine, "GET", "/api/update", "");
    assert_eq!(
        report.get("version").and_then(json::Value::as_str),
        Some(env!("CARGO_PKG_VERSION"))
    );
    // A development build never replaces itself.
    assert!(
        report
            .get("eligible")
            .and_then(json::Value::as_str)
            .is_some_and(|reason| reason.contains("published release"))
    );
    let (status, _) = route(&engine, "POST", "/api/update/install", b"").unwrap();
    assert_eq!(status, 409);
    assert!(!engine.stopped.load(Ordering::Acquire));
}

/// Settings for a supervised engine: a loopback API, no BitTorrent port of
/// its own and no peers, with `change` applied.
fn running_document(change: impl FnOnce(&mut json::Value)) -> json::Value {
    let mut value = config::default_json();
    value.insert("listen", "127.0.0.1:0");
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("enabled", false);
    downloads.insert("listen_port", 0_u32);
    downloads.insert("dht", false);
    downloads.insert("pex", false);
    change(&mut value);
    value
}

/// An engine run by the service, as it started with `document` saved: its
/// native client is open when downloads are on.
fn supervised(dir: &Directory, document: &json::Value) -> std::sync::Arc<Engine> {
    let engine = open(dir);
    let mut body = json::Value::object();
    body.insert("settings", document.clone());
    call(&engine, "POST", "/api/settings", &json::stringify(&body));
    drop(engine);
    let engine = Engine::open_serving(config::load(&dir.0).unwrap()).unwrap();
    while !engine.startup_step().unwrap() {}
    engine.supervised.store(true, Ordering::Release);
    engine
}

/// Posts `document` as the settings: the status and the reply.
fn post(engine: &std::sync::Arc<Engine>, document: &json::Value) -> (u16, json::Value) {
    let mut body = json::Value::object();
    body.insert("settings", document.clone());
    let body = json::stringify(&body);
    let Ok(answer) = route(engine, "POST", "/api/settings", body.as_bytes()) else {
        panic!("POST /api/settings failed");
    };
    answer
}

fn state(reply: &json::Value) -> Option<&str> {
    reply.get("state").and_then(json::Value::as_str)
}

#[test]
fn a_change_that_applies_live_leaves_mynou_running() {
    let _turn = SECRETS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Directory::new();
    let enabled = |value: &mut json::Value| {
        let downloads = value.get_mut("downloads").unwrap();
        downloads.insert("enabled", true);
    };
    let engine = supervised(&dir, &running_document(enabled));
    let client = engine.native_client().unwrap() as *const crate::torrent::Client;
    let port = engine.native_client().unwrap().listen_port();
    let id = "0123456789012345678901234567890123456789";
    engine
        .native_client()
        .unwrap()
        .ensure(&format!("magnet:?xt=urn:btih:{id}"))
        .unwrap();
    let changed = running_document(|value| {
        enabled(value);
        let downloads = value.get_mut("downloads").unwrap();
        downloads.insert("max_active", 5_u32);
        downloads.insert("max_peers", 9_u32);
        downloads.insert("upload_limit_bps", 4_096_u32);
        let monitoring = value.get_mut("monitoring").unwrap();
        monitoring.insert("enabled", true);
        let wanted = value.get_mut("wanted").unwrap();
        wanted.insert("interval_secs", 3_600_u32);
        value.insert("updates", json::parse(r#"{"automatic":false}"#).unwrap());
    });
    let (status, reply) = post(&engine, &changed);
    assert_eq!((status, state(&reply)), (200, Some("applied")));
    assert!(reply.get("restart_reasons").is_none());
    // The running engine and its client took it: nothing reopened.
    assert!(!engine.stopped.load(Ordering::Acquire));
    assert!(!engine.settings_need_reload());
    let config = engine.config();
    assert_eq!(config.downloads.max_active, 5);
    assert!(config.monitoring.enabled);
    assert_eq!(config.wanted.interval_secs, 3_600);
    assert!(!config.updates_automatic);
    let native = engine.native_client().unwrap();
    assert!(std::ptr::eq(native, client));
    assert_eq!(native.listen_port(), port);
    assert!(native.contains(id).unwrap());
    let tuned = native.tuned();
    assert_eq!((tuned.max_active, tuned.max_peers), (5, 9));
    let status = engine.status().unwrap();
    assert_eq!(
        status.get("monitoring_enabled"),
        Some(&json::Value::Bool(true))
    );
    let report = call(&engine, "GET", "/api/settings", "");
    assert_eq!(report.get("applying"), Some(&json::Value::Bool(false)));
    let shown = super::full_folders(changed.clone(), &dir.0).unwrap();
    assert_eq!(report.get("settings"), Some(&shown));
    assert_eq!(report.get("active"), Some(&shown));
    // Kept for the next start.
    drop(engine);
    let saved = config::load(&dir.0).unwrap();
    assert_eq!(saved.downloads.max_active, 5);
    assert!(saved.monitoring.enabled);
}

#[test]
fn an_engine_still_starting_opens_again_with_the_change() {
    let _turn = SECRETS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Directory::new();
    let mut config = config::load(&dir.0).unwrap();
    config.downloads_enabled = false;
    let engine = Engine::open_serving(config).unwrap();
    engine.supervised.store(true, Ordering::Release);
    let changed = running_document(|value| {
        let downloads = value.get_mut("downloads").unwrap();
        downloads.insert("max_active", 5_u32);
    });
    let (status, reply) = post(&engine, &changed);
    assert_eq!((status, state(&reply)), (202, Some("applying")));
    let reasons = reply.get("restart_reasons").and_then(json::Value::as_array);
    assert_eq!(
        reasons.unwrap(),
        &[json::Value::from("Mynou is still starting")]
    );
    assert_eq!(engine.config().downloads.max_active, 2);
}

#[test]
fn a_change_that_needs_a_new_engine_says_why_and_changes_nothing_before() {
    let _turn = SECRETS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Directory::new();
    let before = running_document(|_| {});
    let engine = supervised(&dir, &before);
    // Refused documents change neither the running nor the saved settings.
    for body in [
        r#"{"settings":{"schema_version":1,"bogus":true}}"#,
        r#"{"settings":{"schema_version":1,"downloads":{"max_active":"many"}}}"#,
    ] {
        assert!(route(&engine, "POST", "/api/settings", body.as_bytes()).is_err());
    }
    assert!(!engine.settings_need_reload());
    assert_eq!(engine.config().downloads.max_active, 2);
    let changed = running_document(|value| {
        value.insert("workers", 3_u32);
        let downloads = value.get_mut("downloads").unwrap();
        downloads.insert("max_active", 5_u32);
    });
    let (status, reply) = post(&engine, &changed);
    assert_eq!((status, state(&reply)), (202, Some("applying")));
    let reasons = reply.get("restart_reasons").and_then(json::Value::as_array);
    assert_eq!(
        reasons.unwrap(),
        &[json::Value::from("Request workers (workers)")]
    );
    // The new engine applies all of it; until then nothing runs it.
    assert!(engine.settings_need_reload());
    assert_eq!(engine.config().workers, 2);
    assert_eq!(engine.config().downloads.max_active, 2);
    // A later change waits for that new engine too.
    let later = running_document(|value| {
        value.insert("workers", 3_u32);
        let downloads = value.get_mut("downloads").unwrap();
        downloads.insert("max_active", 4_u32);
    });
    let (status, reply) = post(&engine, &later);
    assert_eq!((status, state(&reply)), (202, Some("applying")));
    let reasons = reply.get("restart_reasons").and_then(json::Value::as_array);
    assert_eq!(
        reasons.unwrap(),
        &[json::Value::from(
            "A change saved just before is still being applied"
        )]
    );
    assert_eq!(
        engine.take_pending_settings().unwrap().downloads.max_active,
        4
    );
    drop(engine);
    // Only the new engine saves it.
    let saved = config::load(&dir.0).unwrap();
    assert_eq!((saved.workers, saved.downloads.max_active), (2, 2));
}

#[test]
fn an_indexer_turned_off_or_on_applies_to_its_policy_at_once() {
    let _turn = SECRETS.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Directory::new();
    let with = |enabled: bool, priority: u32| {
        running_document(|value| {
            let source = json::parse(&format!(
                r#"{{"id":"fixture","name":"Fixture","kind":"json",
                "url":"http://127.0.0.1:9/indexer","enabled":{enabled},
                "priority":{priority}}}"#
            ))
            .unwrap();
            value.insert("indexers", json::Value::Array(vec![source]));
        })
    };
    let engine = supervised(&dir, &with(true, 1));
    let policy = |engine: &Engine| {
        let report = engine.indexers().unwrap();
        let sources = report.get("sources").and_then(json::Value::as_array);
        let row = sources.unwrap()[0].clone();
        let text = |key| {
            row.get(key)
                .and_then(json::Value::as_str)
                .unwrap()
                .to_owned()
        };
        let enabled = row.get("enabled") == Some(&json::Value::Bool(true));
        (enabled, text("policy_revision"), text("last_action"))
    };
    assert_eq!(policy(&engine), (true, "1".into(), "initial".into()));
    let (_, reply) = post(&engine, &with(false, 1));
    assert_eq!(state(&reply), Some("applied"));
    assert_eq!(policy(&engine), (false, "2".into(), "pause".into()));
    assert!(!engine.config().sources[0].options.enabled);
    // Its priority is read at each search; the policy stays.
    let (_, reply) = post(&engine, &with(false, 7));
    assert_eq!(state(&reply), Some("applied"));
    assert_eq!(engine.config().sources[0].options.priority, 7);
    assert_eq!(policy(&engine), (false, "2".into(), "pause".into()));
    let (_, reply) = post(&engine, &with(true, 7));
    assert_eq!(state(&reply), Some("applied"));
    assert_eq!(policy(&engine), (true, "3".into(), "enable".into()));
    drop(engine);
    // A start finds the policy as the settings left it.
    let engine = Engine::open_for_management(config::load(&dir.0).unwrap()).unwrap();
    assert_eq!(policy(&engine), (true, "3".into(), "enable".into()));
}
