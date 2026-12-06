use crate::transfer_support;
use mynou::{
    bencode::{Value, encode},
    crypto::sha1,
    torrent::{Client, DownloadConfig},
};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
fn d(items: &[(&[u8], Value)]) -> Value {
    Value::Dict(items.iter().map(|(k, v)| (k.to_vec(), v.clone())).collect())
}
fn hex(v: &[u8]) -> String {
    v.iter().map(|b| format!("{b:02x}")).collect()
}
fn config(root: &std::path::Path, seed: bool) -> DownloadConfig {
    DownloadConfig {
        data_dir: root.join("downloads"),
        state_dir: root.join("state"),
        listen_port: 0,
        seed,
        dht: false,
        pex: false,
        max_active: 2,
        max_seeding: 0,
        max_peers: 4,
        min_free_bytes: 0,
    }
}
fn wait(mut predicate: impl FnMut() -> bool) {
    let started = Instant::now();
    while !predicate() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "Deadline exceeded"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
fn tracker_scenario(partial: bool) {
    let root = std::env::temp_dir().join(format!(
        "mynou-tracker-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).expect("dir");
    let listener = TcpListener::bind("127.0.0.1:0").expect("tracker");
    listener.set_nonblocking(true).expect("nonblocking");
    let address: SocketAddr = listener.local_addr().expect("address");
    let events = Arc::new(Mutex::new(Vec::<BTreeMap<String, String>>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let events = events.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("accept: {e}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("timeout");
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("line");
                let path = line.split_whitespace().nth(1).expect("path");
                let query = path.split_once('?').expect("query").1;
                let params = query
                    .split('&')
                    .filter_map(|v| v.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                loop {
                    line.clear();
                    reader.read_line(&mut line).expect("header");
                    if line == "\r\n" {
                        break;
                    }
                }
                events.lock().expect("events").push(params);
                let body = encode(&d(&[
                    (b"interval", Value::Int(30)),
                    (b"peers", Value::Bytes(Vec::new())),
                ]));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).expect("head");
                stream.write_all(&body).expect("body");
            }
        })
    };
    let data: Vec<u8> = (0..32768 + 17).map(|n| (n % 251) as u8).collect();
    let mut info = d(&[
        (b"name", Value::Bytes(b"data.bin".to_vec())),
        (b"piece length", Value::Int(16384)),
        (b"length", Value::Int(data.len() as i64)),
        (
            b"pieces",
            Value::Bytes(data.chunks(16384).flat_map(sha1).collect()),
        ),
        (b"private", Value::Int(1)),
    ]);
    if partial {
        let Value::Dict(fields) = &mut info else {
            panic!("info");
        };
        fields.remove(b"length".as_slice());
        fields.insert(b"name".to_vec(), Value::Bytes(b"Tracked".to_vec()));
        fields.insert(
            b"files".to_vec(),
            Value::List(vec![
                d(&[
                    (b"length", Value::Int(16384)),
                    (
                        b"path",
                        Value::List(vec![Value::Bytes(b"chosen.bin".to_vec())]),
                    ),
                ]),
                d(&[
                    (b"length", Value::Int((data.len() - 16384) as i64)),
                    (
                        b"path",
                        Value::List(vec![Value::Bytes(b"unneeded.bin".to_vec())]),
                    ),
                ]),
            ]),
        );
    }
    let id = hex(&sha1(&encode(&info)));
    let source = root.join("source.torrent");
    fs::write(
        &source,
        encode(&d(&[
            (
                b"announce",
                Value::Bytes(format!("http://{address}/announce").into_bytes()),
            ),
            (b"info", info),
        ])),
    )
    .expect("torrent");
    let seed_root = root.join("seed");
    let seed_file = seed_root.join("downloads").join(&id).join("data.bin");
    fs::create_dir_all(seed_file.parent().expect("parent")).expect("dir");
    if partial {
        let base = seed_file.parent().unwrap().join("Tracked");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("chosen.bin"), &data[..16384]).unwrap();
        fs::write(base.join("unneeded.bin"), &data[16384..]).unwrap();
    } else {
        fs::write(&seed_file, &data).expect("data");
    }
    let seed = Client::open(config(&seed_root, true)).expect("seed");
    seed.ensure(source.to_str().expect("path")).expect("ensure");
    wait(|| seed.check(&id).expect("status").ready);
    let seed_port = seed.listen_port().to_string();
    let proxy = transfer_support::RecordingProxy::open(seed.listen_port());
    let client = Client::open(config(&root.join("client"), false)).expect("client");
    let client_port = client.listen_port().to_string();
    let magnet = format!(
        "magnet:?xt=urn:btih:{id}&x.pe=127.0.0.1:{}&tr=http%3A%2F%2F127.0.0.1%3A{}%2Fannounce",
        proxy.port,
        address.port()
    );
    if partial {
        client
            .ensure_files(&magnet, &["Tracked/chosen.bin".into()])
            .unwrap();
    } else {
        client.ensure(&magnet).expect("ensure");
    }
    wait(|| {
        events.lock().unwrap().iter().any(|event| {
            event.get("port") == Some(&client_port)
                && event.get("event").map(String::as_str) == Some("started")
        })
    });
    proxy.payloads_enabled.store(true, Ordering::Release);
    wait(|| client.check(&id).expect("status").selected_ready);
    assert_eq!(client.check(&id).unwrap().ready, !partial);
    wait(|| {
        events.lock().expect("events").iter().any(|e| {
            e.get("port") == Some(&client_port)
                && e.get("event").map(String::as_str) == Some("stopped")
        })
    });
    let captured = events.lock().expect("events").clone();
    let client_events: Vec<_> = captured
        .iter()
        .filter(|e| e.get("port") == Some(&client_port))
        .collect();
    assert_eq!(client_events.len(), if partial { 2 } else { 3 });
    assert_eq!(
        client_events
            .iter()
            .filter_map(|e| e.get("event").map(String::as_str))
            .collect::<Vec<_>>(),
        if partial {
            vec!["started", "stopped"]
        } else {
            vec!["started", "completed", "stopped"]
        }
    );
    let received = if partial { 16384 } else { data.len() };
    let reported = client_events[1];
    assert_eq!(
        reported.get("left"),
        Some(&(data.len() - received).to_string())
    );
    assert_eq!(reported.get("downloaded"), Some(&received.to_string()));
    assert_eq!(reported.get("uploaded").map(String::as_str), Some("0"));
    assert_eq!(
        client.transfer_stats(&id).expect("stats"),
        (received as u64, 0)
    );
    assert_eq!(
        seed.transfer_stats(&id).expect("seedstats"),
        (0, received as u64)
    );
    assert!(
        client_events
            .iter()
            .all(|e| e.get("key") == client_events[0].get("key"))
    );
    thread::sleep(Duration::from_millis(250));
    let captured = events.lock().expect("events").clone();
    assert_eq!(
        captured
            .iter()
            .filter(|e| e.get("port") == Some(&seed_port)
                && e.get("event").map(String::as_str) == Some("started"))
            .count(),
        1
    );
    assert!(
        !captured
            .iter()
            .any(|e| e.get("port") == Some(&seed_port) && !e.contains_key("event")),
        "Tracker interval must prevent an early periodic announcement"
    );
    seed.cancel(&id).expect("pause");
    wait(|| {
        events.lock().expect("events").iter().any(|e| {
            e.get("port") == Some(&seed_port)
                && e.get("event").map(String::as_str) == Some("stopped")
        })
    });
    let stopped = events
        .lock()
        .expect("events")
        .iter()
        .find(|e| {
            e.get("port") == Some(&seed_port)
                && e.get("event").map(String::as_str) == Some("stopped")
        })
        .cloned()
        .expect("stopped");
    assert_eq!(stopped.get("uploaded"), Some(&received.to_string()));
    seed.resume(&id).expect("resume");
    wait(|| {
        events
            .lock()
            .expect("events")
            .iter()
            .filter(|e| {
                e.get("port") == Some(&seed_port)
                    && e.get("event").map(String::as_str) == Some("started")
            })
            .count()
            == 2
    });
    drop(client);
    proxy.wait_idle();
    drop(proxy);
    drop(seed);
    stop.store(true, Ordering::Release);
    worker.join().expect("tracker");
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn tracker_events_counters_and_interval_follow_real_transfer_and_pause() {
    tracker_scenario(false);
}

#[test]
fn selective_completion_reports_remaining_bytes_and_stops_without_a_completed_announcement() {
    tracker_scenario(true);
}

/// Applying settings drops the native client and opens another on the same
/// state, as a restart does. A tracker that answered moments before is not
/// asked again before its `min interval`, which some trackers enforce by
/// refusing the announce.
#[test]
fn a_client_reopened_for_new_settings_waits_for_the_trackers_min_interval() {
    let root = std::env::temp_dir().join(format!(
        "mynou-tracker-reopen-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).expect("dir");
    let listener = TcpListener::bind("127.0.0.1:0").expect("tracker");
    listener.set_nonblocking(true).expect("nonblocking");
    let address: SocketAddr = listener.local_addr().expect("address");
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let requests = requests.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("accept: {e}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("timeout");
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("line");
                requests.lock().expect("requests").push(line.clone());
                loop {
                    line.clear();
                    reader.read_line(&mut line).expect("header");
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = encode(&d(&[
                    (b"interval", Value::Int(1800)),
                    (b"min interval", Value::Int(900)),
                    (b"peers", Value::Bytes(Vec::new())),
                ]));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).expect("head");
                stream.write_all(&body).expect("body");
            }
        })
    };
    let data: Vec<u8> = (0..32768 + 17).map(|n| (n % 251) as u8).collect();
    let info = d(&[
        (b"name", Value::Bytes(b"data.bin".to_vec())),
        (b"piece length", Value::Int(16384)),
        (b"length", Value::Int(data.len() as i64)),
        (
            b"pieces",
            Value::Bytes(data.chunks(16384).flat_map(sha1).collect()),
        ),
        (b"private", Value::Int(1)),
    ]);
    let id = hex(&sha1(&encode(&info)));
    let source = root.join("source.torrent");
    fs::write(
        &source,
        encode(&d(&[
            (
                b"announce",
                Value::Bytes(format!("http://{address}/announce").into_bytes()),
            ),
            (b"info", info),
        ])),
    )
    .expect("torrent");
    let home = root.join("client");
    let file = home.join("downloads").join(&id).join("data.bin");
    fs::create_dir_all(file.parent().expect("parent")).expect("dir");
    fs::write(&file, &data).expect("data");
    // What the transfer says of its tracker: its status and next announce.
    let tracker = |client: &Client| {
        let transfer = client.transfer(&id).expect("transfer");
        let field = |key: &str| {
            let trackers = transfer.get("trackers").and_then(|t| t.as_array());
            let value = trackers.and_then(|t| t.first()).and_then(|t| t.get(key));
            let text = value.and_then(|v| v.as_str()).unwrap_or_default();
            text.to_owned()
        };
        (field("status"), field("next_in_secs"))
    };
    let open = || Client::open(config(&home, true)).expect("client");

    let client = open();
    let path = source.to_str().expect("path");
    client.ensure(path).expect("ensure");
    wait(|| client.check(&id).expect("status").ready);
    wait(|| tracker(&client).0 == "working");
    assert!(requests.lock().unwrap()[0].contains("event=started"));
    // Applying settings: the client is dropped and another one opened.
    drop(client);
    let client = open();
    wait(|| client.check(&id).expect("status").ready);
    let next = |client: &Client| tracker(client).1.parse::<u64>().unwrap_or(0);
    wait(|| next(&client) > 800);
    // Seeding again, it does not ask the tracker that answered moments ago.
    thread::sleep(Duration::from_secs(1));
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(tracker(&client).0, "waiting");
    drop(client);
    stop.store(true, Ordering::Release);
    worker.join().expect("tracker");
    fs::remove_dir_all(root).expect("cleanup");
}
