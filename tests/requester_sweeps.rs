//! CI-only bounded, resumable requester watchlist sweeps on synthetic accounts.
use crate::library_support;
use crate::requester_support;
use library_support::Directory;
use mynou::{engine::Engine, json::Value};
use requester_support::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

fn movies(range: std::ops::Range<u32>) -> Vec<Value> {
    range
        .map(|n| movie(n + 1, &format!("Synthetic Sweep Movie {n}")))
        .collect()
}

fn account<'a>(report: &'a Value, id: &str) -> &'a Value {
    report
        .get("accounts")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a.get("account_id").and_then(Value::as_str) == Some(id))
        .unwrap()
}

fn counter(report: &Value, id: &str, name: &str) -> u64 {
    account(report, id)
        .get("sweep")
        .unwrap()
        .get(name)
        .unwrap()
        .as_u64()
        .unwrap()
}

fn flag(report: &Value, id: &str, name: &str) -> bool {
    account(report, id)
        .get("sweep")
        .unwrap()
        .get(name)
        .unwrap()
        .as_bool()
        .unwrap()
}

/// Every demand of an account, read through continuation cursors.
fn all_demands(engine: &Engine, id: &str) -> Vec<Value> {
    let mut after: Option<String> = None;
    let mut out = Vec::new();
    loop {
        let page = engine.requester(id, after.as_deref(), 200).unwrap();
        out.extend(
            page.get("demands")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
        match page.get("next").unwrap().as_str() {
            Some(next) => after = Some(next.into()),
            None => return out,
        }
    }
}

fn states(engine: &Engine, id: &str) -> (usize, usize) {
    let demands = all_demands(engine, id);
    let removed = demands
        .iter()
        .filter(|d| d.get("state").and_then(Value::as_str) == Some("removed"))
        .count();
    (demands.len(), removed)
}

fn progress(engine: &Engine, id: &str) -> Value {
    engine
        .requester(id, None, 1)
        .unwrap()
        .get("sweep")
        .unwrap()
        .clone()
}

fn cursor(engine: &Engine, id: &str) -> String {
    engine
        .requester(id, None, 1)
        .unwrap()
        .get("cursor")
        .unwrap()
        .as_str()
        .unwrap()
        .into()
}

fn position(engine: &Engine, id: &str) -> u64 {
    progress(engine, id)
        .get("position")
        .unwrap()
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// One pass for an account, checking the per-pass work bounds. The account
/// deadline may end a pass early on a slow machine, so tests never rely on how
/// many pages one pass reads.
fn pass(engine: &Engine, id: &str) -> Value {
    let report = engine.sync_requesters().unwrap();
    no_credentials(&report);
    let pages = counter(&report, id, "pages");
    assert!(pages <= 8);
    // An identity check and at most two listing reads per page.
    assert!(counter(&report, id, "requests") <= 3 * pages);
    assert!(counter(&report, id, "rows") <= 200 * pages);
    report
}

#[test]
fn large_watchlists_resume_across_passes_and_restarts_without_starving_other_accounts() {
    let dir = Directory::new();
    let accounts = Accounts::open();
    // 1,700 movies exceed the former 512-request account poll limit and need
    // more than the eight pages one pass may read.
    accounts.watchlist("alice", movies(0..1_700));
    accounts.watchlist("bob", movies(5_000..5_001));
    let cfg = accounts.config(&dir.0);
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    let report = pass(&engine, "alice");
    assert!(!flag(&report, "alice", "published"));
    // The other account was not starved by the large one.
    assert!(flag(&report, "bob", "published"));
    assert_eq!(states(&engine, "bob"), (1, 0));
    let mut rows = counter(&report, "alice", "rows");
    let first = position(&engine, "alice");
    assert!(first > 0 && first < 1_700);
    assert_eq!(states(&engine, "alice"), (first as usize, 0));
    assert_eq!(cursor(&engine, "alice"), "0");
    drop(engine);

    // A restart resumes from the durable sweep instead of the first page:
    // each of the two confirming traversals commits every entry exactly once.
    let engine = Engine::open_for_management(cfg).unwrap();
    assert_eq!(position(&engine, "alice"), first);
    loop {
        let report = pass(&engine, "alice");
        rows += counter(&report, "alice", "rows");
        if flag(&report, "alice", "published") {
            break;
        }
        assert_eq!(cursor(&engine, "alice"), "0");
    }
    assert_eq!(rows, 3_400);
    assert_eq!(cursor(&engine, "alice"), "2");
    assert_eq!(progress(&engine, "alice"), Value::Null);
    assert_eq!(states(&engine, "alice"), (1_700, 0));
}

/// Passes until the running sweep ends; returns whether it was published.
fn finish_sweep(engine: &Engine) -> bool {
    loop {
        let report = pass(engine, "alice");
        // Only the account deadline may end a pass early here.
        assert!(matches!(
            account(&report, "alice")
                .get("error")
                .and_then(Value::as_str),
            None | Some("Plex account poll deadline reached")
        ));
        if flag(&report, "alice", "published") {
            return true;
        }
        if flag(&report, "alice", "restarted") {
            return false;
        }
    }
}

#[test]
fn removals_wait_for_a_complete_sweep_of_an_unchanged_listing() {
    let dir = Directory::new();
    let accounts = Accounts::open();
    // More than one pass per sweep: at most eight pages each.
    accounts.watchlist("alice", movies(0..2_000));
    let engine = Engine::open_for_management(accounts.config(&dir.0)).unwrap();
    assert!(finish_sweep(&engine));
    assert_eq!(cursor(&engine, "alice"), "2");
    assert_eq!(states(&engine, "alice"), (2_000, 0));

    // Part of a sweep later the upstream fails: committed progress stays and
    // the sweep resumes at the same position once the upstream recovers.
    assert!(!flag(&pass(&engine, "alice"), "alice", "published"));
    while position(&engine, "alice") <= 101 {
        assert!(!flag(&pass(&engine, "alice"), "alice", "published"));
    }
    let partial = position(&engine, "alice");
    accounts.response("/alice/watchlist", 503, container(Vec::new()));
    let report = engine.sync_requesters().unwrap();
    assert_eq!(
        account(&report, "alice")
            .get("error")
            .and_then(Value::as_str),
        Some("Plex account poll failed")
    );
    assert_eq!(position(&engine, "alice"), partial);

    // Item 100 leaves the list behind the cursor: the rest of the listing
    // shifts under the sweep, which therefore cannot prove the removal and
    // starts over with a new generation.
    let mut shorter = movies(0..2_000);
    shorter.remove(100);
    accounts.watchlist("alice", shorter);
    assert!(!finish_sweep(&engine));
    assert_eq!(cursor(&engine, "alice"), "2");
    assert_eq!(states(&engine, "alice"), (2_000, 0));

    // Part of the next sweep proves nothing either.
    let report = pass(&engine, "alice");
    if !flag(&report, "alice", "published") {
        assert_eq!(states(&engine, "alice"), (2_000, 0));
        assert!(finish_sweep(&engine));
    }
    // A complete sweep of the unchanged list publishes and removes it.
    assert_eq!(states(&engine, "alice"), (2_000, 1));
    let removed = all_demands(&engine, "alice")
        .into_iter()
        .find(|d| d.get("state").and_then(Value::as_str) == Some("removed"))
        .unwrap();
    assert_eq!(
        removed
            .get("request")
            .unwrap()
            .get("title")
            .unwrap()
            .as_str(),
        Some("Synthetic Sweep Movie 100")
    );
}

#[test]
fn an_entry_that_cannot_be_resolved_keeps_the_entries_before_it() {
    let dir = Directory::new();
    let accounts = Accounts::open();
    // The catalog is disabled, so the series entry cannot be resolved.
    let mut items = movies(0..2);
    items.push(show());
    items.extend(movies(2..3));
    accounts.watchlist("alice", items);
    let engine = Engine::open_for_management(accounts.config(&dir.0)).unwrap();
    // The second pass resumes at the failing entry: nothing is read twice.
    for rows in [2, 0] {
        let report = engine.sync_requesters().unwrap();
        assert_eq!(
            account(&report, "alice")
                .get("error")
                .and_then(Value::as_str),
            Some("Plex account poll failed")
        );
        assert_eq!(counter(&report, "alice", "rows"), rows);
        assert_eq!(position(&engine, "alice"), 2);
        assert_eq!(states(&engine, "alice"), (2, 0));
    }
}

#[test]
fn the_single_account_watchlist_resumes_its_sweep_across_passes_and_restarts() {
    let dir = Directory::new();
    let accounts = Accounts::open();
    accounts.watchlist("alice", movies(0..850));
    let mut cfg = accounts.config(&dir.0);
    cfg.requesters.accounts.clear();
    cfg.plex.enabled = true;
    cfg.plex.url = accounts.url.clone();
    cfg.plex.watchlist_url = format!("{}/alice/watchlist", accounts.url);
    cfg.plex.token_override = Some(std::env::var("MYNOU_TEST_SECRET_A").unwrap());
    let reads = || {
        accounts
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|path| *path == "/alice/watchlist")
            .count()
    };
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    assert_eq!(engine.sync().unwrap(), 100 + 7 * 99);
    assert_eq!(reads(), 8);
    drop(engine);
    let engine = Engine::open_for_management(cfg).unwrap();
    assert_eq!(engine.sync().unwrap(), 850 - (100 + 7 * 99));
    assert_eq!(reads(), 9);
    // The next sweep starts from the top; submissions are idempotent.
    assert_eq!(engine.sync().unwrap(), 0);
    assert_eq!(reads(), 17);
}

#[test]
fn same_total_reorders_require_a_matching_traversal_before_retiring_origins() {
    let dir = Directory::new();
    let accounts = Accounts::open();
    accounts.watchlist("alice", movies(0..1_700));
    let cfg = accounts.config(&dir.0);
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    assert!(finish_sweep(&engine));
    let published = cursor(&engine, "alice");
    assert!(!flag(&pass(&engine, "alice"), "alice", "published"));
    let boundary = position(&engine, "alice") as usize;
    assert!(boundary > 0 && boundary + 10 < 1_700);

    // Remove a previously seen item, move a known unseen item before the
    // cursor, and append a replacement. Both total and boundary anchor stay
    // unchanged, so the old anchor-only heuristic skipped the moved origin.
    let moved_title = format!("Synthetic Sweep Movie {}", boundary + 10);
    let mut edited = movies(0..1_700);
    let moved = edited.remove(boundary + 10);
    edited.remove(0);
    edited.insert(0, moved);
    edited.extend(movies(1_700..1_701));
    accounts.watchlist("alice", edited);

    // Finishing the misleading traversal must start verification, never
    // publish its incomplete set of origins. All request/row bounds still hold.
    loop {
        let report = pass(&engine, "alice");
        assert!(!flag(&report, "alice", "published"));
        assert_eq!(cursor(&engine, "alice"), published);
        assert_eq!(states(&engine, "alice").1, 0);
        if progress(&engine, "alice")
            .get("verifying")
            .and_then(Value::as_bool)
            == Some(true)
        {
            break;
        }
    }
    drop(engine);
    // Verification survives a service restart, including its candidate digest.
    let engine = Engine::open_for_management(cfg.clone()).unwrap();
    assert!(finish_sweep(&engine));
    let demands = all_demands(&engine, "alice");
    let removed: Vec<_> = demands
        .iter()
        .filter(|d| d.get("state").and_then(Value::as_str) == Some("removed"))
        .collect();
    assert_eq!(removed.len(), 1);
    assert_eq!(
        removed[0]
            .get("request")
            .unwrap()
            .get("title")
            .and_then(Value::as_str),
        Some("Synthetic Sweep Movie 0")
    );
    let moved = demands
        .iter()
        .find(|d| {
            d.get("request")
                .unwrap()
                .get("title")
                .and_then(Value::as_str)
                == Some(moved_title.as_str())
        })
        .unwrap();
    assert_ne!(moved.get("state").and_then(Value::as_str), Some("removed"));
    // Reopening preserves the true removal and the moved origin.
    drop(engine);
    let engine = Engine::open_for_management(cfg).unwrap();
    assert_eq!(states(&engine, "alice"), (1_701, 1));
}

fn record(engine: &Engine, id: &str, name: &str) -> Value {
    engine
        .requester(id, None, 1)
        .unwrap()
        .get(name)
        .unwrap()
        .clone()
}

#[test]
fn a_request_cut_off_by_the_account_deadline_reports_the_deadline() {
    let dir = Directory::new();
    let accounts = Accounts::open();
    accounts.watchlist("alice", movies(0..3));
    accounts.watchlist("bob", movies(10..11));
    let engine = Engine::open_for_management(accounts.config(&dir.0)).unwrap();
    let polled_at = record(&engine, "alice", "polled_at");

    // The identity response arrives only after the account deadline.
    *accounts.held.lock().unwrap() = Some("/alice/identity".into());
    let report = engine.sync_requesters().unwrap();
    no_credentials(&report);
    assert_eq!(
        account(&report, "alice")
            .get("error")
            .and_then(Value::as_str),
        Some("Plex account poll deadline reached")
    );
    assert_eq!(
        record(&engine, "alice", "last_error").as_str(),
        Some("Plex account poll deadline reached")
    );
    // Running out of time is not a poll: the account stays due.
    assert_eq!(record(&engine, "alice", "polled_at"), polled_at);
    assert_eq!(states(&engine, "alice"), (0, 0));
    // The other account keeps its own budget.
    assert!(flag(&report, "bob", "published"));

    *accounts.held.lock().unwrap() = None;
    assert!(finish_sweep(&engine));
    assert_eq!(states(&engine, "alice"), (3, 0));
    assert_eq!(record(&engine, "alice", "last_error"), Value::Null);
}

/// A catalog that answers films at once and holds every series request until
/// the client hangs up, like a TMDB slower than an account's time budget.
struct SlowCatalog {
    url: String,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SlowCatalog {
    fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/3", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("Catalog fixture accept failed: {e}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap();
                if head.split(' ').nth(1).unwrap().starts_with("/3/tv/") {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    stream
                        .set_read_timeout(Some(Duration::from_millis(20)))
                        .unwrap();
                    loop {
                        assert!(Instant::now() < deadline, "Held request never hung up");
                        match stream.read(&mut [0; 64]) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                    }
                    continue;
                }
                let body = r#"{"runtime":100,"original_language":"en"}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            url,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for SlowCatalog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take()
            && let Err(e) = handle.join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(e)
        }
    }
}

#[test]
fn a_catalog_request_cut_off_by_the_account_deadline_is_not_an_error() {
    let dir = Directory::new();
    let accounts = Accounts::open();
    let catalog = SlowCatalog::open();
    let mut items = movies(0..2);
    items.push(show());
    items.extend(movies(2..3));
    accounts.watchlist("alice", items);
    let mut config = accounts.config(&dir.0);
    config.catalog.enabled = true;
    config.catalog.url = catalog.url.clone();
    config.catalog.token_env = "MYNOU_TEST_SECRET_A".into();
    let engine = Engine::open_for_management(config).unwrap();

    // The series outlasts the account's time budget once both films are
    // resolved: the pass succeeds and the next one resumes at the series.
    let report = engine.sync_requesters().unwrap();
    no_credentials(&report);
    let alice = account(&report, "alice");
    assert_eq!(alice.get("success").and_then(Value::as_bool), Some(true));
    assert!(alice.get("error").is_none());
    assert_eq!(record(&engine, "alice", "last_error"), Value::Null);
    assert_eq!(position(&engine, "alice"), 2);
    assert_eq!(states(&engine, "alice"), (2, 0));

    // A pass that resolves nothing in time says so as a deadline, not as a
    // failure of the catalog.
    let report = engine.sync_requesters().unwrap();
    let alice = account(&report, "alice");
    let error = alice.get("error").and_then(Value::as_str);
    assert_eq!(error, Some("Plex account poll deadline reached"));
    assert_eq!(position(&engine, "alice"), 2);
    assert_eq!(states(&engine, "alice"), (2, 0));
}
