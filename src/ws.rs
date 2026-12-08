//! Bounded WebSocket (RFC 6455) transport for the web interface.
//!
//! One socket carries request/response calls to the existing `/api/*` routes
//! and server-pushed snapshots of subscribed topics. Client frames must be
//! masked, unfragmented and at most `MAX_CLIENT_FRAME` bytes; any violation
//! closes the connection.
use crate::{
    Result,
    crypto::sha1,
    engine::Engine,
    json::{self, Value},
    logs,
};
use std::{
    collections::BTreeMap,
    io::Read,
    net::TcpStream,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

pub const SUBPROTOCOL: &str = "mynou.v1";
pub const MAX_SOCKETS: usize = 8;
const MAX_CLIENT_FRAME: usize = 65_536;
const MAX_MESSAGE: usize = 2 * 1_048_576;
const MAX_TOPICS: usize = 16;
const TICK: Duration = Duration::from_millis(200);
const PING_EVERY: Duration = Duration::from_secs(20);
const IDLE_LIMIT: Duration = Duration::from_secs(60);
const WRITE_LIMIT: Duration = Duration::from_secs(10);
const FAST: Duration = Duration::from_secs(1);
const SLOW: Duration = Duration::from_secs(5);
/// Topic name, API path and refresh period.
const TOPICS: [(&str, &str, Duration); 10] = [
    ("status", "/api/status", FAST),
    ("jobs", "/api/jobs?limit=50", FAST),
    ("transfers", "/api/transfers", FAST),
    ("library", "/api/library?limit=50", SLOW),
    ("series", "/api/series?limit=50", SLOW),
    ("indexers", "/api/indexers", SLOW),
    ("feeds", "/api/feeds", SLOW),
    ("irc", "/api/irc", SLOW),
    ("requesters", "/api/requesters", SLOW),
    ("stats", "/api/stats", SLOW),
];
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// What a socket pushes for one topic.
enum Watch {
    /// A route read again every `every`, sent when its reply changed.
    Route {
        path: String,
        every: Duration,
        due: Instant,
        last: Option<String>,
    },
    /// The records written to the log from the subscription on, each once,
    /// with what the log takes on disk.
    Log { cursor: u64 },
    /// Every transfer as a row of the transfer table: all of them first,
    /// then every `FAST` only the rows that changed and those that left.
    Rows { due: Instant, sent: Sent },
}

/// The transfer rows a socket sent, to send next only what changed.
#[derive(Default)]
struct Sent {
    started: bool,
    /// Each row as last sent, by transfer identity.
    rows: BTreeMap<String, String>,
    /// The counts and speeds over every transfer, as last sent.
    totals: Option<String>,
    error: Option<String>,
}

/// Bytes of rows in one message: what changed at once, such as every row of
/// a first push, goes in as many messages as it takes.
const ROWS_BUDGET: usize = MAX_MESSAGE / 2;
/// The fields of the transfer table that hold over every transfer.
const TOTALS: [&str; 6] = [
    "total",
    "truncated",
    "counts",
    "down_bps",
    "up_bps",
    "free_bytes",
];

/// The messages that bring a page from what `sent` holds to `table`, the
/// reply of `GET /api/transfers/rows`. The first message of a first push
/// says `reset`: the page then forgets the rows it held. The last says
/// `done`, with the identities that left and the counts and speeds over
/// every transfer. Nothing is sent when nothing changed.
fn row_messages(name: &str, table: &Value, sent: &mut Sent, budget: usize) -> Vec<String> {
    let reset = !sent.started;
    let mut rows = BTreeMap::new();
    let mut changed = Vec::new();
    let listed = table.get("rows").and_then(Value::as_array);
    for row in listed.unwrap_or_default() {
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        let text = json::stringify(row);
        if reset || sent.rows.get(id) != Some(&text) {
            changed.push(text.clone());
        }
        rows.insert(id.to_owned(), text);
    }
    let removed: Vec<Value> = sent
        .rows
        .keys()
        .filter(|id| !rows.contains_key(*id))
        .map(|id| Value::String(id.clone()))
        .collect();
    let mut totals = Value::object();
    for key in TOTALS {
        totals.insert(key, table.get(key).cloned().unwrap_or(Value::Null));
    }
    let totals_text = json::stringify(&totals);
    let same = sent.totals.as_deref() == Some(totals_text.as_str());
    if !reset && changed.is_empty() && removed.is_empty() && same {
        return Vec::new();
    }
    let mut chunks = vec![Vec::new()];
    let mut bytes = 0;
    for text in changed {
        if bytes > 0 && bytes + text.len() > budget {
            chunks.push(Vec::new());
            bytes = 0;
        }
        bytes += text.len() + 1;
        if let Some(chunk) = chunks.last_mut() {
            chunk.push(text);
        }
    }
    let last = chunks.len() - 1;
    let mut messages = Vec::with_capacity(chunks.len());
    for (at, chunk) in chunks.into_iter().enumerate() {
        let mut rest = if at == last {
            totals.clone()
        } else {
            Value::object()
        };
        rest.insert("reset", reset && at == 0);
        rest.insert("done", at == last);
        if at == last {
            rest.insert("removed", Value::Array(removed.clone()));
        }
        let rest = json::stringify(&rest);
        let rest = rest.strip_prefix('{').unwrap_or(&rest);
        let rows = chunk.join(",");
        messages.push(format!(
            "{{\"topic\":\"{name}\",\"status\":200,\"data\":{{\"rows\":[{rows}],{rest}}}"
        ));
    }
    sent.started = true;
    sent.rows = rows;
    sent.totals = Some(totals_text);
    sent.error = None;
    messages
}

/// A fixed topic, `transfer:ID` for the details of one native transfer,
/// `transfer-rows` for the transfer table, or `logs` for the log as it is
/// written.
fn topic(name: &str) -> Option<Watch> {
    let route = |path: String, every| Watch::Route {
        path,
        every,
        due: Instant::now(),
        last: None,
    };
    if let Some((_, path, every)) = TOPICS.iter().find(|(topic, _, _)| *topic == name) {
        return Some(route((*path).to_owned(), *every));
    }
    if name == "logs" {
        return Some(Watch::Log {
            cursor: logs::cursor(),
        });
    }
    if name == "transfer-rows" {
        return Some(Watch::Rows {
            due: Instant::now(),
            sent: Sent::default(),
        });
    }
    let id = name.strip_prefix("transfer:")?;
    ([40, 64].contains(&id.len()) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| route(format!("/api/transfers/{id}"), FAST))
}

pub type Route = fn(&Arc<Engine>, &str, &str, &[u8]) -> Result<(u16, Value)>;

/// Holds one of the `MAX_SOCKETS` slots until dropped.
pub struct Slot;
impl Slot {
    pub fn take() -> Option<Self> {
        OPEN.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_SOCKETS).then_some(n + 1)
        })
        .ok()
        .map(|_| Self)
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `Sec-WebSocket-Accept` for a valid client key.
pub fn accept_key(key: &str) -> String {
    base64(&sha1(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ))
}

/// A client key is the base64 form of 16 bytes: 22 characters and `==`.
pub fn valid_key(key: &str) -> bool {
    key.len() == 24
        && key.ends_with("==")
        && key[..22]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

/// Whether the client offers the Mynou subprotocol.
pub fn offers_subprotocol(header: &str) -> bool {
    header.split(',').any(|item| item.trim() == SUBPROTOCOL)
}

/// The origin must name the same authority the request was sent to.
pub fn same_origin(origin: &str, host: &str) -> bool {
    origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
}

pub fn encode(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        n if n < 126 => frame.push(n as u8),
        n if n <= 65_535 => {
            frame.push(126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            frame.push(127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    frame
}

#[derive(Debug, PartialEq)]
pub enum Frame {
    Text(String),
    Ping(Vec<u8>),
    Pong,
    Close,
}

/// Removes one complete client frame from `buffer`; `Ok(None)` waits for more.
pub fn decode(buffer: &mut Vec<u8>) -> Result<Option<Frame>> {
    if buffer.len() < 2 {
        return Ok(None);
    }
    let (b0, b1) = (buffer[0], buffer[1]);
    if b0 & 0x70 != 0 {
        return Err("reserved bits are not supported".into());
    }
    if b0 & 0x80 == 0 {
        return Err("fragmented messages are not supported".into());
    }
    if b1 & 0x80 == 0 {
        return Err("client frames must be masked".into());
    }
    let opcode = b0 & 0x0f;
    let (length, header) = match b1 & 0x7f {
        126 if buffer.len() >= 4 => (usize::from(u16::from_be_bytes([buffer[2], buffer[3]])), 4),
        127 if buffer.len() >= 10 => {
            let n = u64::from_be_bytes(buffer[2..10].try_into().map_err(|_| "bad length")?);
            (usize::try_from(n).unwrap_or(usize::MAX), 10)
        }
        126 | 127 => return Ok(None),
        n => (usize::from(n), 2),
    };
    if length > MAX_CLIENT_FRAME || opcode >= 8 && length > 125 {
        return Err("frame is too large".into());
    }
    if buffer.len() < header + 4 + length {
        return Ok(None);
    }
    let mask = [
        buffer[header],
        buffer[header + 1],
        buffer[header + 2],
        buffer[header + 3],
    ];
    let payload: Vec<u8> = buffer[header + 4..header + 4 + length]
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i % 4])
        .collect();
    buffer.drain(..header + 4 + length);
    match opcode {
        1 => Ok(Some(Frame::Text(
            String::from_utf8(payload).map_err(|_| "text frames must be UTF-8")?,
        ))),
        8 => Ok(Some(Frame::Close)),
        9 => Ok(Some(Frame::Ping(payload))),
        10 => Ok(Some(Frame::Pong)),
        _ => Err("unsupported frame type".into()),
    }
}

fn send(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> Result<()> {
    crate::server::write_within(
        stream,
        &encode(opcode, payload),
        Instant::now() + WRITE_LIMIT,
    )
}

fn reply(id: &Value, status: u16, body: &str) -> String {
    format!(
        "{{\"id\":{},\"status\":{status},\"body\":{body}}}",
        json::stringify(id)
    )
}

fn failure(message: &str) -> String {
    let mut v = Value::object();
    v.insert("error", message);
    json::stringify(&v)
}

/// Runs one call and returns the response text.
fn call(engine: &Arc<Engine>, route: Route, message: &Value) -> String {
    let id = match message.get("id") {
        Some(id @ Value::Number(_)) => id.clone(),
        _ => return reply(&Value::Null, 400, &failure("id must be a number")),
    };
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let path = message.get("path").and_then(Value::as_str).unwrap_or("");
    let bare = path.split('?').next().unwrap_or("");
    if !matches!(method, "GET" | "POST")
        || !path.starts_with("/api/")
        || path.len() > 4096
        || path
            .bytes()
            .any(|b| b < 33 || b == 127 || b == b'#' || b == b'\\')
        || bare == "/api/shutdown"
    {
        return reply(
            &id,
            400,
            &failure("This call is not available over the socket"),
        );
    }
    let body = match message.get("body") {
        None | Some(Value::Null) => Vec::new(),
        Some(v @ Value::Object(_)) => json::stringify(v).into_bytes(),
        Some(_) => return reply(&id, 400, &failure("body must be an object")),
    };
    if method == "GET" && !body.is_empty() {
        return reply(&id, 400, &failure("GET calls have no body"));
    }
    let (status, value) = route(engine, method, path, &body)
        .unwrap_or_else(|e| (crate::storage::status(&e), crate::storage::failure(&e)));
    reply(&id, status, &json::stringify(&value))
}

/// Serves an upgraded socket until it closes, errors, the engine stops or
/// the client is no longer `admitted`: a session that expired, or that a new
/// password ended, closes the socket too.
pub fn serve(
    stream: &mut TcpStream,
    engine: &Arc<Engine>,
    route: Route,
    admitted: &dyn Fn() -> bool,
) -> Result<()> {
    stream
        .set_read_timeout(Some(TICK))
        .map_err(|e| e.to_string())?;
    let mut watches: BTreeMap<String, Watch> = BTreeMap::new();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut heard = Instant::now();
    let mut pinged = Instant::now();
    loop {
        if engine.stopped.load(Ordering::Acquire) {
            return send(stream, 8, &1001u16.to_be_bytes());
        }
        if !admitted() {
            // 1008: policy violation. The page asks for the password again.
            return send(stream, 8, &1008u16.to_be_bytes());
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.to_string()),
        }
        loop {
            let frame = match decode(&mut buffer) {
                Ok(Some(frame)) => {
                    // Only a complete frame counts as life: a trickled
                    // partial frame cannot hold a slot past the idle limit.
                    heard = Instant::now();
                    frame
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = send(stream, 8, &1002u16.to_be_bytes());
                    return Err(e);
                }
            };
            match frame {
                Frame::Close => return send(stream, 8, &1000u16.to_be_bytes()),
                Frame::Ping(data) => send(stream, 10, &data)?,
                Frame::Pong => {}
                Frame::Text(text) => {
                    let message = match json::parse(&text) {
                        Ok(v) => v,
                        Err(_) => {
                            send(
                                stream,
                                1,
                                reply(&Value::Null, 400, &failure("Invalid JSON")).as_bytes(),
                            )?;
                            continue;
                        }
                    };
                    if let Some(topics) = message.get("subscribe") {
                        let names = topics.as_array().filter(|a| a.len() <= MAX_TOPICS);
                        let names: Option<Vec<&str>> =
                            names.and_then(|a| a.iter().map(Value::as_str).collect());
                        let wanted: Option<Vec<_>> = names.and_then(|names| {
                            names.iter().map(|n| Some((*n, topic(n)?))).collect()
                        });
                        match wanted {
                            Some(wanted) => {
                                watches.retain(|name, _| wanted.iter().any(|(t, _)| t == name));
                                // A topic already pushed keeps its place.
                                for (name, watch) in wanted {
                                    watches.entry(name.to_owned()).or_insert(watch);
                                }
                            }
                            None => send(
                                stream,
                                1,
                                reply(&Value::Null, 400, &failure("Unknown topic")).as_bytes(),
                            )?,
                        }
                    } else {
                        let response = call(engine, route, &message);
                        if response.len() > MAX_MESSAGE {
                            let id = message.get("id").cloned().unwrap_or(Value::Null);
                            send(
                                stream,
                                1,
                                reply(&id, 413, &failure("Response is too large")).as_bytes(),
                            )?;
                        } else {
                            send(stream, 1, response.as_bytes())?;
                        }
                    }
                }
            }
        }
        let now = Instant::now();
        for (name, watch) in &mut watches {
            match watch {
                Watch::Route {
                    path,
                    every,
                    due,
                    last,
                } => {
                    if now < *due {
                        continue;
                    }
                    *due = now + *every;
                    let (status, body) = match route(engine, "GET", path, &[]) {
                        Ok((status, value)) => (status, json::stringify(&value)),
                        Err(e) => (400, failure(&e)),
                    };
                    let text =
                        format!("{{\"topic\":\"{name}\",\"status\":{status},\"data\":{body}}}");
                    if last.as_deref() != Some(text.as_str()) && text.len() <= MAX_MESSAGE {
                        send(stream, 1, text.as_bytes())?;
                        *last = Some(text);
                    }
                }
                Watch::Log { cursor } => {
                    if logs::cursor() == *cursor {
                        continue;
                    }
                    let (entries, next, missed) = logs::written_since(*cursor);
                    *cursor = next;
                    // Every level goes: the page counts them all and filters.
                    let dir = logs::directory(&engine.config().data_dir);
                    let mut data = Value::object();
                    data.insert("entries", Value::Array(entries));
                    data.insert("missed", Value::Number(missed as f64));
                    data.insert("bytes", Value::Number(logs::size(&dir) as f64));
                    data.insert("dropped", Value::Number(logs::dropped() as f64));
                    data.insert("archive", logs::archive_usage(&dir));
                    let text = format!(
                        "{{\"topic\":\"{name}\",\"status\":200,\"data\":{}}}",
                        json::stringify(&data)
                    );
                    // The memory kept is far below a message: this never skips.
                    if text.len() <= MAX_MESSAGE {
                        send(stream, 1, text.as_bytes())?;
                    }
                }
                Watch::Rows { due, sent } => {
                    if now < *due {
                        continue;
                    }
                    *due = now + FAST;
                    let query = crate::torrent::rows::RowQuery::default();
                    let messages = match engine.transfer_rows(&query) {
                        Ok(table) => row_messages(name, &table, sent, ROWS_BUDGET),
                        Err(e) if sent.error.as_deref() == Some(e.as_str()) => Vec::new(),
                        Err(e) => {
                            let text = format!(
                                "{{\"topic\":\"{name}\",\"status\":{},\"data\":{}}}",
                                crate::storage::status(&e),
                                json::stringify(&crate::storage::failure(&e))
                            );
                            // Rows sent again in full once the table is back.
                            *sent = Sent {
                                error: Some(e),
                                ..Sent::default()
                            };
                            vec![text]
                        }
                    };
                    for text in messages.iter().filter(|text| text.len() <= MAX_MESSAGE) {
                        send(stream, 1, text.as_bytes())?;
                    }
                }
            }
        }
        if now.duration_since(heard) > IDLE_LIMIT {
            return send(stream, 8, &1001u16.to_be_bytes());
        }
        if now.duration_since(pinged) > PING_EVERY {
            pinged = now;
            send(stream, 9, b"")?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
        let mask = [1u8, 2, 3, 4];
        let mut frame = vec![if fin { 0x80 } else { 0 } | opcode];
        match payload.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n <= 65_535 => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        frame
    }

    #[test]
    fn rfc_6455_accept_key() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert!(valid_key("dGhlIHNhbXBsZSBub25jZQ=="));
        assert!(!valid_key("short"));
    }

    #[test]
    fn text_frames_of_every_length_class_decode() {
        for len in [0usize, 5, 125, 126, 300, 65_535] {
            let text = "x".repeat(len);
            let mut buffer = masked(1, true, text.as_bytes());
            assert_eq!(decode(&mut buffer).unwrap(), Some(Frame::Text(text)));
            assert!(buffer.is_empty());
        }
    }

    #[test]
    fn partial_frames_wait_and_pipelined_frames_split() {
        let whole = masked(1, true, b"hello");
        let mut buffer = whole[..whole.len() - 1].to_vec();
        assert_eq!(decode(&mut buffer).unwrap(), None);
        buffer.extend_from_slice(&whole[whole.len() - 1..]);
        buffer.extend_from_slice(&masked(9, true, b"p"));
        assert_eq!(
            decode(&mut buffer).unwrap(),
            Some(Frame::Text("hello".into()))
        );
        assert_eq!(
            decode(&mut buffer).unwrap(),
            Some(Frame::Ping(b"p".to_vec()))
        );
    }

    #[test]
    fn protocol_violations_are_errors() {
        let mut unmasked = vec![0x81, 0x01, b'x'];
        assert!(decode(&mut unmasked).is_err());
        assert!(decode(&mut masked(1, false, b"x")).is_err());
        assert!(decode(&mut masked(1, true, &vec![b'x'; 65_537])).is_err());
        assert!(decode(&mut masked(9, true, &[0; 126])).is_err());
        assert!(decode(&mut masked(2, true, b"x")).is_err());
        assert!(decode(&mut masked(1, true, &[0xff, 0xfe])).is_err());
        let mut reserved = masked(1, true, b"x");
        reserved[0] |= 0x40;
        assert!(decode(&mut reserved).is_err());
    }

    #[test]
    fn server_frames_use_the_shortest_length() {
        assert_eq!(encode(1, b"hi"), [0x81, 2, b'h', b'i']);
        assert_eq!(&encode(1, &[0; 126])[..4], &[0x81, 126, 0, 126]);
        assert_eq!(&encode(1, &vec![0; 70_000])[..2], &[0x81, 127]);
    }

    #[test]
    fn the_subprotocol_must_be_offered() {
        assert!(offers_subprotocol("mynou.v1"));
        assert!(offers_subprotocol("other, mynou.v1"));
        assert!(!offers_subprotocol(""));
        assert!(!offers_subprotocol("mynou.v2"));
    }

    fn rows_table(rows: &[(&str, u32)], up: u32) -> Value {
        let mut list = Vec::new();
        for (id, speed) in rows {
            let mut row = Value::object();
            row.insert("id", *id);
            row.insert("up_bps", *speed);
            list.push(row);
        }
        let mut table = Value::object();
        table.insert("rows", Value::Array(list));
        table.insert("total", rows.len() as u32);
        table.insert("up_bps", up);
        table
    }

    /// What a message of the transfer table says.
    struct Delta {
        reset: bool,
        done: bool,
        rows: Vec<String>,
        removed: Vec<String>,
        total: Option<u64>,
        up: Option<u64>,
    }

    fn delta(text: &str) -> Delta {
        let message = json::parse(text).unwrap();
        assert_eq!(message.get("topic").and_then(Value::as_str), Some("rows"));
        assert_eq!(message.get("status").and_then(Value::as_u64), Some(200));
        let content = message.get("data").cloned().unwrap();
        let flag = |key: &str| content.get(key).and_then(Value::as_bool).unwrap();
        let list = |key: &str| -> Vec<String> {
            let values = content.get(key).and_then(Value::as_array);
            let ids = values.unwrap_or_default().iter();
            ids.filter_map(|value| value.get("id").unwrap_or(value).as_str())
                .map(str::to_owned)
                .collect()
        };
        Delta {
            reset: flag("reset"),
            done: flag("done"),
            rows: list("rows"),
            removed: list("removed"),
            total: content.get("total").and_then(Value::as_u64),
            up: content.get("up_bps").and_then(Value::as_u64),
        }
    }

    #[test]
    fn transfer_rows_go_whole_then_only_as_they_change() {
        let mut sent = Sent::default();
        let all = rows_table(&[("a", 1), ("b", 2), ("c", 3)], 6);
        let first = row_messages("rows", &all, &mut sent, 1_000);
        assert_eq!(first.len(), 1);
        let first = delta(&first[0]);
        assert!(first.reset && first.done);
        assert_eq!(first.rows, ["a", "b", "c"]);
        assert!(first.removed.is_empty());
        assert_eq!(first.total, Some(3));
        // Nothing changed: nothing goes.
        assert!(row_messages("rows", &all, &mut sent, 1_000).is_empty());
        // A row changed and another left.
        let fewer = rows_table(&[("a", 1), ("b", 5)], 6);
        let next = delta(&row_messages("rows", &fewer, &mut sent, 1_000)[0]);
        assert!(!next.reset && next.done);
        assert_eq!(next.rows, ["b"]);
        assert_eq!(next.removed, ["c"]);
        assert_eq!(next.total, Some(2));
        // Only the speed over every transfer changed.
        let faster = rows_table(&[("a", 1), ("b", 5)], 7);
        let next = delta(&row_messages("rows", &faster, &mut sent, 1_000)[0]);
        assert!(next.rows.is_empty() && next.removed.is_empty());
        assert_eq!(next.up, Some(7));
        // A first push beyond the budget is split: reset first, done last.
        let mut fresh = Sent::default();
        let split = row_messages("rows", &faster, &mut fresh, 10);
        assert_eq!(split.len(), 2);
        let (head, tail) = (delta(&split[0]), delta(&split[1]));
        assert!(head.reset && !head.done && !tail.reset && tail.done);
        assert_eq!((head.rows, head.total), (vec!["a".into()], None));
        assert_eq!((tail.rows, tail.total), (vec!["b".into()], Some(2)));
    }

    #[test]
    fn origin_must_match_the_host() {
        assert!(same_origin("http://127.0.0.1:8787", "127.0.0.1:8787"));
        assert!(!same_origin("http://evil.example", "127.0.0.1:8787"));
        assert!(!same_origin("null", "127.0.0.1:8787"));
    }
}
