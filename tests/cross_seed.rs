//! Synthetic loopback proofs for manual seed-only reuse; no public media.
use crate::transfer_support;
use mynou::{
    bencode, config,
    engine::Engine,
    json::{self, Value},
    net::HttpClient,
    server::Api,
    torrent::{Client, CrossSeedRequest, SelectionUpdate},
};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use transfer_support::*;

struct ApiGuard {
    engine: Arc<Engine>,
    worker: Option<JoinHandle<mynou::Result<()>>>,
}
impl Drop for ApiGuard {
    fn drop(&mut self) {
        self.engine.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap().unwrap();
        }
    }
}

fn request(torrent: &Torrent, mapping: Option<Vec<usize>>) -> CrossSeedRequest {
    CrossSeedRequest {
        metadata: fs::read(&torrent.path).unwrap(),
        mapping: mapping.map(|mapping| mapping.into_iter().map(Some).collect()),
        missing_limit: 0,
    }
}
fn fixture_bytes(length: usize) -> Vec<u8> {
    (0..length).map(|index| (index % 251) as u8).collect()
}
fn scratch() -> Scratch {
    let mut scratch = Scratch::new();
    // macOS temp_dir can contain /var -> /private/var; fixtures need physical roots.
    scratch.0 = scratch.0.canonicalize().unwrap();
    scratch
}
fn failed(client: &Client, id: &str) {
    wait(|| client.transfer(id).unwrap().get("failed") == Some(&Value::Bool(true)));
    let snapshot = client.transfer(id).unwrap();
    assert_eq!(snapshot.get("ready"), Some(&Value::Bool(false)));
    assert_eq!(snapshot.get("selected_ready"), Some(&Value::Bool(false)));
    assert_eq!(client.transfer_stats(id).unwrap().0, 0);
    assert!(client.check(id).is_err());
    assert!(
        client
            .statuses()
            .unwrap()
            .iter()
            .find(|status| status.id == id)
            .unwrap()
            .available_files
            .is_empty()
    );
}

// Accepted sockets may inherit nonblocking mode on macOS. Handle WouldBlock
// explicitly, retaining partial headers and servicing every pending peer fairly.
struct TrackerConnection {
    stream: TcpStream,
    header: Vec<u8>,
    response: Vec<u8>,
    sent: usize,
    event: Option<String>,
    deadline: Instant,
}
impl TrackerConnection {
    fn poll(&mut self) -> std::io::Result<bool> {
        use std::io::{Error, ErrorKind};
        if Instant::now() >= self.deadline {
            return Err(Error::new(ErrorKind::TimedOut, "tracker request deadline"));
        }
        if self.response.is_empty() {
            let mut bytes = [0; 1024];
            match self.stream.read(&mut bytes) {
                Ok(0) => {
                    return Err(Error::new(
                        ErrorKind::UnexpectedEof,
                        "incomplete tracker headers",
                    ));
                }
                Ok(size) => {
                    if self.header.len() + size > 16_384 {
                        return Err(Error::new(
                            ErrorKind::InvalidData,
                            "tracker headers exceed budget",
                        ));
                    }
                    self.header.extend_from_slice(&bytes[..size]);
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
            if !self.header.windows(4).any(|part| part == b"\r\n\r\n") {
                return Ok(false);
            }
            let header = std::str::from_utf8(&self.header).map_err(|_| {
                Error::new(ErrorKind::InvalidData, "invalid tracker header encoding")
            })?;
            let first = header.split("\r\n").next().unwrap_or_default();
            if !first.starts_with("GET ") || !first.ends_with(" HTTP/1.1") {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "invalid tracker request line",
                ));
            }
            self.event = Some(first.to_owned());
            let body = b"d8:intervali30e5:peers0:e";
            self.response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            self.response.extend_from_slice(body);
        }
        match self.stream.write(&self.response[self.sent..]) {
            Ok(0) => Err(Error::new(ErrorKind::WriteZero, "tracker response stalled")),
            Ok(size) => {
                self.sent += size;
                Ok(self.sent == self.response.len())
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

struct Tracker {
    url: String,
    events: Arc<Mutex<Vec<String>>>,
    rejected: Arc<Mutex<Vec<std::io::ErrorKind>>>,
    accepted: Arc<AtomicUsize>,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Tracker {
    fn new() -> Self {
        Self::with_deadline(Duration::from_secs(2))
    }
    fn with_deadline(deadline: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/announce", listener.local_addr().unwrap());
        let events = Arc::new(Mutex::new(Vec::new()));
        let rejected = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepts = accepted.clone();
        let record = events.clone();
        let errors = rejected.clone();
        let stop = stopped.clone();
        let worker = thread::spawn(move || {
            let mut pending: Vec<TrackerConnection> = Vec::new();
            while !stop.load(Ordering::Acquire) {
                // Accept at most one per turn; connection floods cannot starve
                // already accepted requests or the stop flag.
                if pending.len() < 64 {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(true).unwrap();
                            pending.push(TrackerConnection {
                                stream,
                                header: Vec::new(),
                                response: Vec::new(),
                                sent: 0,
                                event: None,
                                deadline: Instant::now() + deadline,
                            });
                            accepts.fetch_add(1, Ordering::Release);
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(error) => panic!("loopback tracker accept: {error}"),
                    }
                }
                let mut index = 0;
                while index < pending.len() {
                    match pending[index].poll() {
                        Ok(false) => index += 1,
                        Ok(true) => {
                            let finished = pending.swap_remove(index);
                            record.lock().unwrap().push(finished.event.unwrap());
                        }
                        Err(error) => {
                            let mut rejected = errors.lock().unwrap();
                            assert!(
                                rejected.len() < 64,
                                "too many rejected tracker fixture connections"
                            );
                            rejected.push(error.kind());
                            pending.swap_remove(index);
                        }
                    }
                }
                thread::sleep(Duration::from_millis(3));
            }
        });
        Self {
            url,
            events,
            rejected,
            accepted,
            stopped,
            worker: Some(worker),
        }
    }
    fn attach(&self, torrent: &Torrent) -> Vec<u8> {
        let bencode::Value::Dict(mut fields) =
            bencode::parse(&fs::read(&torrent.path).unwrap()).unwrap()
        else {
            panic!("torrent");
        };
        fields.insert(
            b"announce".to_vec(),
            bencode::Value::Bytes(self.url.as_bytes().to_vec()),
        );
        bencode::encode(&bencode::Value::Dict(fields))
    }
}
impl Drop for Tracker {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn tracker_peer(tracker: &Tracker) -> TcpStream {
    let address = tracker
        .url
        .strip_prefix("http://")
        .unwrap()
        .strip_suffix("/announce")
        .unwrap();
    let peer = TcpStream::connect(address).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    peer
}

fn tracker_reply(peer: &mut TcpStream) {
    let mut reply = Vec::new();
    peer.read_to_end(&mut reply).unwrap();
    assert!(reply.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(reply.ends_with(b"d8:intervali30e5:peers0:e"));
}

#[test]
fn tracker_retains_fragmented_headers_without_blocking_another_peer() {
    let tracker = Tracker::with_deadline(Duration::from_secs(30));
    let mut partial = tracker_peer(&tracker);
    partial
        .write_all(b"GET /partial HTTP/1.1\r\nHost: loop")
        .unwrap();
    wait(|| tracker.accepted.load(Ordering::Acquire) == 1);
    let mut healthy = tracker_peer(&tracker);
    healthy
        .write_all(b"GET /healthy HTTP/1.1\r\nHost: loopback\r\n\r\n")
        .unwrap();
    tracker_reply(&mut healthy);
    assert_eq!(*tracker.events.lock().unwrap(), ["GET /healthy HTTP/1.1"]);
    assert!(tracker.rejected.lock().unwrap().is_empty());
    partial.write_all(b"back\r\n\r\n").unwrap();
    tracker_reply(&mut partial);
    assert_eq!(
        *tracker.events.lock().unwrap(),
        ["GET /healthy HTTP/1.1", "GET /partial HTTP/1.1"]
    );
}

#[test]
fn tracker_rejects_an_abandoned_request_and_serves_the_next_peer() {
    let tracker = Tracker::new();
    let mut abandoned = tracker_peer(&tracker);
    abandoned.write_all(b"GET /abandoned HTTP/1.1\r\n").unwrap();
    drop(abandoned);
    wait(|| {
        tracker
            .rejected
            .lock()
            .unwrap()
            .contains(&std::io::ErrorKind::UnexpectedEof)
    });
    assert!(tracker.events.lock().unwrap().is_empty());
    let mut healthy = tracker_peer(&tracker);
    healthy.write_all(b"GET /healthy HTTP/1.1\r\n\r\n").unwrap();
    tracker_reply(&mut healthy);
    assert_eq!(*tracker.events.lock().unwrap(), ["GET /healthy HTTP/1.1"]);
}

#[test]
fn tracker_bounds_incomplete_headers_and_keeps_serving_after_the_deadline() {
    let tracker = Tracker::with_deadline(Duration::from_millis(250));
    let mut stalled = tracker_peer(&tracker);
    stalled.write_all(b"GET /stalled HTTP/1.1\r\n").unwrap();
    wait(|| {
        tracker
            .rejected
            .lock()
            .unwrap()
            .contains(&std::io::ErrorKind::TimedOut)
    });
    let mut healthy = tracker_peer(&tracker);
    healthy.write_all(b"GET /healthy HTTP/1.1\r\n\r\n").unwrap();
    tracker_reply(&mut healthy);
    assert_eq!(*tracker.events.lock().unwrap(), ["GET /healthy HTTP/1.1"]);
}

#[test]
fn tracker_rejects_oversized_headers_without_recording_an_announcement() {
    let tracker = Tracker::new();
    let mut oversized = tracker_peer(&tracker);
    oversized.write_all(&vec![b'x'; 16_385]).unwrap();
    wait(|| {
        tracker
            .rejected
            .lock()
            .unwrap()
            .contains(&std::io::ErrorKind::InvalidData)
    });
    assert!(tracker.events.lock().unwrap().is_empty());
}

#[test]
fn tracker_shutdown_interrupts_a_pending_header() {
    let tracker = Tracker::with_deadline(Duration::from_secs(30));
    let mut stalled = tracker_peer(&tracker);
    stalled.write_all(b"GET /stalled HTTP/1.1\r\n").unwrap();
    wait(|| tracker.accepted.load(Ordering::Acquire) == 1);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        drop(tracker);
        done_tx.send(()).unwrap();
    });
    done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    worker.join().unwrap();
}

#[test]
fn a_cross_seed_and_its_source_are_shown_together_with_their_roles() {
    let scratch = scratch();
    let bytes = fixture_bytes(BLOCK * 2 + 9);
    let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
    let target = Torrent::single(&scratch.0, "target.bin", bytes);
    let other = Torrent::single(&scratch.0, "other.bin", fixture_bytes(BLOCK + 3));
    let mut settings = configuration();
    let Value::Object(downloads) = settings.get_mut("downloads").unwrap() else {
        panic!("downloads must be an object");
    };
    downloads.insert("seed".into(), true.into());
    let cfg = config::from_json(&settings, &scratch.0).unwrap();
    fs::create_dir_all(&cfg.downloads.state_dir).unwrap();
    for torrent in [&source, &other] {
        for (path, bytes) in &torrent.files {
            let destination = cfg.downloads.data_dir.join(&torrent.id).join(path);
            fs::create_dir_all(destination.parent().unwrap()).unwrap();
            fs::write(destination, bytes).unwrap();
        }
        let state = cfg
            .downloads
            .state_dir
            .join(format!("{}.torrent", torrent.id));
        fs::write(state, fs::read(&torrent.path).unwrap()).unwrap();
        mynou::torrent::index_handmade_transfer(&cfg.downloads, &torrent.id).unwrap();
    }
    let engine = Engine::open(cfg).unwrap();
    for torrent in [&source, &other] {
        wait(|| engine.transfer(&torrent.id).unwrap().get("ready") == Some(&Value::Bool(true)));
    }
    let api = Api::bind(engine.clone()).unwrap();
    let origin = format!("http://{}", api.address().unwrap());
    let _server = ApiGuard {
        engine: engine.clone(),
        worker: Some(thread::spawn(move || api.run())),
    };
    let http = HttpClient::new()
        .without_proxy()
        .with_timeout(Duration::from_secs(5));
    let headers = vec![
        ("Authorization".into(), format!("Bearer {TOKEN}")),
        ("Content-Type".into(), "application/json".into()),
    ];
    let get = |route: &str| {
        let url = format!("{origin}{route}");
        let response = http.request("GET", &url, &headers, b"").unwrap();
        let body = std::str::from_utf8(&response.body).unwrap();
        assert_eq!(response.status, 200, "{route}: {body}");
        json::parse(body).unwrap()
    };
    let mut body = Value::object();
    body.insert(
        "metadata_hex",
        fs::read(&target.path)
            .unwrap()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
    );
    let route = format!("{origin}/api/transfers/{}/cross-seed", source.id);
    let body = json::stringify(&body);
    let output = http
        .request("POST", &route, &headers, body.as_bytes())
        .unwrap();
    assert_eq!(
        output.status,
        200,
        "{}",
        String::from_utf8_lossy(&output.body)
    );
    wait(|| engine.transfer(&target.id).unwrap().get("ready") == Some(&Value::Bool(true)));

    let rows = get("/api/transfers/rows");
    let row = |id: &str| {
        rows.get("rows")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
            .unwrap()
            .clone()
    };
    let count = |row: &Value| row.get("shared_count").and_then(Value::as_u64);
    let group = |row: &Value| row.get("shared_group").cloned();
    assert_eq!(count(&row(&source.id)), Some(1));
    assert_eq!(count(&row(&target.id)), Some(1));
    assert_eq!(group(&row(&source.id)), group(&row(&target.id)));
    assert_eq!(count(&row(&other.id)), Some(0));
    assert_eq!(group(&row(&other.id)), Some(Value::Null));

    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    for (one, its_role, another, other_role) in [
        (&source, "original", &target, "cross_seed"),
        (&target, "cross_seed", &source, "original"),
    ] {
        let detail = get(&format!("/api/transfers/{}", one.id));
        assert_eq!(text(&detail, "shared_role").as_deref(), Some(its_role));
        let shared = detail.get("shared_with").and_then(Value::as_array).unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(text(&shared[0], "id"), Some(another.id.clone()));
        assert_eq!(text(&shared[0], "role").as_deref(), Some(other_role));
        assert_eq!(shared[0].get("tracker_host"), Some(&Value::Null));
        let name = another.files[0].0.to_str().map(str::to_owned);
        assert_eq!(text(&shared[0], "name"), name);
    }
    let detail = get(&format!("/api/transfers/{}", other.id));
    assert_eq!(detail.get("shared_role"), Some(&Value::Null));
    let shared = detail.get("shared_with").and_then(Value::as_array).unwrap();
    assert!(shared.is_empty());
}

#[test]
fn mapped_cross_file_padding_reuse_uploads_and_survives_restart_without_media_writes() {
    let scratch = scratch();
    let first = fixture_bytes(11_000);
    let second = fixture_bytes(5_001);
    let source = Torrent::multiple_with_padding(
        &scratch.0,
        "Source",
        vec![
            (PathBuf::from("a.bin"), first.clone(), false),
            (PathBuf::from("pad"), vec![0; 1000], true),
            (PathBuf::from("b.bin"), second.clone(), false),
            (PathBuf::from("empty.bin"), Vec::new(), false),
        ],
    );
    let candidate = Torrent::multiple_with_padding(
        &scratch.0,
        "Renamed",
        vec![
            (PathBuf::from("new-b.bin"), second, false),
            (PathBuf::from("pad"), vec![0; 1024], true),
            (PathBuf::from("new-a.bin"), first, false),
            (PathBuf::from("zero.bin"), Vec::new(), false),
        ],
    );
    let tracker = Tracker::new();
    let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
    seed.client.pause(&source.id).unwrap();
    let cfg = client_config(&seed.root, true);
    let before: Vec<_> = seed
        .client
        .check(&source.id)
        .unwrap()
        .files
        .iter()
        .map(|path| {
            (
                fs::read(path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let query = CrossSeedRequest {
        metadata: tracker.attach(&candidate),
        mapping: Some(vec![Some(2), Some(0), Some(3)]),
        missing_limit: 0,
    };
    assert!(
        seed.client
            .cross_seed(&source.id, &request(&candidate, None))
            .is_err()
    );
    let status = seed.client.cross_seed(&source.id, &query).unwrap();
    assert_eq!(status.id, candidate.id);
    let complete = ready(&seed.client, &candidate.id);
    assert!(complete.available_files.is_empty());
    assert_eq!(
        seed.client
            .transfer(&candidate.id)
            .unwrap()
            .get("seed_only"),
        Some(&Value::Bool(true))
    );
    assert!(!cfg.data_dir.join(&candidate.id).exists());
    assert!(
        !cfg.state_dir
            .join(format!("{}.torrent", candidate.id))
            .exists()
    );
    assert!(
        !cfg.state_dir
            .join(format!("{}.source", candidate.id))
            .exists()
    );
    wait(|| !tracker.events.lock().unwrap().is_empty());
    assert!(
        tracker
            .events
            .lock()
            .unwrap()
            .iter()
            .all(|event| event.contains("left=0"))
    );
    let leecher = Client::open(client_config(&scratch.0.join("receiver"), false)).unwrap();
    leecher
        .ensure(&candidate.magnet(seed.client.listen_port()))
        .unwrap();
    candidate.assert_files(&ready(&leecher, &candidate.id));
    assert_eq!(seed.client.transfer_stats(&candidate.id).unwrap().0, 0);
    assert!(seed.client.transfer_stats(&candidate.id).unwrap().1 > 0);
    assert!(seed.client.controls(&source.id).unwrap().user_paused);
    for (path, (bytes, modified)) in seed
        .client
        .check(&source.id)
        .unwrap()
        .files
        .iter()
        .zip(&before)
    {
        assert_eq!(&fs::read(path).unwrap(), bytes);
        assert_eq!(&fs::metadata(path).unwrap().modified().unwrap(), modified);
    }
    seed.client.pause(&candidate.id).unwrap();
    drop(leecher);
    drop(seed);
    let seed = Client::open(cfg.clone()).unwrap();
    assert!(!seed.check(&candidate.id).unwrap().ready);
    assert!(seed.controls(&candidate.id).unwrap().user_paused);
    let resumed = seed.resume(&candidate.id).unwrap();
    assert!(!resumed.ready);
    ready(&seed, &candidate.id);
    assert!(!cfg.data_dir.join(&candidate.id).exists());
    assert!(seed.ensure(candidate.path.to_str().unwrap()).is_err());
    assert!(seed.require_all(&candidate.id).is_err());
    assert!(
        seed.require_files(&candidate.id, &["Renamed/new-b.bin".into()])
            .is_err()
    );
    assert!(
        seed.require_bound_files(&candidate.id, &["Renamed/new-b.bin".into()], &candidate.id)
            .is_err()
    );
    assert!(
        seed.select_files(&candidate.id, &SelectionUpdate::All)
            .is_err()
    );
    assert!(seed.cross_seed(&source.id, &query).is_err());
    assert_eq!(seed.transfer_stats(&candidate.id).unwrap().0, 0);
}

#[test]
fn partial_match_never_announces_or_acquires_and_resume_reverifies() {
    let scratch = scratch();
    let bytes = fixture_bytes(BLOCK * 16 + 37);
    let source = Torrent::single(&scratch.0, "original.bin", bytes.clone());
    let good = Torrent::single(&scratch.0, "candidate.bin", bytes.clone());
    let mut wrong = bytes.clone();
    wrong[BLOCK * 15] ^= 1;
    let bad = Torrent::single(&scratch.0, "mismatch.bin", wrong);
    let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
    let cfg = client_config(&seed.root, true);
    let tracker = Tracker::new();
    let bad_request = CrossSeedRequest {
        metadata: tracker.attach(&bad),
        mapping: None,
        missing_limit: 0,
    };
    seed.client.cross_seed(&source.id, &bad_request).unwrap();
    failed(&seed.client, &bad.id);
    assert!(tracker.events.lock().unwrap().is_empty());
    assert!(!cfg.data_dir.join(&bad.id).exists());
    assert!(seed.client.check(&bad.id).unwrap_err().contains("mismatch"));
    seed.client.resume(&bad.id).unwrap();
    failed(&seed.client, &bad.id);
    assert!(tracker.events.lock().unwrap().is_empty());
    let path = &seed.client.check(&source.id).unwrap().files[0];
    let mut altered = bytes.clone();
    altered[BLOCK] ^= 1;
    fs::write(path, &altered).unwrap();
    seed.client
        .cross_seed(&source.id, &request(&good, None))
        .unwrap();
    failed(&seed.client, &good.id);
    assert_eq!(fs::read(path).unwrap(), altered);
    fs::write(path, &bytes).unwrap();
    seed.client.resume(&good.id).unwrap();
    ready(&seed.client, &good.id);
    assert_eq!(seed.client.transfer_stats(&good.id).unwrap().0, 0);
    assert!(!cfg.data_dir.join(&good.id).exists());
}

#[test]
#[cfg(unix)]
fn unsafe_or_truncated_sources_fail_without_repairing_or_linking() {
    use std::os::unix::fs::symlink;
    for attack in [
        "file-link",
        "directory-link",
        "hardlink",
        "truncated",
        "missing",
    ] {
        let scratch = scratch();
        let data = fixture_bytes(BLOCK + 17);
        let source = Torrent::single(&scratch.0, "original.bin", data.clone());
        let target = Torrent::single(&scratch.0, "target.bin", data);
        let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
        let cfg = client_config(&seed.root, true);
        let path = seed.client.check(&source.id).unwrap().files[0].clone();
        let elsewhere = scratch.0.join("external");
        match attack {
            "file-link" => {
                fs::rename(&path, &elsewhere).unwrap();
                symlink(&elsewhere, &path).unwrap();
            }
            "directory-link" => {
                let base = cfg.data_dir.join(&source.id);
                fs::rename(&base, &elsewhere).unwrap();
                symlink(&elsewhere, &base).unwrap();
            }
            "hardlink" => fs::hard_link(&path, &elsewhere).unwrap(),
            "truncated" => fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(1)
                .unwrap(),
            "missing" => fs::remove_file(&path).unwrap(),
            _ => unreachable!(),
        }
        seed.client
            .cross_seed(&source.id, &request(&target, None))
            .unwrap();
        failed(&seed.client, &target.id);
        assert!(!cfg.data_dir.join(&target.id).exists());
        if attack == "truncated" {
            assert_eq!(fs::metadata(&path).unwrap().len(), 1);
        }
        if attack == "missing" {
            assert!(!path.exists());
        }
    }
}

#[test]
fn corrupt_or_conflicting_seed_state_refuses_point_hydration_before_any_download() {
    for corruption in [
        "damaged",
        "ordinary-metadata",
        "ordinary-source",
        "missing-source",
        "wrong-id",
        "missing-control",
    ] {
        let scratch = scratch();
        let bytes = fixture_bytes(BLOCK + 1);
        let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
        let target = Torrent::single(&scratch.0, "target.bin", bytes);
        let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
        let cfg = client_config(&seed.root, true);
        seed.client
            .cross_seed(&source.id, &request(&target, None))
            .unwrap();
        ready(&seed.client, &target.id);
        seed.client.pause(&target.id).unwrap();
        drop(seed);
        let primary = cfg.state_dir.join(format!("{}.seed", target.id));
        match corruption {
            "damaged" => fs::write(&primary, b"not a seed record").unwrap(),
            "ordinary-metadata" => fs::write(
                cfg.state_dir.join(format!("{}.torrent", target.id)),
                fs::read(&target.path).unwrap(),
            )
            .unwrap(),
            "ordinary-source" => fs::write(
                cfg.state_dir.join(format!("{}.source", target.id)),
                format!("magnet:?xt=urn:btih:{}", target.id),
            )
            .unwrap(),
            "missing-source" => {
                fs::remove_file(cfg.state_dir.join(format!("{}.torrent", source.id))).unwrap();
                fs::remove_file(cfg.state_dir.join(format!("{}.source", source.id))).unwrap();
            }
            "wrong-id" => {
                fs::rename(
                    &primary,
                    cfg.state_dir.join(format!("{}.seed", "f".repeat(40))),
                )
                .unwrap();
            }
            "missing-control" => {
                fs::remove_file(cfg.state_dir.join(format!("{}.control", target.id))).unwrap()
            }
            _ => unreachable!(),
        }
        let reopened =
            Client::open(cfg.clone()).expect("cold indexed startup does not enumerate every seed");
        assert!(reopened.check(&target.id).is_err(), "{corruption}");
        assert!(!cfg.data_dir.join(&target.id).exists());
        for (path, expected) in &source.files {
            assert_eq!(
                fs::read(cfg.data_dir.join(&source.id).join(path)).unwrap(),
                *expected
            );
        }
    }
}

fn message(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    loop {
        let mut size = [0; 4];
        stream.read_exact(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        if size == 0 {
            continue;
        }
        assert!(size < 65_536);
        let mut data = vec![0; size];
        stream.read_exact(&mut data)?;
        return Ok(data);
    }
}
fn peer(client: &Client, id: &str, extensions: bool) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", client.listen_port())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut handshake = [0; 68];
    handshake[0] = 19;
    handshake[1..20].copy_from_slice(b"BitTorrent protocol");
    if extensions {
        handshake[25] = 0x10;
    }
    for index in 0..20 {
        handshake[28 + index] = u8::from_str_radix(&id[2 * index..2 * index + 2], 16).unwrap();
    }
    handshake[48..].fill(b'X');
    stream.write_all(&handshake).unwrap();
    stream.read_exact(&mut handshake).unwrap();
    if extensions {
        let extended = message(&mut stream).unwrap();
        assert_eq!(&extended[..2], &[20, 0]);
        let bencode::Value::Dict(fields) = bencode::parse(&extended[2..]).unwrap() else {
            panic!("handshake");
        };
        let bencode::Value::Dict(methods) = fields.get(b"m".as_slice()).unwrap() else {
            panic!("methods");
        };
        assert!(!methods.contains_key(b"ut_pex".as_slice()));
    }
    assert_eq!(message(&mut stream).unwrap()[0], 5);
    stream.write_all(&[0, 0, 0, 1, 2]).unwrap();
    assert_eq!(message(&mut stream).unwrap(), [1]);
    stream
}
fn block(stream: &mut TcpStream, index: u32) -> std::io::Result<Vec<u8>> {
    let mut request = vec![0, 0, 0, 13, 6];
    request.extend_from_slice(&index.to_be_bytes());
    request.extend_from_slice(&0_u32.to_be_bytes());
    request.extend_from_slice(&(BLOCK as u32).to_be_bytes());
    stream.write_all(&request)?;
    message(stream)
}

#[test]
fn private_seed_upload_change_revokes_all_peers_and_requires_new_proof() {
    let scratch = scratch();
    let bytes = fixture_bytes(BLOCK * 2 + 17);
    let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
    let target = Torrent::single(&scratch.0, "private-target.bin", bytes.clone());
    let mut cfg = client_config(&scratch.0.join("seed"), true);
    cfg.pex = true;
    for (path, bytes) in &source.files {
        let destination = cfg.data_dir.join(&source.id).join(path);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(destination, bytes).unwrap();
    }
    let seed = Seeder {
        client: Client::open(cfg).unwrap(),
        root: scratch.0.join("seed"),
    };
    seed.client.ensure(source.path.to_str().unwrap()).unwrap();
    ready(&seed.client, &source.id);
    seed.client
        .cross_seed(&source.id, &request(&target, None))
        .unwrap();
    ready(&seed.client, &target.id);
    let mut first = peer(&seed.client, &target.id, true);
    let valid = block(&mut first, 0).unwrap();
    assert_eq!(valid[0], 7);
    assert_eq!(&valid[9..], &bytes[..BLOCK]);
    let mut second = peer(&seed.client, &target.id, false);
    let path = &seed.client.check(&source.id).unwrap().files[0];
    let mut corrupt = bytes.clone();
    corrupt[BLOCK + 1] ^= 1;
    fs::write(path, &corrupt).unwrap();
    assert!(block(&mut second, 1).is_err());
    failed(&seed.client, &target.id);
    assert!(block(&mut first, 0).is_err());
    let resumed = seed.client.resume(&target.id).unwrap();
    assert!(!resumed.ready);
    failed(&seed.client, &target.id);
    fs::write(path, &bytes).unwrap();
    seed.client.resume(&target.id).unwrap();
    ready(&seed.client, &target.id);
    assert_eq!(seed.client.transfer_stats(&target.id).unwrap().0, 0);
}

#[test]
fn raising_a_seed_limit_requires_a_new_proof_before_advertising_changed_files() {
    let scratch = scratch();
    let bytes = fixture_bytes(BLOCK + 17);
    let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
    let target = Torrent::single(&scratch.0, "limited-target.bin", bytes.clone());
    let tracker = Tracker::new();
    let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
    seed.client
        .cross_seed(
            &source.id,
            &CrossSeedRequest {
                metadata: tracker.attach(&target),
                mapping: None,
                missing_limit: 0,
            },
        )
        .unwrap();
    ready(&seed.client, &target.id);
    seed.client
        .set_policy(
            &target.id,
            Some(mynou::torrent::TransferPolicy {
                seed_time_secs: Some(1),
                ..Default::default()
            }),
        )
        .unwrap();
    wait(|| {
        seed.client
            .transfer(&target.id)
            .unwrap()
            .get("seed_limited")
            == Some(&Value::Bool(true))
    });
    let path = seed.client.check(&source.id).unwrap().files[0].clone();
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 1;
    fs::write(&path, &corrupt).unwrap();
    let before = tracker
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| !event.contains("event=stopped"))
        .count();
    seed.client.set_policy(&target.id, None).unwrap();
    failed(&seed.client, &target.id);
    let after = tracker
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| !event.contains("event=stopped"))
        .count();
    assert_eq!(after, before);
    assert_eq!(fs::read(&path).unwrap(), corrupt);
    fs::write(&path, &bytes).unwrap();
    seed.client.resume(&target.id).unwrap();
    ready(&seed.client, &target.id);
}

#[test]
fn cached_seed_piece_cannot_hide_missing_or_modified_source_files() {
    for change in ["missing", "modified", "hardlink"] {
        let scratch = scratch();
        let bytes = fixture_bytes(BLOCK);
        let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
        let target = Torrent::single(&scratch.0, "cached-target.bin", bytes.clone());
        let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
        seed.client
            .cross_seed(&source.id, &request(&target, None))
            .unwrap();
        ready(&seed.client, &target.id);
        let mut connection = peer(&seed.client, &target.id, false);
        let piece = block(&mut connection, 0).unwrap();
        assert_eq!(&piece[9..], &bytes);
        let path = seed.client.check(&source.id).unwrap().files[0].clone();
        match change {
            "missing" => fs::remove_file(&path).unwrap(),
            "modified" => {
                let mut changed = bytes.clone();
                changed[0] ^= 1;
                fs::write(&path, changed).unwrap();
            }
            "hardlink" => fs::hard_link(&path, scratch.0.join("extra-link.bin")).unwrap(),
            _ => unreachable!(),
        }
        assert!(block(&mut connection, 0).is_err(), "{change}");
        failed(&seed.client, &target.id);
    }
}

#[test]
fn api_authorization_and_cli_register_only_the_selected_readonly_seed() {
    let scratch = scratch();
    let bytes = fixture_bytes(BLOCK + 17);
    let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
    let target = Torrent::single(&scratch.0, "target.bin", bytes);
    let mut settings = configuration();
    let Value::Object(downloads) = settings.get_mut("downloads").unwrap() else {
        panic!("downloads must be an object");
    };
    downloads.insert("seed".into(), true.into());
    let cfg = config::from_json(&settings, &scratch.0).unwrap();
    fs::create_dir_all(&cfg.downloads.state_dir).unwrap();
    for (path, bytes) in &source.files {
        let destination = cfg.downloads.data_dir.join(&source.id).join(path);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(destination, bytes).unwrap();
    }
    fs::write(
        cfg.downloads
            .state_dir
            .join(format!("{}.torrent", source.id)),
        fs::read(&source.path).unwrap(),
    )
    .unwrap();
    mynou::torrent::index_handmade_transfer(&cfg.downloads, &source.id).unwrap();
    let engine = Engine::open(cfg.clone()).unwrap();
    wait(|| engine.transfer(&source.id).unwrap().get("ready") == Some(&Value::Bool(true)));
    let api = Api::bind(engine.clone()).unwrap();
    let origin = format!("http://{}", api.address().unwrap());
    let _server = ApiGuard {
        engine: engine.clone(),
        worker: Some(thread::spawn(move || api.run())),
    };
    let mut body = Value::object();
    body.insert(
        "metadata_hex",
        fs::read(&target.path)
            .unwrap()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
    );
    let route = format!("{origin}/api/transfers/{}/cross-seed", source.id);
    let http = HttpClient::new()
        .without_proxy()
        .with_timeout(Duration::from_secs(5));
    let valid = json::stringify(&body);
    body.insert("unknown", true);
    let headers = vec![
        ("Authorization".into(), format!("Bearer {TOKEN}")),
        ("Content-Type".into(), "application/json".into()),
    ];
    assert_eq!(
        http.request("POST", &route, &headers, json::stringify(&body).as_bytes())
            .unwrap()
            .status,
        400
    );
    assert_eq!(engine.transfers().unwrap().as_array().unwrap().len(), 1);
    let output = http
        .request("POST", &route, &headers, valid.as_bytes())
        .unwrap();
    assert!(
        (200..300).contains(&output.status),
        "{}",
        String::from_utf8_lossy(&output.body)
    );
    let snapshot = json::parse(std::str::from_utf8(&output.body).unwrap()).unwrap();
    assert_eq!(
        snapshot.get("id").unwrap().as_str(),
        Some(target.id.as_str())
    );
    assert_eq!(snapshot.get("seed_only"), Some(&Value::Bool(true)));
    wait(|| engine.transfer(&target.id).unwrap().get("ready") == Some(&Value::Bool(true)));
    assert!(!cfg.downloads.data_dir.join(&target.id).exists());
}

#[test]
fn malformed_mapping_metadata_and_disabled_optin_have_no_queue_side_effects() {
    for value in [
        r#"{}"#,
        r#"{"metadata_hex":"x0"}"#,
        r#"{"metadata_hex":"00","mapping":[1.5]}"#,
        r#"{"metadata_hex":"00","mapping":[-1]}"#,
        r#"{"metadata_hex":"00","mapping":null}"#,
    ] {
        assert!(CrossSeedRequest::from_json(&json::parse(value).unwrap()).is_err());
    }
    let scratch = scratch();
    let source = Torrent::single(&scratch.0, "source.bin", fixture_bytes(BLOCK));
    let target = Torrent::single(&scratch.0, "target.bin", fixture_bytes(BLOCK));
    let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
    for hybrid in [false, true] {
        use bencode::Value as B;
        use std::collections::BTreeMap;
        let bytes = fixture_bytes(BLOCK);
        let leaf = B::Dict(BTreeMap::from([
            (b"length".to_vec(), B::Int(BLOCK as i64)),
            (
                b"pieces root".to_vec(),
                B::Bytes(mynou::crypto::sha256(&bytes).to_vec()),
            ),
        ]));
        let tree = B::Dict(BTreeMap::from([(
            b"file.bin".to_vec(),
            B::Dict(BTreeMap::from([(Vec::new(), leaf)])),
        )]));
        let mut info = BTreeMap::from([
            (b"name".to_vec(), B::Bytes(b"Pack".to_vec())),
            (b"piece length".to_vec(), B::Int(BLOCK as i64)),
            (b"meta version".to_vec(), B::Int(2)),
            (b"file tree".to_vec(), tree),
        ]);
        if hybrid {
            info.insert(
                b"files".to_vec(),
                B::List(vec![B::Dict(BTreeMap::from([
                    (b"length".to_vec(), B::Int(BLOCK as i64)),
                    (
                        b"path".to_vec(),
                        B::List(vec![B::Bytes(b"file.bin".to_vec())]),
                    ),
                ]))]),
            );
            info.insert(
                b"pieces".to_vec(),
                B::Bytes(mynou::crypto::sha1(&bytes).to_vec()),
            );
        }
        let metadata = bencode::encode(&B::Dict(BTreeMap::from([(
            b"info".to_vec(),
            B::Dict(info),
        )])));
        let error = seed
            .client
            .cross_seed(
                &source.id,
                &CrossSeedRequest {
                    metadata,
                    mapping: None,
                    missing_limit: 0,
                },
            )
            .unwrap_err();
        assert!(error.contains("v1 torrents only"), "{error}");
    }
    for mapping in [vec![], vec![1], vec![0, 0]] {
        assert!(
            seed.client
                .cross_seed(&source.id, &request(&target, Some(mapping)))
                .is_err()
        );
    }
    assert!(
        seed.client
            .cross_seed(
                &source.id,
                &CrossSeedRequest {
                    metadata: vec![0; 262145],
                    mapping: None,
                    missing_limit: 0,
                }
            )
            .is_err()
    );
    let disabled = Client::open(client_config(&scratch.0.join("disabled"), false)).unwrap();
    assert!(
        disabled
            .cross_seed(&source.id, &request(&target, None))
            .is_err()
    );
    assert!(disabled.transfers().unwrap().as_array().unwrap().is_empty());
    assert_eq!(
        seed.client.transfers().unwrap().as_array().unwrap().len(),
        1
    );
}

#[test]
fn case_aliases_of_primary_state_names_refuse_registration_without_replacement() {
    for suffix in ["TORRENT", "SOURCE", "SEED"] {
        let scratch = scratch();
        let bytes = fixture_bytes(BLOCK);
        let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
        let target = Torrent::single(&scratch.0, "target.bin", bytes);
        let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
        let cfg = client_config(&seed.root, true);
        let existing = cfg
            .state_dir
            .join(format!("{}.{}", target.id.to_ascii_uppercase(), suffix));
        fs::write(&existing, b"existing primary must remain unchanged").unwrap();
        assert!(
            seed.client
                .cross_seed(&source.id, &request(&target, None))
                .is_err()
        );
        assert_eq!(
            fs::read(existing).unwrap(),
            b"existing primary must remain unchanged"
        );
        assert_eq!(
            seed.client.transfers().unwrap().as_array().unwrap().len(),
            1
        );
        assert!(!cfg.data_dir.join(&target.id).exists());
    }
}

#[test]
#[cfg(unix)]
fn a_seed_state_directory_retargeted_to_a_link_refuses_restart() {
    use std::os::unix::fs::symlink;
    let scratch = scratch();
    let bytes = fixture_bytes(BLOCK);
    let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
    let target = Torrent::single(&scratch.0, "target.bin", bytes);
    let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
    let cfg = client_config(&seed.root, true);
    seed.client
        .cross_seed(&source.id, &request(&target, None))
        .unwrap();
    ready(&seed.client, &target.id);
    seed.client.pause(&target.id).unwrap();
    drop(seed);
    let moved = scratch.0.join("moved-state");
    fs::rename(&cfg.state_dir, &moved).unwrap();
    let ancestor = cfg.state_dir.parent().unwrap();
    let moved_parent = scratch.0.join("moved-parent");
    fs::rename(ancestor, &moved_parent).unwrap();
    // Retarget an ancestor rather than the final directory; ordinary root checks
    // already reject a final-component link, while the seed binding must reject both.
    symlink(&moved_parent, ancestor).unwrap();
    fs::rename(&moved, cfg.state_dir.clone()).unwrap();
    assert!(Client::open(cfg).is_err());
}

/// A loopback HTTP tracker answering the n-th announce with `reply(n)`, and
/// recording when each request line arrived.
struct ScriptedTracker {
    url: String,
    requests: Arc<Mutex<Vec<(Instant, String)>>>,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl ScriptedTracker {
    fn new(reply: impl Fn(usize) -> Vec<u8> + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/announce", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (record, stop) = (requests.clone(), stopped.clone());
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(3));
                        continue;
                    }
                    Err(error) => panic!("scripted tracker accept: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") && head.len() < 16_384 {
                    let mut byte = [0];
                    if stream.read_exact(&mut byte).is_err() {
                        break;
                    }
                    head.push(byte[0]);
                }
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let body = {
                    let mut requests = record.lock().unwrap();
                    requests.push((Instant::now(), line));
                    reply(requests.len())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .and_then(|()| stream.write_all(&body));
            }
        });
        Self {
            url,
            requests,
            stopped,
            worker: Some(worker),
        }
    }
    /// Every announce is answered with this peer.
    fn with_peer(port: u16) -> Self {
        Self::new(move |_| {
            let mut body = b"d8:intervali30e5:peers6:".to_vec();
            body.extend_from_slice(&[127, 0, 0, 1]);
            body.extend_from_slice(&port.to_be_bytes());
            body.push(b'e');
            body
        })
    }
    fn attach(&self, torrent: &Torrent) -> Vec<u8> {
        let bencode::Value::Dict(mut fields) =
            bencode::parse(&fs::read(&torrent.path).unwrap()).unwrap()
        else {
            panic!("torrent");
        };
        fields.insert(
            b"announce".to_vec(),
            bencode::Value::Bytes(self.url.as_bytes().to_vec()),
        );
        bencode::encode(&bencode::Value::Dict(fields))
    }
    fn lines(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().map(|(_, line)| line.clone()).collect()
    }
}
impl Drop for ScriptedTracker {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

/// A film whose source has only the video, and a candidate that adds an
/// `.nfo` and a sample: the video's last piece also holds the `.nfo`'s start.
struct Extras {
    scratch: Scratch,
    video: Vec<u8>,
    source: Torrent,
    candidate: Torrent,
    extras: usize,
}
fn extras() -> Extras {
    let scratch = scratch();
    let video = fixture_bytes(3 * BLOCK + 100);
    let nfo: Vec<u8> = (0..BLOCK + 500).map(|i| (i % 7) as u8 + b'a').collect();
    let sample: Vec<u8> = (0..2_000).map(|i| (i % 13) as u8 + b'A').collect();
    let source = Torrent::multiple(
        &scratch.0,
        "Movie.2020.1080p.WEB-GRP",
        vec![(PathBuf::from("Movie.2020.1080p.WEB-GRP.mkv"), video.clone())],
    );
    let candidate = Torrent::multiple(
        &scratch.0,
        "Movie.2020.1080p.WEB-OTHER",
        vec![
            (PathBuf::from("Movie.2020.1080p.WEB-GRP.mkv"), video.clone()),
            (PathBuf::from("Movie.2020.1080p.WEB-GRP.nfo"), nfo.clone()),
            (PathBuf::from("Sample/movie-sample.mkv"), sample.clone()),
        ],
    );
    Extras {
        scratch,
        video,
        source,
        candidate,
        extras: nfo.len() + sample.len(),
    }
}

#[test]
fn a_candidate_missing_small_extras_downloads_only_them_and_reuses_the_video() {
    let f = extras();
    // Another client seeds the whole candidate; the tracker names it.
    let swarm = Seeder::open(&f.scratch.0.join("swarm"), &[&f.candidate]);
    let tracker = ScriptedTracker::with_peer(swarm.client.listen_port());
    let seed = Seeder::open(&f.scratch.0.join("seed"), &[&f.source]);
    let cfg = client_config(&seed.root, true);
    let video_path = cfg.data_dir.join(&f.source.id).join(&f.source.files[0].0);
    let modified = fs::metadata(&video_path).unwrap().modified().unwrap();
    let query = |missing_limit: u64, mapping: Vec<Option<usize>>| CrossSeedRequest {
        metadata: tracker.attach(&f.candidate),
        mapping: Some(mapping),
        missing_limit,
    };
    // Refused before anything is written: video left to download, or extras
    // above the bound.
    for (limit, mapping) in [
        (u64::MAX, vec![None, None, None]),
        (f.extras as u64 - 1, vec![Some(0), None, None]),
    ] {
        assert!(
            seed.client
                .cross_seed(&f.source.id, &query(limit, mapping))
                .is_err()
        );
    }
    assert!(seed.client.check(&f.candidate.id).is_err());
    assert!(!cfg.data_dir.join(&f.candidate.id).exists());

    seed.client
        .cross_seed(
            &f.source.id,
            &query(f.extras as u64, vec![Some(0), None, None]),
        )
        .unwrap();
    let status = ready(&seed.client, &f.candidate.id);
    assert!(status.available_files.is_empty());
    let transfer = seed.client.transfer(&f.candidate.id).unwrap();
    assert_eq!(transfer.get("seed_only"), Some(&Value::Bool(true)));
    // Exactly the extras came from the swarm: no byte of the video, not even
    // the part of the piece it shares with the `.nfo`.
    assert_eq!(
        seed.client.transfer_stats(&f.candidate.id).unwrap().0,
        f.extras as u64
    );
    let own = cfg.data_dir.join(&f.candidate.id);
    for (path, bytes) in &f.candidate.files[1..] {
        assert_eq!(&fs::read(own.join(path)).unwrap(), bytes);
    }
    assert!(!own.join(&f.candidate.files[0].0).exists());
    assert_eq!(fs::read(&video_path).unwrap(), f.video);
    assert_eq!(
        fs::metadata(&video_path).unwrap().modified().unwrap(),
        modified
    );
    // The tracker heard of the missing bytes, then of the completion.
    let lines = tracker.lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&format!("left={}", f.candidate.total - 3 * BLOCK))),
        "{lines:?}"
    );
    wait(|| {
        tracker
            .lines()
            .iter()
            .any(|line| line.contains("event=completed"))
    });

    // It seeds from both folders.
    let leecher = Client::open(client_config(&f.scratch.0.join("leecher"), false)).unwrap();
    leecher
        .ensure(&f.candidate.magnet(seed.client.listen_port()))
        .unwrap();
    f.candidate.assert_files(&ready(&leecher, &f.candidate.id));
    drop(leecher);

    // After a restart, with the swarm gone, its own files are verified again
    // and nothing is downloaded.
    seed.client.pause(&f.candidate.id).unwrap();
    drop(swarm);
    drop(seed);
    let seed = Client::open(cfg.clone()).unwrap();
    seed.resume(&f.candidate.id).unwrap();
    ready(&seed, &f.candidate.id);
    // Removing it deletes only its extras.
    seed.remove(&f.candidate.id, false).unwrap();
    wait(|| seed.check(&f.candidate.id).is_err());
    wait(|| !own.exists());
    assert_eq!(fs::read(&video_path).unwrap(), f.video);
}

#[test]
fn a_reused_video_that_disagrees_with_the_candidate_is_never_downloaded() {
    let f = extras();
    let swarm = Seeder::open(&f.scratch.0.join("swarm"), &[&f.candidate]);
    let tracker = ScriptedTracker::with_peer(swarm.client.listen_port());
    // Same length, but the video's last byte differs: only the piece it
    // shares with the `.nfo` can tell.
    let mut video = f.video.clone();
    *video.last_mut().unwrap() ^= 1;
    let source = Torrent::multiple(
        &f.scratch.0,
        "Movie.2020.1080p.WEB-ALT",
        vec![(PathBuf::from("Movie.2020.1080p.WEB-ALT.mkv"), video)],
    );
    let seed = Seeder::open(&f.scratch.0.join("seed"), &[&source]);
    seed.client
        .cross_seed(
            &source.id,
            &CrossSeedRequest {
                metadata: tracker.attach(&f.candidate),
                mapping: Some(vec![Some(0), None, None]),
                missing_limit: f.extras as u64,
            },
        )
        .unwrap();
    wait(|| {
        seed.client.transfer(&f.candidate.id).unwrap().get("failed") == Some(&Value::Bool(true))
    });
    let transfer = seed.client.transfer(&f.candidate.id).unwrap();
    assert_eq!(transfer.get("ready"), Some(&Value::Bool(false)));
    // Each try asked only for the extras' bytes.
    let downloaded = seed.client.transfer_stats(&f.candidate.id).unwrap().0;
    assert!(downloaded <= 3 * f.extras as u64, "{downloaded}");
    let error = seed.client.check(&f.candidate.id).unwrap_err();
    assert!(error.contains("video is never downloaded"), "{error}");
}

#[test]
fn a_new_transfer_is_announced_again_quickly_while_its_tracker_does_not_know_it() {
    let scratch = scratch();
    let bytes = fixture_bytes(BLOCK + 9);
    let source = Torrent::single(&scratch.0, "source.bin", bytes.clone());
    let target = Torrent::single(&scratch.0, "fresh-target.bin", bytes);
    // A private tracker that registers the torrent only after a while.
    let tracker = ScriptedTracker::new(|n| {
        if n == 1 {
            b"d14:failure reason20:unregistered torrente".to_vec()
        } else {
            b"d8:intervali1800e5:peers0:e".to_vec()
        }
    });
    let seed = Seeder::open(&scratch.0.join("seed"), &[&source]);
    seed.client
        .cross_seed(
            &source.id,
            &CrossSeedRequest {
                metadata: tracker.attach(&target),
                mapping: None,
                missing_limit: 0,
            },
        )
        .unwrap();
    ready(&seed.client, &target.id);
    wait(|| tracker.requests.lock().unwrap().len() >= 2);
    let requests = tracker.requests.lock().unwrap().clone();
    let gap = requests[1].0 - requests[0].0;
    // Well before the usual 30 seconds after an error.
    assert!(
        gap >= Duration::from_secs(6) && gap < Duration::from_secs(12),
        "{gap:?}"
    );
    assert!(requests[1].1.contains("event=started"), "{requests:?}");
}
