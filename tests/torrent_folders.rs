//! Torrents added over files already on disk: checked where they are, seeded
//! while downloads are off, silent while paused, and never written into a
//! file that has other hard links.
use crate::transfer_support::{BLOCK, Scratch, client_config, configuration, ready, wait};
use mynou::bencode::{self, Value as Bencode};
use mynou::crypto::sha1;
use mynou::engine::Engine;
use mynou::json::{self, Value};
use mynou::net::HttpClient;
use mynou::server::Api;
use mynou::torrent::{
    Client, ClientMode, DownloadConfig, TransferPolicy, pause_persisted, transport,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// What a seed-only client says of a torrent with pieces it lacks.
const WAITING: &str = "Some pieces are missing; they download once downloads are on";
/// What a torrent added to seed only says of the pieces it lacks.
const SEED_ONLY: &str = "Some pieces are missing; this torrent only seeds, so they never download";

/// Deterministic synthetic bytes; each variant differs everywhere.
fn content(length: usize, variant: usize) -> Vec<u8> {
    (0..length)
        .map(|index| ((index * 131 + variant * 17) % 251) as u8)
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn flag(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

type Announces = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

/// A torrent of several files in a folder named after it.
struct Fixture {
    id: String,
    metadata: Vec<u8>,
    /// Each file's path, from the torrent's name, and its bytes.
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl Fixture {
    fn new(name: &str, files: &[(&str, Vec<u8>)], announce: Option<&str>) -> Self {
        Self::with_pieces(name, files, announce, BLOCK)
    }

    fn with_pieces(
        name: &str,
        files: &[(&str, Vec<u8>)],
        announce: Option<&str>,
        piece: usize,
    ) -> Self {
        let all: Vec<u8> = files
            .iter()
            .flat_map(|(_, bytes)| bytes.iter().copied())
            .collect();
        let list = files
            .iter()
            .map(|(path, bytes)| {
                Bencode::Dict(BTreeMap::from([
                    (b"length".to_vec(), Bencode::Int(bytes.len() as i64)),
                    (
                        b"path".to_vec(),
                        Bencode::List(
                            path.split('/')
                                .map(|part| Bencode::Bytes(part.as_bytes().to_vec()))
                                .collect(),
                        ),
                    ),
                ]))
            })
            .collect();
        let info = Bencode::Dict(BTreeMap::from([
            (b"files".to_vec(), Bencode::List(list)),
            (b"name".to_vec(), Bencode::Bytes(name.as_bytes().to_vec())),
            (b"piece length".to_vec(), Bencode::Int(piece as i64)),
            (
                b"pieces".to_vec(),
                Bencode::Bytes(all.chunks(piece).flat_map(sha1).collect()),
            ),
            (b"private".to_vec(), Bencode::Int(1)),
        ]));
        let id = hex(&sha1(&bencode::encode(&info)));
        let mut torrent = BTreeMap::from([(b"info".to_vec(), info)]);
        if let Some(url) = announce {
            torrent.insert(
                b"announce".to_vec(),
                Bencode::Bytes(url.as_bytes().to_vec()),
            );
        }
        Self {
            id,
            metadata: bencode::encode(&Bencode::Dict(torrent)),
            files: files
                .iter()
                .map(|(path, bytes)| (Path::new(name).join(path), bytes.clone()))
                .collect(),
        }
    }

    /// Writes the files under `folder`, as another client left them.
    fn place(&self, folder: &Path) {
        for (path, bytes) in &self.files {
            let path = folder.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
    }

    /// Writes the .torrent file to `path`.
    fn write(&self, path: &Path) {
        fs::write(path, &self.metadata).unwrap();
    }

    fn assert_in(&self, folder: &Path) {
        for (path, bytes) in &self.files {
            assert_eq!(fs::read(folder.join(path)).unwrap(), *bytes, "{path:?}");
        }
    }
}

/// A client that downloads, or only checks and seeds.
fn open(config: DownloadConfig, fetch: bool) -> Client {
    Client::open_with_mode(
        config,
        TransferPolicy::default(),
        Arc::new(|_: &str| -> mynou::Result<bool> { Ok(true) }),
        transport::direct(),
        ClientMode {
            fetch,
            ..ClientMode::default()
        },
    )
    .unwrap()
}

/// An HTTP tracker on the loopback: it records each announce and answers
/// with the peers it was given.
struct Tracker {
    url: String,
    announces: Announces,
    peers: Arc<Mutex<Vec<u16>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Tracker {
    fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/announce", listener.local_addr().unwrap());
        let announces = Announces::default();
        let peers = Arc::new(Mutex::new(Vec::<u16>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (announces, peers, stop) = (announces.clone(), peers.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(error) => panic!("accept: {error}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        continue;
                    }
                    let query = line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|path| path.split_once('?'))
                        .map_or("", |(_, query)| query)
                        .to_owned();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let fields: BTreeMap<String, String> = query
                        .split('&')
                        .filter_map(|pair| pair.split_once('='))
                        .map(|(key, value)| (key.to_owned(), value.to_owned()))
                        .collect();
                    announces.lock().unwrap().push(fields);
                    let compact: Vec<u8> = peers
                        .lock()
                        .unwrap()
                        .iter()
                        .flat_map(|port| {
                            let [high, low] = port.to_be_bytes();
                            [127, 0, 0, 1, high, low]
                        })
                        .collect();
                    let body = bencode::encode(&Bencode::Dict(BTreeMap::from([
                        (b"interval".to_vec(), Bencode::Int(30)),
                        (b"peers".to_vec(), Bencode::Bytes(compact)),
                    ])));
                    let mut response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(&body);
                    let _ = stream.write_all(&response);
                }
            })
        };
        Self {
            url,
            announces,
            peers,
            stop,
            thread: Some(thread),
        }
    }

    /// Whether the client listening on `port` announced, and with what left.
    fn announced(&self, port: u16) -> Option<String> {
        let port = port.to_string();
        self.announces
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|announce| announce.get("port") == Some(&port))
            .map(|announce| announce.get("left").cloned().unwrap_or_default())
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether the client listening on `port` takes a peer for torrent `id`.
fn answers(port: u16, id: &str) -> bool {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut handshake = [0; 68];
    handshake[0] = 19;
    handshake[1..20].copy_from_slice(b"BitTorrent protocol");
    for (index, byte) in handshake[28..48].iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[index * 2..index * 2 + 2], 16).unwrap();
    }
    handshake[48..].copy_from_slice(&[7; 20]);
    stream.write_all(&handshake).is_ok() && stream.read_exact(&mut handshake).is_ok()
}

/// Size, modification time and inode: a file Mynou did not write keeps them.
fn stamp(path: &Path) -> (u64, i64, i64, u64) {
    let metadata = fs::metadata(path).unwrap();
    (
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ino(),
    )
}

#[test]
fn a_torrent_added_over_its_files_is_checked_in_place_and_seeds_while_downloads_are_off() {
    let scratch = Scratch::new();
    let tracker = Tracker::open();
    let fixture = Fixture::new(
        "Pack",
        &[
            ("one.bin", content(BLOCK * 3 + 100, 1)),
            ("two.bin", content(BLOCK * 2, 2)),
        ],
        Some(&tracker.url),
    );
    let config = client_config(&scratch.0.join("seed"), true);
    let folder = config.data_dir.join("library").join("done");
    fixture.place(&folder);
    // Another path shares the first file's data.
    let shared = folder.join("Pack").join("one.bin");
    fs::create_dir_all(scratch.0.join("elsewhere")).unwrap();
    fs::hard_link(&shared, scratch.0.join("elsewhere").join("one.bin")).unwrap();
    let before: Vec<_> = fixture
        .files
        .iter()
        .map(|(path, _)| stamp(&folder.join(path)))
        .collect();

    let seeder = open(config.clone(), false);
    let metadata = &fixture.metadata;
    let status = seeder.add(metadata, "library/done/", false).unwrap();
    assert_eq!(status.id, fixture.id);
    let again = seeder.add(metadata, "elsewhere", false);
    assert!(again.unwrap_err().contains("already"));
    let status = ready(&seeder, &fixture.id);
    assert_eq!(
        status.files,
        fixture
            .files
            .iter()
            .map(|(path, _)| folder.join(path))
            .collect::<Vec<_>>()
    );
    assert!(!config.data_dir.join(&fixture.id).exists());
    let transfer = seeder.transfer(&fixture.id).unwrap();
    assert_eq!(text(&transfer, "folder"), Some("library/done"));
    assert_eq!(flag(&transfer, "paused"), Some(false));
    // A complete torrent announces itself as a seed.
    wait(|| tracker.announced(seeder.listen_port()).as_deref() == Some("0"));

    tracker.peers.lock().unwrap().push(seeder.listen_port());
    let leecher = Client::open(client_config(&scratch.0.join("leech"), false)).unwrap();
    let source = scratch.0.join("Pack.torrent");
    fixture.write(&source);
    leecher.ensure(source.to_str().unwrap()).unwrap();
    let received = ready(&leecher, &fixture.id);
    for (file, (_, bytes)) in received.files.iter().zip(&fixture.files) {
        assert_eq!(fs::read(file).unwrap(), *bytes);
    }

    fixture.assert_in(&folder);
    let after: Vec<_> = fixture
        .files
        .iter()
        .map(|(path, _)| stamp(&folder.join(path)))
        .collect();
    assert_eq!(after, before);
    assert_eq!(fs::metadata(shared).unwrap().nlink(), 2);
    // Removed with its files, it leaves the other path its data.
    remove(&seeder, &fixture.id, true);
    assert!(!folder.join("Pack").exists());
    let elsewhere = scratch.0.join("elsewhere").join("one.bin");
    assert_eq!(fs::read(elsewhere).unwrap(), fixture.files[0].1);
}

#[test]
fn torrents_with_pieces_up_to_128_mib_are_checked_seeded_and_downloaded() {
    for piece in [32 << 20, 128 << 20] {
        let scratch = Scratch::new();
        let tracker = Tracker::open();
        // A piece longer than the whole payload: no large file is needed.
        let fixture = Fixture::with_pieces(
            "Large",
            &[
                ("one.bin", content(BLOCK * 3 + 100, 8)),
                ("two.bin", content(BLOCK * 2, 9)),
            ],
            Some(&tracker.url),
            piece,
        );
        let config = client_config(&scratch.0.join("seed"), true);
        let folder = config.data_dir.join("library");
        fixture.place(&folder);
        let seeder = open(config.clone(), false);
        seeder.add(&fixture.metadata, "library", false).unwrap();
        let status = ready(&seeder, &fixture.id);
        let files: Vec<_> = fixture
            .files
            .iter()
            .map(|(path, _)| folder.join(path))
            .collect();
        assert_eq!(status.files, files, "{piece}");
        assert!(!config.data_dir.join(&fixture.id).exists());

        tracker.peers.lock().unwrap().push(seeder.listen_port());
        let leecher = Client::open(client_config(&scratch.0.join("leech"), false)).unwrap();
        let source = scratch.0.join("Large.torrent");
        fixture.write(&source);
        leecher.ensure(source.to_str().unwrap()).unwrap();
        let received = ready(&leecher, &fixture.id);
        for (file, (_, bytes)) in received.files.iter().zip(&fixture.files) {
            assert_eq!(fs::read(file).unwrap(), *bytes, "{piece}");
        }
        fixture.assert_in(&folder);
    }

    // Above 128 MiB, or not a power of two: refused.
    let scratch = Scratch::new();
    let client = open(client_config(&scratch.0.join("client"), true), false);
    for piece in [256 << 20, 48 << 20] {
        let files = [("one.bin", content(BLOCK, 10))];
        let fixture = Fixture::with_pieces("Refused", &files, None, piece);
        let error = client.add(&fixture.metadata, "", false).unwrap_err();
        assert_eq!(error, "Torrent piece length is not allowed", "{piece}");
    }
}

#[test]
fn a_torrent_added_paused_is_checked_then_stays_silent_until_it_is_resumed() {
    let scratch = Scratch::new();
    let tracker = Tracker::open();
    let fixture = Fixture::new(
        "Held",
        &[("held.bin", content(BLOCK * 2 + 5, 3))],
        Some(&tracker.url),
    );
    let config = client_config(&scratch.0.join("client"), true);
    fixture.place(&config.data_dir.join("held"));
    let client = open(config.clone(), false);
    let status = client.add(&fixture.metadata, "held", true).unwrap();
    assert_eq!(status.message, "Waiting to be checked, then paused");
    wait(|| client.check(&fixture.id).unwrap().message == "Files checked and complete; paused");
    let transfer = client.transfer(&fixture.id).unwrap();
    assert_eq!(flag(&transfer, "paused"), Some(true));
    assert_eq!(flag(&transfer, "ready"), Some(true));
    assert!(!answers(client.listen_port(), &fixture.id));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(tracker.announced(client.listen_port()), None);

    client.resume(&fixture.id).unwrap();
    wait(|| tracker.announced(client.listen_port()).as_deref() == Some("0"));
    assert!(answers(client.listen_port(), &fixture.id));
    drop(client);

    // Resumed for good, and trusted after a restart without a new check.
    let client = open(config, false);
    let status = ready(&client, &fixture.id);
    assert_eq!(status.message, "Files checked and complete");
    let transfer = client.transfer(&fixture.id).unwrap();
    assert_eq!(flag(&transfer, "paused"), Some(false));
}

#[test]
fn a_restart_trusts_the_check_until_the_files_change() {
    let scratch = Scratch::new();
    let fixture = Fixture::new("Kept", &[("kept.bin", content(BLOCK * 3, 4))], None);
    let config = client_config(&scratch.0.join("client"), true);
    let folder = config.data_dir.join("kept");
    fixture.place(&folder);
    let file = folder.join("Kept").join("kept.bin");
    let client = open(config.clone(), false);
    client.add(&fixture.metadata, "kept", false).unwrap();
    ready(&client, &fixture.id);
    drop(client);

    // Unreadable files would fail a new check: the saved one is trusted.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let client = open(config.clone(), false);
    let status = ready(&client, &fixture.id);
    assert_eq!(status.message, "Files checked and complete");
    thread::sleep(Duration::from_millis(200));
    assert!(client.check(&fixture.id).unwrap().ready);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    drop(client);

    // A changed file is checked again; nothing is downloaded or rewritten.
    let original = fs::read(&file).unwrap();
    let mut changed = original.clone();
    changed[BLOCK + 1] ^= 0xff;
    thread::sleep(Duration::from_millis(20));
    fs::write(&file, &changed).unwrap();
    let client = open(config, false);
    wait(|| client.check(&fixture.id).unwrap().message == WAITING);
    let status = client.check(&fixture.id).unwrap();
    assert!(!status.ready);
    assert!((status.progress - 2.0 / 3.0).abs() < 1e-9);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read(&file).unwrap(), changed);

    // Repaired by hand, the files are checked again on request.
    fs::write(file, original).unwrap();
    let status = client.recheck(&fixture.id).unwrap();
    assert!(!status.ready);
    ready(&client, &fixture.id);
}

#[test]
fn missing_pieces_download_when_downloads_are_on_and_linked_files_are_never_written() {
    let scratch = Scratch::new();
    let tracker = Tracker::open();
    let fixture = Fixture::new(
        "Mixed",
        &[
            ("linked.bin", content(BLOCK * 3 + 100, 5)),
            ("missing.bin", content(BLOCK * 2 + 7, 6)),
        ],
        Some(&tracker.url),
    );
    let seed_config = client_config(&scratch.0.join("seed"), true);
    fixture.place(&seed_config.data_dir.join(&fixture.id));
    let seeder = Client::open(seed_config).unwrap();
    let source = scratch.0.join("Mixed.torrent");
    fixture.write(&source);
    seeder.ensure(source.to_str().unwrap()).unwrap();
    ready(&seeder, &fixture.id);
    tracker.peers.lock().unwrap().push(seeder.listen_port());

    let config = client_config(&scratch.0.join("client"), false);
    let folder = config.data_dir.join("partial");
    let linked = folder.join("Mixed").join("linked.bin");
    fs::create_dir_all(linked.parent().unwrap()).unwrap();
    fs::write(&linked, &fixture.files[0].1).unwrap();
    fs::create_dir_all(scratch.0.join("library")).unwrap();
    fs::hard_link(&linked, scratch.0.join("library").join("linked.bin")).unwrap();
    let before = stamp(&linked);

    let client = open(config, true);
    client.add(&fixture.metadata, "partial", false).unwrap();
    ready(&client, &fixture.id);
    fixture.assert_in(&folder);
    assert_eq!(stamp(&linked), before);
    assert_eq!(fs::metadata(linked).unwrap().nlink(), 2);
}

#[test]
fn a_torrent_added_to_seed_only_never_downloads_its_missing_pieces() {
    let scratch = Scratch::new();
    let tracker = Tracker::open();
    let fixture = Fixture::new(
        "Lent",
        &[
            ("here.bin", content(BLOCK * 3 + 100, 11)),
            ("absent.bin", content(BLOCK * 2 + 7, 12)),
        ],
        Some(&tracker.url),
    );
    // A peer with every piece is there to download from.
    let seed_config = client_config(&scratch.0.join("seed"), true);
    fixture.place(&seed_config.data_dir.join(&fixture.id));
    let seeder = Client::open(seed_config).unwrap();
    let source = scratch.0.join("Lent.torrent");
    fixture.write(&source);
    seeder.ensure(source.to_str().unwrap()).unwrap();
    ready(&seeder, &fixture.id);
    tracker.peers.lock().unwrap().push(seeder.listen_port());

    let config = client_config(&scratch.0.join("client"), true);
    let folder = config.data_dir.join("lent").join("Lent");
    let here = folder.join("here.bin");
    fs::create_dir_all(&folder).unwrap();
    fs::write(&here, &fixture.files[0].1).unwrap();
    let before = stamp(&here);
    // Nothing is downloaded or written, announced or served.
    let quiet = |client: &Client| {
        thread::sleep(Duration::from_millis(500));
        let status = client.check(&fixture.id).unwrap();
        assert!(!status.ready, "{}", status.message);
        assert!(!folder.join("absent.bin").exists());
        assert_eq!(stamp(&here), before);
        assert_eq!(tracker.announced(client.listen_port()), None);
        assert!(!answers(client.listen_port(), &fixture.id));
    };

    // In a client that downloads, a missing piece leaves it paused.
    let client = open(config.clone(), true);
    let (id, metadata) = (&fixture.id, &fixture.metadata);
    client.add_if_complete(metadata, "lent", true).unwrap();
    let paused = "Files checked, some pieces are missing; paused";
    wait(|| client.check(id).unwrap().message == paused);
    quiet(&client);
    // Resumed, checked again or restarted, it still downloads nothing.
    assert_eq!(client.resume(id).unwrap().message, SEED_ONLY);
    quiet(&client);
    client.recheck(id).unwrap();
    wait(|| client.check(id).unwrap().message == SEED_ONLY);
    quiet(&client);
    drop(client);
    let client = open(config.clone(), true);
    wait(|| client.check(id).unwrap().message == SEED_ONLY);
    quiet(&client);
    drop(client);

    // Complete, it seeds as any other.
    fixture.place(&config.data_dir.join("lent"));
    let client = open(config, true);
    client.recheck(id).unwrap();
    ready(&client, id);
    wait(|| tracker.announced(client.listen_port()).as_deref() == Some("0"));
    assert!(answers(client.listen_port(), id));
}

#[test]
fn folders_outside_the_download_folder_are_refused() {
    let scratch = Scratch::new();
    let fixture = Fixture::new("Out", &[("out.bin", content(BLOCK, 7))], None);
    let config = client_config(&scratch.0.join("client"), true);
    fs::create_dir_all(&config.data_dir).unwrap();
    std::os::unix::fs::symlink(&scratch.0, config.data_dir.join("link")).unwrap();
    let client = open(config, false);
    for folder in [
        "/absolute",
        "../outside",
        "a/../../outside",
        "link",
        "link/below",
    ] {
        assert!(
            client.add(&fixture.metadata, folder, false).is_err(),
            "{folder}"
        );
    }
    // A torrent named like an info hash goes to a folder of its own.
    let named = Fixture::new(&"ab".repeat(20), &[("x.bin", content(BLOCK, 8))], None);
    assert!(client.add(&named.metadata, "", false).is_err());
    assert!(client.add(&named.metadata, "named", false).is_ok());
    assert!(client.check(&fixture.id).is_err());
    assert!(!scratch.0.join("outside").exists());
}

/// The API of an engine whose downloads are off.
struct Server {
    engine: Arc<Engine>,
    origin: String,
    thread: Option<JoinHandle<mynou::Result<()>>>,
}

impl Server {
    fn open(root: &Path) -> Self {
        let mut value = configuration();
        let Value::Object(downloads) = value.get_mut("downloads").unwrap() else {
            panic!("downloads section")
        };
        downloads.insert("enabled".into(), false.into());
        downloads.insert("seed".into(), true.into());
        let engine = Engine::open(mynou::config::from_json(&value, root).unwrap()).unwrap();
        let api = Api::bind(engine.clone()).unwrap();
        let origin = format!("http://{}", api.address().unwrap());
        Self {
            engine,
            origin,
            thread: Some(thread::spawn(move || api.run())),
        }
    }

    fn call(&self, method: &str, route: &str, value: &Value) -> (u16, Value) {
        let headers = [("Content-Type".to_owned(), "application/json".to_owned())];
        let url = format!("{}{route}", self.origin);
        let body = json::stringify(value);
        let response = HttpClient::new()
            .without_proxy()
            .with_timeout(Duration::from_secs(5))
            .request(method, &url, &headers, body.as_bytes())
            .unwrap();
        (
            response.status,
            json::parse(std::str::from_utf8(&response.body).unwrap()).unwrap(),
        )
    }
}

impl Server {
    fn get(&self, route: &str) -> Value {
        let url = format!("{}{route}", self.origin);
        let response = HttpClient::new()
            .without_proxy()
            .with_timeout(Duration::from_secs(5))
            .request("GET", &url, &[], b"")
            .unwrap();
        let body = std::str::from_utf8(&response.body).unwrap();
        assert_eq!(response.status, 200, "{route}: {body}");
        json::parse(body).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.engine.stopped.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk.iter().enumerate().fold(0u32, |acc, (index, byte)| {
            acc | u32::from(*byte) << (16 - 8 * index)
        });
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(
                    ALPHABET[(value >> (18 - 6 * index)) as usize & 63],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[test]
fn the_api_adds_torrents_paused_and_resumes_them_in_bulk_while_downloads_are_off() {
    let scratch = Scratch::new();
    let server = Server::open(&scratch.0.join("engine"));
    let fixture = Fixture::new("Api", &[("api.bin", content(BLOCK * 2, 9))], None);
    fixture.place(&server.engine.config().downloads.data_dir.join("api"));

    let mut body = Value::object();
    body.insert("torrent", base64(&fixture.metadata));
    body.insert("folder", "api");
    body.insert("paused", true);
    let (status, added) = server.call("POST", "/api/transfers", &body);
    assert_eq!(status, 200, "{}", json::stringify(&added));
    assert_eq!(text(&added, "id"), Some(fixture.id.as_str()));
    assert_eq!(flag(&added, "paused"), Some(true));
    let (status, _) = server.call("POST", "/api/transfers", &body);
    assert_ne!(status, 200);
    body.insert("folder", "../outside");
    let (status, _) = server.call("POST", "/api/transfers", &body);
    assert_ne!(status, 200);
    wait(|| {
        let transfer = server.engine.transfer(&fixture.id).unwrap();
        text(&transfer, "message") == Some("Files checked and complete; paused")
    });

    let unknown = "0".repeat(40);
    let mut control = Value::object();
    control.insert("action", "resume");
    let ids = vec![
        Value::String(fixture.id.to_uppercase()),
        Value::String(unknown.clone()),
    ];
    control.insert("ids", Value::Array(ids));
    let (status, result) = server.call("POST", "/api/transfers/control", &control);
    assert_eq!(status, 200, "{}", json::stringify(&result));
    assert_eq!(result.get("changed").and_then(Value::as_u64), Some(1));
    let failed = result.get("failed").and_then(Value::as_array).unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(text(&failed[0], "id"), Some(unknown.as_str()));
    let transfer = server.engine.transfer(&fixture.id).unwrap();
    assert_eq!(flag(&transfer, "paused"), Some(false));
    assert_eq!(flag(&transfer, "ready"), Some(true));
    assert_eq!(text(&transfer, "folder"), Some("api"));

    let route = format!("/api/transfers/{}/recheck", fixture.id);
    let (status, rechecked) = server.call("POST", &route, &Value::object());
    assert_eq!(status, 200, "{}", json::stringify(&rechecked));
    wait(|| {
        let transfer = server.engine.transfer(&fixture.id).unwrap();
        flag(&transfer, "ready") == Some(true)
    });
}

/// The row of transfer `id` in a reply of `GET /api/transfers/rows`.
fn row<'a>(rows: &'a Value, id: &str) -> &'a Value {
    rows.get("rows")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|row| text(row, "id") == Some(id))
        .unwrap()
}

fn shared_count(row: &Value) -> Option<u64> {
    row.get("shared_count").and_then(Value::as_u64)
}

#[test]
fn transfers_over_the_same_files_or_hard_links_of_them_are_shown_together() {
    let scratch = Scratch::new();
    let server = Server::open(&scratch.0.join("engine"));
    let data = server.engine.config().downloads.data_dir.clone();
    let files = [
        ("data.bin", content(BLOCK * 3, 21)),
        ("notes.txt", content(100, 22)),
    ];
    // One release on two trackers: two torrents, each its own info hash,
    // over the same files. Added paused, neither contacts its tracker.
    let announce = |host: &str| format!("https://{host}/0123456789abcdef/announce");
    let one = Fixture::new("Shared", &files, Some(&announce("tracker-one.example")));
    let two = Fixture::with_pieces(
        "Shared",
        &files,
        Some(&announce("tracker-two.example")),
        BLOCK * 2,
    );
    one.place(&data.join("seeds"));
    // Two more torrents of one release on one tracker: the second over hard
    // links of the first one's files, in another folder.
    let linked = [("video.bin", content(BLOCK * 2, 23))];
    let first = Fixture::new("Linked", &linked, Some(&announce("tracker-one.example")));
    let second = Fixture::with_pieces(
        "Linked",
        &linked,
        Some(&announce("tracker-one.example")),
        BLOCK * 2,
    );
    first.place(&data.join("first"));
    fs::create_dir_all(data.join("second").join("Linked")).unwrap();
    fs::hard_link(
        data.join("first").join("Linked").join("video.bin"),
        data.join("second").join("Linked").join("video.bin"),
    )
    .unwrap();
    let alone = Fixture::new(
        "Alone",
        &[("alone.bin", content(BLOCK, 24))],
        Some(&announce("tracker-one.example")),
    );
    alone.place(&data.join("alone"));
    for (fixture, folder) in [
        (&one, "seeds"),
        (&two, "seeds"),
        (&first, "first"),
        (&second, "second"),
        (&alone, "alone"),
    ] {
        let mut body = Value::object();
        body.insert("torrent", base64(&fixture.metadata));
        body.insert("folder", folder);
        body.insert("paused", true);
        let (status, added) = server.call("POST", "/api/transfers", &body);
        assert_eq!(status, 200, "{}", json::stringify(&added));
    }
    for fixture in [&one, &two, &first, &second, &alone] {
        wait(|| {
            let transfer = server.engine.transfer(&fixture.id).unwrap();
            text(&transfer, "message") == Some("Files checked and complete; paused")
        });
    }

    let rows = server.get("/api/transfers/rows");
    let group = |id: &str| text(row(&rows, id), "shared_group").map(str::to_owned);
    for fixture in [&one, &two, &first, &second] {
        assert_eq!(shared_count(row(&rows, &fixture.id)), Some(1));
    }
    assert_eq!(group(&one.id), group(&two.id));
    assert_eq!(group(&first.id), group(&second.id));
    assert!(group(&one.id).is_some() && group(&first.id).is_some());
    assert_ne!(group(&one.id), group(&first.id));
    assert_eq!(shared_count(row(&rows, &alone.id)), Some(0));
    assert_eq!(
        row(&rows, &alone.id).get("shared_group"),
        Some(&Value::Null)
    );
    let counts = rows.get("counts").unwrap();
    assert_eq!(counts.get("cross_seeded").and_then(Value::as_u64), Some(4));
    let shared = server.get("/api/transfers/rows?state=cross_seeded");
    assert_eq!(shared.get("matched").and_then(Value::as_u64), Some(4));
    // What each tracker alone holds: the release on both trackers is on
    // neither alone; the hard-linked one and the lone torrent are.
    let only = |id: &str| row(&rows, id).get("only_tracker").and_then(Value::as_bool);
    assert_eq!(only(&one.id), Some(false));
    assert_eq!(only(&two.id), Some(false));
    assert_eq!(only(&first.id), Some(true));
    assert_eq!(only(&second.id), Some(true));
    assert_eq!(only(&alone.id), Some(true));
    let trackers = rows.get("trackers").unwrap();
    let count = |host: &str, key: &str| {
        trackers
            .get(host)
            .and_then(|counted| counted.get(key))
            .and_then(Value::as_u64)
    };
    assert_eq!(count("tracker-one.example", "total"), Some(4));
    assert_eq!(count("tracker-one.example", "only"), Some(3));
    assert_eq!(count("tracker-two.example", "total"), Some(1));
    assert_eq!(count("tracker-two.example", "only"), Some(0));
    let lost = server.get("/api/transfers/rows?tracker=tracker-one.example&only=1&sort=name");
    let names: Vec<_> = lost
        .get("rows")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|row| text(row, "name"))
        .collect();
    assert_eq!(names, ["Alone", "Linked", "Linked"]);
    let lost = server.get("/api/transfers/rows?tracker=tracker-two.example&only=1");
    assert_eq!(lost.get("matched").and_then(Value::as_u64), Some(0));

    let detail = server.get(&format!("/api/transfers/{}", one.id));
    // Nothing tells which of two torrents added over files came first.
    assert_eq!(detail.get("shared_role"), Some(&Value::Null));
    let others = detail.get("shared_with").and_then(Value::as_array).unwrap();
    assert_eq!(others.len(), 1);
    let other = &others[0];
    assert_eq!(text(other, "id"), Some(two.id.as_str()));
    // The host only: the announce path may carry a passkey.
    assert_eq!(text(other, "tracker_host"), Some("tracker-two.example"));
    assert_eq!(text(other, "name"), Some("Shared"));
    assert!(other.get("added_at").and_then(Value::as_u64).unwrap() > 0);
    assert_eq!(other.get("role"), Some(&Value::Null));
    assert!(!json::stringify(&detail).contains("0123456789abcdef"));
    let detail = server.get(&format!("/api/transfers/{}", second.id));
    let others = detail.get("shared_with").and_then(Value::as_array).unwrap();
    assert_eq!(text(&others[0], "id"), Some(first.id.as_str()));
    assert_eq!(
        text(&others[0], "tracker_host"),
        Some("tracker-one.example")
    );
    let detail = server.get(&format!("/api/transfers/{}", alone.id));
    let others = detail.get("shared_with").and_then(Value::as_array).unwrap();
    assert!(others.is_empty());
}

/// The same files as a torrent of their own, as another tracker lists them.
fn again(fixture: &Fixture, name: &str, files: &[&str], piece: usize) -> Fixture {
    let files: Vec<(&str, Vec<u8>)> = files
        .iter()
        .map(|file| {
            let path = Path::new(name).join(file);
            let (_, bytes) = fixture.files.iter().find(|(p, _)| *p == path).unwrap();
            (*file, bytes.clone())
        })
        .collect();
    Fixture::with_pieces(name, &files, None, piece)
}

/// Removes a transfer and waits until Mynou forgot it, its files deleted.
fn remove(client: &Client, id: &str, delete_files: bool) {
    client.remove(id, delete_files).unwrap();
    wait(|| client.check(id).is_err());
}

#[test]
fn removing_a_transfer_added_to_a_folder_deletes_its_files_and_nothing_else() {
    let scratch = Scratch::new();
    let files = [
        ("one.bin", content(BLOCK * 3 + 100, 1)),
        ("inside/two.bin", content(BLOCK * 2, 2)),
        ("inside/empty.txt", Vec::new()),
    ];
    let fixture = Fixture::new("Pack", &files, None);
    let config = client_config(&scratch.0.join("seed"), true);
    let folder = config.data_dir.join("library").join("done");
    fixture.place(&folder);
    let client = open(config.clone(), false);
    let metadata = &fixture.metadata;
    client.add(metadata, "library/done", false).unwrap();
    ready(&client, &fixture.id);

    // Without its files, the transfer goes and every file stays.
    remove(&client, &fixture.id, false);
    fixture.assert_in(&folder);

    // With them, what the torrent does not list stays, and its folder too.
    let notes = folder.join("Pack").join("notes.txt");
    fs::write(&notes, b"not in the torrent").unwrap();
    let beside = folder.join("beside.bin");
    fs::write(&beside, b"not in the torrent").unwrap();
    client.add(metadata, "library/done", false).unwrap();
    ready(&client, &fixture.id);
    remove(&client, &fixture.id, true);
    for (path, _) in &fixture.files {
        assert!(!folder.join(path).exists(), "{path:?}");
    }
    assert!(!folder.join("Pack").join("inside").exists());
    assert_eq!(fs::read(&notes).unwrap(), b"not in the torrent");
    assert_eq!(fs::read(&beside).unwrap(), b"not in the torrent");

    // The folders left empty go, never one a torrent was added to.
    fs::remove_file(&notes).unwrap();
    fs::remove_file(&beside).unwrap();
    let within = Fixture::new("Within", &[("in.bin", content(BLOCK, 3))], None);
    let pack = "library/done/Pack";
    client.add(&within.metadata, pack, false).unwrap();
    for last in [false, true] {
        fixture.place(&folder);
        client.add(metadata, "library/done", false).unwrap();
        ready(&client, &fixture.id);
        remove(&client, &fixture.id, true);
        assert!(!folder.join("Pack").join("inside").exists());
        assert_eq!(folder.join("Pack").is_dir(), !last);
        assert!(folder.is_dir());
        if !last {
            remove(&client, &within.id, true);
        }
    }
    // Nor the download folder.
    fixture.place(&config.data_dir);
    client.add(metadata, "", false).unwrap();
    ready(&client, &fixture.id);
    remove(&client, &fixture.id, true);
    assert!(!config.data_dir.join("Pack").exists());
    assert!(config.data_dir.is_dir());
}

#[test]
fn a_file_another_transfer_uses_stays_until_the_last_of_them_is_removed() {
    let scratch = Scratch::new();
    let files = [
        ("one.bin", content(BLOCK * 4, 1)),
        ("two.bin", content(BLOCK * 2, 2)),
    ];
    let first = Fixture::new("Pack", &files, None);
    let second = again(&first, "Pack", &["one.bin"], BLOCK * 2);
    let linked = again(&first, "Pack", &["one.bin", "two.bin"], BLOCK * 4);
    let config = client_config(&scratch.0.join("seed"), true);
    let (here, there) = (config.data_dir.join("here"), config.data_dir.join("there"));
    first.place(&here);
    fs::create_dir_all(there.join("Pack")).unwrap();
    for (path, _) in &first.files {
        fs::hard_link(here.join(path), there.join(path)).unwrap();
    }
    let client = open(config.clone(), false);
    client.add(&first.metadata, "here", false).unwrap();
    client.add(&second.metadata, "here", false).unwrap();
    client.add(&linked.metadata, "there", false).unwrap();
    for fixture in [&first, &second, &linked] {
        ready(&client, &fixture.id);
    }
    // Paused, one of them is not loaded after a restart: it still counts.
    client.pause(&second.id).unwrap();
    drop(client);
    let client = open(config, false);

    remove(&client, &first.id, true);
    second.assert_in(&here);
    assert!(!here.join("Pack").join("two.bin").exists());
    // Other links of the same files are other files.
    linked.assert_in(&there);
    remove(&client, &second.id, true);
    assert!(!here.join("Pack").exists());
    linked.assert_in(&there);
    assert!(client.check(&linked.id).unwrap().ready);
    remove(&client, &linked.id, true);
    assert!(!there.join("Pack").exists());
    assert!(there.is_dir());
}

#[test]
fn a_shared_file_is_known_by_any_spelling_of_its_path() {
    let scratch = Scratch::new();
    let name = "Caf\u{e9}";
    let fixture = Fixture::new(name, &[("one.bin", content(BLOCK * 2, 1))], None);
    let other = Fixture::with_pieces(
        "Cafe\u{301}",
        &[("one.bin", content(BLOCK * 2, 1))],
        None,
        BLOCK * 2,
    );
    let config = client_config(&scratch.0.join("seed"), true);
    let folder = config.data_dir.join("here");
    fixture.place(&folder);
    if !folder.join(&other.files[0].0).exists() {
        // This file system keeps the two spellings apart.
        return;
    }
    let client = open(config, false);
    client.add(&fixture.metadata, "here", false).unwrap();
    client.add(&other.metadata, "here", false).unwrap();
    ready(&client, &fixture.id);
    ready(&client, &other.id);
    remove(&client, &fixture.id, true);
    other.assert_in(&folder);
    remove(&client, &other.id, true);
    assert!(!folder.join(name).exists());

    // A torrent may name one file twice: it stays under both names.
    let bytes = content(BLOCK * 2, 1);
    let files = [("a.bin", bytes.clone()), ("A.bin", bytes.clone())];
    let twice = Fixture::new("Twice", &files, None);
    let once = Fixture::with_pieces("Twice", &[("a.bin", bytes)], None, BLOCK * 2);
    twice.place(&folder);
    client.add(&twice.metadata, "here", false).unwrap();
    client.add(&once.metadata, "here", false).unwrap();
    ready(&client, &twice.id);
    ready(&client, &once.id);
    remove(&client, &twice.id, true);
    once.assert_in(&folder);
}

#[test]
fn a_file_that_took_the_place_of_the_torrents_stays() {
    let scratch = Scratch::new();
    let files = [
        ("again.bin", content(BLOCK * 2, 1)),
        ("other.bin", content(BLOCK * 2, 2)),
    ];
    let fixture = Fixture::new("Pack", &files, None);
    let config = client_config(&scratch.0.join("seed"), true);
    let folder = config.data_dir.join("here");
    let at = |name: &str| folder.join("Pack").join(name);
    fixture.place(&folder);
    let client = open(config, true);
    client.add(&fixture.metadata, "here", false).unwrap();
    ready(&client, &fixture.id);
    client.pause(&fixture.id).unwrap();
    // Written again since the check: one with the torrent's bytes, one with
    // others as long.
    for (name, bytes) in [("again.bin", 1), ("other.bin", 9)] {
        fs::remove_file(at(name)).unwrap();
        fs::write(at(name), content(BLOCK * 2, bytes)).unwrap();
    }
    remove(&client, &fixture.id, true);
    assert!(!at("again.bin").exists());
    assert_eq!(fs::read(at("other.bin")).unwrap(), content(BLOCK * 2, 9));

    // Nothing there at the check, and no download ran since.
    fs::remove_file(at("other.bin")).unwrap();
    client.add(&fixture.metadata, "here", true).unwrap();
    let paused = "Files checked, some pieces are missing; paused";
    wait(|| client.check(&fixture.id).unwrap().message == paused);
    fs::write(at("other.bin"), content(BLOCK * 2, 9)).unwrap();
    remove(&client, &fixture.id, true);
    assert_eq!(fs::read(at("other.bin")).unwrap(), content(BLOCK * 2, 9));

    // The first bytes of many files are the same: a piece that ends there
    // says nothing while others lie whole in the file.
    let alike = |variant| [content(8, 0), content(BLOCK * 3, variant)].concat();
    let files = [
        ("short.bin", content(BLOCK - 8, 1)),
        ("alike.bin", alike(2)),
    ];
    let fixture = Fixture::new("Pack", &files, None);
    fixture.place(&folder);
    client.add(&fixture.metadata, "here", false).unwrap();
    ready(&client, &fixture.id);
    client.pause(&fixture.id).unwrap();
    fs::remove_file(at("alike.bin")).unwrap();
    fs::write(at("alike.bin"), alike(9)).unwrap();
    remove(&client, &fixture.id, true);
    assert!(!at("short.bin").exists());
    assert_eq!(fs::read(at("alike.bin")).unwrap(), alike(9));

    // Nor when the check itself found it there.
    fs::write(at("short.bin"), &fixture.files[0].1).unwrap();
    client.add(&fixture.metadata, "here", true).unwrap();
    wait(|| client.check(&fixture.id).unwrap().message == paused);
    remove(&client, &fixture.id, true);
    assert!(!at("short.bin").exists());
    assert_eq!(fs::read(at("alike.bin")).unwrap(), alike(9));
}

#[test]
fn a_file_written_over_a_completed_download_stays() {
    let scratch = Scratch::new();
    let tracker = Tracker::open();
    let files = [
        ("one.bin", content(BLOCK * 2, 1)),
        ("two.bin", content(BLOCK * 2, 2)),
    ];
    let fixture = Fixture::new("Pack", &files, Some(&tracker.url));
    let seed = client_config(&scratch.0.join("seed"), true);
    fixture.place(&seed.data_dir.join("here"));
    let seeder = open(seed, false);
    seeder.add(&fixture.metadata, "here", false).unwrap();
    ready(&seeder, &fixture.id);
    tracker.peers.lock().unwrap().push(seeder.listen_port());

    let config = client_config(&scratch.0.join("client"), true);
    for checked_again in [false, true] {
        let name = if checked_again { "second" } else { "first" };
        let mut client = open(config.clone(), true);
        client.add(&fixture.metadata, name, false).unwrap();
        ready(&client, &fixture.id);
        client.pause(&fixture.id).unwrap();
        // In place, so the file is still the one the download made.
        let one = config.data_dir.join(name).join("Pack").join("one.bin");
        fs::write(&one, content(BLOCK * 2, 9)).unwrap();
        if checked_again {
            drop(client);
            client = open(config.clone(), false);
            client.resume(&fixture.id).unwrap();
            wait(|| client.check(&fixture.id).unwrap().message == WAITING);
        }
        remove(&client, &fixture.id, true);
        assert_eq!(fs::read(&one).unwrap(), content(BLOCK * 2, 9));
        assert!(!one.with_file_name("two.bin").exists());
    }
}

#[test]
fn a_transfer_that_cannot_be_loaded_keeps_its_files_and_no_others() {
    let scratch = Scratch::new();
    let files = [
        ("one.bin", content(BLOCK * 2, 1)),
        ("two.bin", content(BLOCK * 2, 2)),
    ];
    let first = Fixture::new("Pack", &files, None);
    let broken = again(&first, "Pack", &["one.bin"], BLOCK * 2);
    let moved = Fixture::new("Moved", &[("in.bin", content(BLOCK, 4))], None);
    let config = client_config(&scratch.0.join("seed"), true);
    let folder = config.data_dir.join("here");
    first.place(&folder);
    moved.place(&config.data_dir.join("moved"));
    let client = open(config.clone(), false);
    client.add(&first.metadata, "here", false).unwrap();
    client.add(&broken.metadata, "here", false).unwrap();
    client.add(&moved.metadata, "moved", false).unwrap();
    ready(&client, &first.id);
    ready(&client, &broken.id);
    ready(&client, &moved.id);
    drop(client);
    // One lost its metadata, and a link took the place of the other's folder.
    fs::write(config.state_dir.join(format!("{}.torrent", broken.id)), b"").unwrap();
    let outside = scratch.0.join("outside");
    fs::rename(config.data_dir.join("moved"), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, config.data_dir.join("moved")).unwrap();
    let client = open(config, false);
    remove(&client, &first.id, true);
    broken.assert_in(&folder);
    assert!(!folder.join("Pack").join("two.bin").exists());
    moved.assert_in(&outside);
}

#[test]
fn files_listed_before_the_download_folder_moved_say_nothing() {
    for folder in ["here", ""] {
        let scratch = Scratch::new();
        let first = Fixture::new("Pack", &[("one.bin", content(BLOCK * 2, 1))], None);
        let broken = again(&first, "Pack", &["one.bin"], BLOCK * 2);
        let mut config = client_config(&scratch.0.join("seed"), true);
        let parent = config.data_dir.clone();
        config.data_dir = parent.join("downloads");
        first.place(&config.data_dir.join(folder));
        let client = open(config.clone(), false);
        for fixture in [&first, &broken] {
            client.add(&fixture.metadata, folder, false).unwrap();
            ready(&client, &fixture.id);
        }
        client.pause(&broken.id).unwrap();
        drop(client);
        let moved = if folder.is_empty() { "Pack" } else { folder };
        fs::rename(config.data_dir.join(moved), parent.join(moved)).unwrap();
        config.data_dir = parent.clone();
        fs::write(config.state_dir.join(format!("{}.torrent", broken.id)), b"").unwrap();
        let client = open(config, false);
        client.remove(&first.id, true).unwrap();
        wait(|| {
            let message = client.check(&first.id).unwrap().message;
            message.starts_with("No file was deleted")
        });
        broken.assert_in(&parent.join(folder));
    }
}

#[test]
fn a_path_too_long_to_exist_does_not_block_a_removal() {
    let scratch = Scratch::new();
    let long = vec!["d".repeat(240); 5].join("/");
    let fixture = Fixture::new("Pack", &[(&*long, content(BLOCK, 1))], None);
    let config = client_config(&scratch.0.join("seed"), true);
    let client = open(config, false);
    client.add(&fixture.metadata, "here", false).unwrap();
    client.remove(&fixture.id, true).unwrap();
    wait(|| client.transfer(&fixture.id).is_err());
}

#[test]
fn files_not_known_to_be_the_torrents_stay() {
    let scratch = Scratch::new();
    let files = [
        ("damaged.bin", content(BLOCK * 3, 1)),
        ("good.bin", content(BLOCK * 2, 2)),
        ("long.bin", content(BLOCK * 2, 3)),
        ("other.bin", content(BLOCK * 2, 4)),
        ("link.bin", content(BLOCK * 2, 5)),
        ("inside/moved.bin", content(BLOCK * 2, 6)),
    ];
    let fixture = Fixture::new("Pack", &files, None);
    let config = client_config(&scratch.0.join("seed"), true);
    let folder = config.data_dir.join("mixed");
    fixture.place(&folder);
    let at = |name: &str| folder.join("Pack").join(name);
    // One damaged piece of three, another length, and other bytes.
    let mut damaged = content(BLOCK * 3, 1);
    damaged[BLOCK] ^= 1;
    fs::write(at("damaged.bin"), &damaged).unwrap();
    fs::write(at("long.bin"), content(BLOCK * 2 + 1, 3)).unwrap();
    fs::write(at("other.bin"), content(BLOCK * 2, 9)).unwrap();
    let client = open(config, false);
    client.add(&fixture.metadata, "mixed", false).unwrap();
    wait(|| client.check(&fixture.id).unwrap().message == WAITING);
    // Links that took the place of a file and of a folder since.
    let outside = scratch.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::rename(at("link.bin"), outside.join("link.bin")).unwrap();
    std::os::unix::fs::symlink(outside.join("link.bin"), at("link.bin")).unwrap();
    fs::rename(at("inside"), outside.join("inside")).unwrap();
    std::os::unix::fs::symlink(outside.join("inside"), at("inside")).unwrap();

    remove(&client, &fixture.id, true);
    assert!(!at("damaged.bin").exists());
    assert!(!at("good.bin").exists());
    assert_eq!(fs::read(at("long.bin")).unwrap().len(), BLOCK * 2 + 1);
    assert_eq!(fs::read(at("other.bin")).unwrap(), content(BLOCK * 2, 9));
    assert!(fs::symlink_metadata(at("link.bin")).unwrap().is_symlink());
    assert!(fs::symlink_metadata(at("inside")).unwrap().is_symlink());
    assert!(outside.join("link.bin").exists());
    assert!(outside.join("inside").join("moved.bin").exists());
}

#[test]
fn files_a_download_made_in_a_folder_go_with_it_and_unchecked_ones_stay() {
    let scratch = Scratch::new();
    let files = [
        ("one.bin", content(BLOCK * 2, 1)),
        ("two.bin", content(BLOCK * 2, 2)),
    ];
    let fixture = Fixture::new("Pack", &files, None);
    let config = client_config(&scratch.0.join("client"), true);
    let folder = config.data_dir.join("new");
    // Nothing is there: the download makes the files, and finds no peer.
    let client = open(config.clone(), true);
    client.add(&fixture.metadata, "new", false).unwrap();
    wait(|| folder.join("Pack").join("two.bin").exists());
    remove(&client, &fixture.id, true);
    assert!(!folder.join("Pack").exists());
    assert!(folder.is_dir());

    // So do those a restart finds there, checks again and knows no piece of.
    client.add(&fixture.metadata, "new", false).unwrap();
    wait(|| folder.join("Pack").join("two.bin").exists());
    drop(client);
    let client = open(config.clone(), true);
    client.recheck(&fixture.id).unwrap();
    let checkpoint = config.state_dir.join(format!("{}.check", fixture.id));
    wait(|| checkpoint.exists());
    remove(&client, &fixture.id, true);
    assert!(!folder.join("Pack").exists());

    // Removed before its check read a file, nothing says whose it is.
    fixture.place(&folder);
    client.add(&fixture.metadata, "new", false).unwrap();
    ready(&client, &fixture.id);
    drop(client);
    fs::remove_file(&checkpoint).unwrap();
    pause_persisted(&config, &fixture.id).unwrap();
    let client = open(config, true);
    remove(&client, &fixture.id, true);
    fixture.assert_in(&folder);
}

#[test]
fn files_in_the_library_stay() {
    let scratch = Scratch::new();
    let fixture = Fixture::new("Film", &[("film.bin", content(BLOCK * 2, 1))], None);
    let config = client_config(&scratch.0.join("client"), true);
    let library = config.data_dir.join("films");
    fixture.place(&library);
    let client = Client::open_with_mode(
        config,
        TransferPolicy::default(),
        Arc::new(|_: &str| -> mynou::Result<bool> { Ok(true) }),
        transport::direct(),
        ClientMode {
            fetch: false,
            library: vec![library.clone()],
            ..ClientMode::default()
        },
    )
    .unwrap();
    client.add(&fixture.metadata, "films", false).unwrap();
    ready(&client, &fixture.id);
    remove(&client, &fixture.id, true);
    fixture.assert_in(&library);
}

#[test]
fn an_interrupted_or_failed_removal_leaves_a_paused_transfer_to_remove_again() {
    let scratch = Scratch::new();
    let files = [
        ("one.bin", content(BLOCK * 2, 1)),
        ("two.bin", content(BLOCK * 2, 2)),
    ];
    let fixture = Fixture::new("Pack", &files, None);
    let config = client_config(&scratch.0.join("seed"), true);
    let folder = config.data_dir.join("here");
    fixture.place(&folder);
    let client = open(config.clone(), false);
    client.add(&fixture.metadata, "here", false).unwrap();
    ready(&client, &fixture.id);

    // The disk is away: no file is taken for deleted.
    let away = scratch.0.join("away");
    fs::rename(&config.data_dir, &away).unwrap();
    client.remove(&fixture.id, true).unwrap();
    wait(|| {
        let message = client.check(&fixture.id).unwrap().message;
        message.contains("download folder is not there")
    });
    let transfer = client.transfer(&fixture.id).unwrap();
    assert_eq!(flag(&transfer, "paused"), Some(true));
    fs::rename(&away, &config.data_dir).unwrap();
    fixture.assert_in(&folder);
    drop(client);

    // Stopped after the first file went, before the transfer was forgotten.
    fs::remove_file(folder.join("Pack").join("one.bin")).unwrap();
    let client = open(config, false);
    let transfer = client.transfer(&fixture.id).unwrap();
    assert_eq!(flag(&transfer, "paused"), Some(true));
    assert!(folder.join("Pack").join("two.bin").exists());
    remove(&client, &fixture.id, true);
    assert!(!folder.join("Pack").exists());
    assert!(folder.is_dir());
}

#[test]
fn removing_every_transfer_of_a_shared_file_at_once_deletes_it() {
    let scratch = Scratch::new();
    let root = scratch.0.join("engine");
    let files = [
        ("one.bin", content(BLOCK * 4, 1)),
        ("two.bin", content(BLOCK * 2, 2)),
    ];
    let first = Fixture::new("Pack", &files, None);
    let second = again(&first, "Pack", &["one.bin", "two.bin"], BLOCK * 2);
    let third = again(&first, "Pack", &["two.bin"], BLOCK * 4);
    let server = Server::open(&root);
    let folder = server.engine.config().downloads.data_dir.join("shared");
    first.place(&folder);
    let add = || {
        for fixture in [&first, &second, &third] {
            let mut body = Value::object();
            body.insert("torrent", base64(&fixture.metadata));
            body.insert("folder", "shared");
            let (status, added) = server.call("POST", "/api/transfers", &body);
            assert_eq!(status, 200, "{}", json::stringify(&added));
        }
        for fixture in [&first, &second, &third] {
            wait(|| {
                let transfer = server.engine.transfer(&fixture.id).unwrap();
                text(&transfer, "status") == Some("ready")
            });
        }
    };
    let remove = |delete_files: bool| {
        let ids = [&first, &second, &third].map(|fixture| Value::from(fixture.id.as_str()));
        let mut body = Value::object();
        body.insert("action", "remove");
        body.insert("ids", Value::Array(ids.to_vec()));
        body.insert("delete_files", delete_files);
        let (status, removed) = server.call("POST", "/api/transfers/control", &body);
        assert_eq!(status, 200, "{}", json::stringify(&removed));
        assert_eq!(removed.get("changed").and_then(Value::as_u64), Some(3));
        wait(|| {
            let rows = server.get("/api/transfers/rows");
            rows.get("total").and_then(Value::as_u64) == Some(0)
        });
    };
    add();
    remove(false);
    first.assert_in(&folder);
    add();
    remove(true);
    assert!(!folder.join("Pack").exists());
    assert!(folder.is_dir());
}
