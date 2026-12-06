use super::transport::Network;
use crate::{Result, bencode::Value, net::NetworkDatagram};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub fn decode_peers(data: &[u8], ipv6: bool) -> Result<Vec<SocketAddr>> {
    let width = if ipv6 { 18 } else { 6 };
    if !data.len().is_multiple_of(width) || data.len() / width > 10_000 {
        return Err("Invalid compact peer list".into());
    }
    let mut out = Vec::new();
    for p in data.chunks_exact(width) {
        let ip = if ipv6 {
            let mut a = [0; 16];
            a.copy_from_slice(&p[..16]);
            IpAddr::V6(Ipv6Addr::from(a))
        } else {
            IpAddr::V4(Ipv4Addr::new(p[0], p[1], p[2], p[3]))
        };
        let port = u16::from_be_bytes([p[width - 2], p[width - 1]]);
        if port != 0 && !ip.is_unspecified() && !ip.is_multicast() {
            out.push(SocketAddr::new(ip, port));
        }
    }
    Ok(out)
}
fn dict(items: &[(&[u8], Value)]) -> Value {
    Value::Dict(items.iter().map(|(k, v)| (k.to_vec(), v.clone())).collect())
}
fn value_bytes(v: Option<&Value>) -> Option<&[u8]> {
    match v {
        Some(Value::Bytes(b)) => Some(b),
        _ => None,
    }
}
fn field<'a>(v: &'a Value, k: &[u8]) -> Option<&'a Value> {
    match v {
        Value::Dict(d) => d.get(k),
        _ => None,
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackerEvent {
    None,
    Started,
    Completed,
    Stopped,
}

impl TrackerEvent {
    fn query_name(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Started => Some("started"),
            Self::Completed => Some("completed"),
            Self::Stopped => Some("stopped"),
        }
    }
    fn udp_code(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Completed => 1,
            Self::Started => 2,
            Self::Stopped => 3,
        }
    }
}

pub struct TrackerRequest<'a> {
    pub hash: &'a [u8; 20],
    pub peer_id: &'a [u8; 20],
    /// The `User-Agent` of an HTTP announce; `None` sends Mynou's own.
    pub user_agent: Option<&'a str>,
    pub port: u16,
    pub left: u64,
    pub uploaded: u64,
    pub downloaded: u64,
    pub event: TrackerEvent,
}

#[derive(Clone, Debug)]
pub struct TrackerReply {
    pub peers: Vec<SocketAddr>,
    pub interval: Duration,
    /// The shortest wait the tracker allows between announces, when it said.
    pub min_interval: Option<Duration>,
    /// Swarm counts the tracker reported, when it did.
    pub seeders: Option<u64>,
    pub leechers: Option<u64>,
    /// The tracker's `warning message`, made safe by [`tracker_text`].
    pub warning: Option<String>,
}

/// How a refusal from the tracker itself starts. Its reason, when the tracker
/// gave one, follows after a colon.
pub const ANNOUNCE_REFUSED: &str = "Tracker rejected announcement";
pub const REQUEST_REFUSED: &str = "Tracker rejected request";
pub const UDP_REFUSED: &str = "UDP tracker rejected announcement";

/// Whether an announce error is the tracker's own refusal rather than a
/// network failure: only the tracker's owner can act on it.
pub fn refused(error: &str) -> bool {
    [ANNOUNCE_REFUSED, REQUEST_REFUSED, UDP_REFUSED]
        .iter()
        .any(|prefix| error.starts_with(prefix))
}

fn with_reason(prefix: &str, reason: Option<String>) -> String {
    match reason {
        Some(reason) => format!("{prefix}: {reason}"),
        None => prefix.to_owned(),
    }
}

/// The most of a tracker's own text kept, in bytes.
const TRACKER_TEXT: usize = 160;

/// A tracker's own words (a `failure reason`, a `warning message`, a UDP
/// error) made safe to show and log: printable, on one line, bounded, and
/// without anything that could be a credential. Trackers sometimes quote the
/// announce URL or the passkey, so a word that holds a URL, a query, a
/// key-like run or a part of the announce URL is replaced. `None` when nothing
/// printable is left.
pub(crate) fn tracker_text(raw: &[u8], url: &str) -> Option<String> {
    const MORE: &str = "...";
    let secrets = url_secrets(url);
    let text = String::from_utf8_lossy(raw);
    let mut out = String::new();
    for word in text.split(|c: char| c.is_whitespace() || c.is_control()) {
        let word: String = word.chars().filter(|c| !invisible(*c)).collect();
        if word.is_empty() {
            continue;
        }
        let word = if sensitive(&word, &secrets) {
            crate::logs::REDACTED
        } else {
            word.as_str()
        };
        let used = out.len() + usize::from(!out.is_empty());
        if used + word.len() > TRACKER_TEXT {
            // Cut an ordinary word at a character boundary; never a hidden one.
            let room = TRACKER_TEXT.saturating_sub(used + MORE.len());
            let end = word.floor_char_boundary(room);
            if word != crate::logs::REDACTED && end > 0 {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&word[..end]);
            }
            out.push_str(MORE);
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    (!out.is_empty()).then_some(out)
}

/// The text of a tracker's `key`, made safe by [`tracker_text`].
fn text_of(value: &Value, key: &[u8], url: &str) -> Option<String> {
    tracker_text(value_bytes(field(value, key))?, url)
}

/// Format characters that print nothing but can reorder or hide text.
const INVISIBLE: [(char, char); 8] = [
    ('\u{ad}', '\u{ad}'),
    ('\u{61c}', '\u{61c}'),
    ('\u{180e}', '\u{180e}'),
    ('\u{200b}', '\u{200f}'),
    ('\u{202a}', '\u{202e}'),
    ('\u{2060}', '\u{206f}'),
    ('\u{feff}', '\u{feff}'),
    ('\u{fff9}', '\u{fffb}'),
];

fn invisible(c: char) -> bool {
    INVISIBLE.iter().any(|&(a, b)| (a..=b).contains(&c))
}

/// Parts of the announce URL that may be a credential: user information,
/// path segments and query values that are not plain words like `announce`.
fn url_secrets(url: &str) -> Vec<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let start = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, rest) = rest.split_at(start);
    let user = authority.rsplit_once('@').map_or("", |(user, _)| user);
    user.split(':')
        .chain(rest.split(['/', '?', '&', '=', '#', ';', ':']))
        .filter(|part| part.len() >= 6 && !plain(part))
        .map(str::to_ascii_lowercase)
        .collect()
}

/// A lower-case word such as `announce`, as opposed to a key.
fn plain(part: &str) -> bool {
    let word = |b: u8| b.is_ascii_lowercase() || b"._-".contains(&b);
    part.bytes().all(word)
}

/// Whether a word of a tracker's text could carry a credential.
fn sensitive(word: &str, secrets: &[String]) -> bool {
    let lower = word.to_ascii_lowercase();
    // A question mark ends a question; inside a word it starts a query.
    let ending: &[char] = &['?', '!', '.', ',', ';', ':', ')', ']', '"', '\''];
    let query = word.trim_end_matches(ending).contains('?');
    lower.contains("://")
        || lower.contains("magnet:")
        || lower.contains("authorization:")
        || word.contains('=')
        || query
        || word.split(|c: char| !key_char(c)).any(key_like)
        || secrets.iter().any(|s| lower.contains(s.as_str()))
}

fn key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// A run long enough to be a passkey or token: letters and digits mixed, or a
/// long hexadecimal string.
fn key_like(run: &str) -> bool {
    let digits = run.bytes().any(|b| b.is_ascii_digit());
    let letters = run.bytes().any(|b| b.is_ascii_alphabetic());
    let hex = run.bytes().all(|b| b.is_ascii_hexdigit());
    (run.len() >= 16 && digits && letters) || (run.len() >= 32 && hex)
}

pub const DEFAULT_TRACKER_INTERVAL: Duration = Duration::from_secs(1800);

fn bounded_interval(seconds: u64) -> Duration {
    Duration::from_secs(seconds.clamp(30, 86_400))
}

fn session_key(request: &TrackerRequest<'_>) -> u32 {
    // The random peer ID is stable during one Client lifetime; combine it with
    // the swarm identity so HTTP and UDP announcements retain the same key.
    let mut material = [0u8; 40];
    material[..20].copy_from_slice(request.peer_id);
    material[20..].copy_from_slice(request.hash);
    let digest = crate::crypto::sha256(&material);
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
}

pub fn query_url(url: &str, request: &TrackerRequest<'_>) -> String {
    fn escape(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 3);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
        out
    }
    let url = url.split('#').next().unwrap_or(url);
    let separator = if url.ends_with(['?', '&']) {
        ""
    } else if url.contains('?') {
        "&"
    } else {
        "?"
    };
    let mut query = format!(
        "{url}{separator}info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant=100",
        escape(request.hash),
        escape(request.peer_id),
        request.port,
        request.uploaded,
        request.downloaded,
        request.left,
    );
    use std::fmt::Write;
    let _ = write!(query, "&key={:08X}", session_key(request));
    if let Some(event) = request.event.query_name() {
        query.push_str("&event=");
        query.push_str(event);
    }
    query
}

/// Why an announcement failed, and the wait the tracker asked for before the
/// next one, when it said.
#[derive(Debug)]
pub struct Refusal {
    pub error: String,
    pub retry: Option<Duration>,
}
impl From<String> for Refusal {
    fn from(error: String) -> Self {
        Self { error, retry: None }
    }
}
impl From<&str> for Refusal {
    fn from(error: &str) -> Self {
        error.to_owned().into()
    }
}

/// The wait a refusing tracker asked for: BEP 31's `retry in` (minutes, or
/// `never`), else its `min interval` (seconds).
fn retry_hint(value: &Value) -> Option<Duration> {
    let seconds = match (field(value, b"retry in"), field(value, b"min interval")) {
        (Some(Value::Int(minutes)), _) => u64::try_from(*minutes).ok()?.saturating_mul(60),
        // As late as an interval may be.
        (Some(Value::Bytes(word)), _) if word == b"never" => u64::MAX,
        (_, Some(Value::Int(seconds))) => u64::try_from(*seconds).ok()?,
        _ => return None,
    };
    Some(bounded_interval(seconds))
}

/// An HTTP `Retry-After` in seconds, as a busy tracker may send.
fn retry_after(response: &crate::net::Response) -> Option<Duration> {
    let seconds = response
        .headers
        .get("retry-after")?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(bounded_interval(seconds))
}

pub fn tracker(
    network: &dyn Network,
    url: &str,
    request: &TrackerRequest<'_>,
) -> std::result::Result<TrackerReply, Refusal> {
    announce_before(
        network,
        url,
        request,
        Instant::now() + Duration::from_secs(8),
    )
}

pub fn tracker_before(
    network: &dyn Network,
    url: &str,
    request: &TrackerRequest<'_>,
    deadline: Instant,
) -> Result<TrackerReply> {
    announce_before(network, url, request, deadline).map_err(|refusal| refusal.error)
}

fn announce_before(
    network: &dyn Network,
    url: &str,
    request: &TrackerRequest<'_>,
    deadline: Instant,
) -> std::result::Result<TrackerReply, Refusal> {
    if url.len() > 8192 || url.chars().any(char::is_control) {
        return Err("Tracker URL is too long or contains control characters".into());
    }
    if request.port == 0 {
        return Err("Tracker announcement cannot use port zero".into());
    }
    if url.starts_with("udp://") {
        return udp_tracker(network, url, request, deadline).map_err(Refusal::from);
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("Unsupported tracker protocol".into());
    }
    let mut client = network
        .http()
        .with_timeout(
            deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or("Tracker deadline exceeded")?
                .min(Duration::from_secs(5)),
        )
        .with_max_body(1024 * 1024);
    if let Some(agent) = request.user_agent {
        client = client.with_user_agent(agent);
    }
    let response = client.get(&query_url(url, request))?;
    if response.status != 200 {
        // Some trackers explain a refusal in a bencoded body, as for a 200.
        let body = crate::bencode::parse_lenient(&response.body).ok();
        let reason = body
            .as_ref()
            .and_then(|value| text_of(value, b"failure reason", url));
        let retry = body
            .as_ref()
            .and_then(retry_hint)
            .or_else(|| retry_after(&response));
        let refused = format!("{REQUEST_REFUSED} (HTTP {})", response.status);
        let error = with_reason(&refused, reason);
        return Err(Refusal { error, retry });
    }
    // A reply is never hashed, and some trackers write its keys in any order.
    let value = crate::bencode::parse_lenient(&response.body)?;
    let retry = retry_hint(&value);
    let reply = parse_tracker_reply(&value, url);
    reply.map_err(|error| Refusal { error, retry })
}

/// A tracker's reply; `url` is the announce URL, whose credentials its text
/// must not repeat.
fn parse_tracker_reply(value: &Value, url: &str) -> Result<TrackerReply> {
    if !matches!(value, Value::Dict(_)) {
        return Err("Tracker response must be a dictionary".into());
    }
    if field(value, b"failure reason").is_some() {
        let reason = text_of(value, b"failure reason", url);
        return Err(with_reason(ANNOUNCE_REFUSED, reason));
    }
    let seconds = |key: &[u8]| -> Result<Option<u64>> {
        match field(value, key) {
            Some(Value::Int(n)) => u64::try_from(*n)
                .map(Some)
                .map_err(|_| "Negative tracker interval".into()),
            Some(_) => Err("Invalid tracker interval".into()),
            None => Ok(None),
        }
    };
    let interval = seconds(b"interval")?.unwrap_or(DEFAULT_TRACKER_INTERVAL.as_secs());
    let min_interval = seconds(b"min interval")?;
    let interval = bounded_interval(interval.max(min_interval.unwrap_or(0)));
    let mut peers = Vec::new();
    if let Some(p) = value_bytes(field(value, b"peers")) {
        peers.extend(decode_peers(p, false)?);
    } else if let Some(Value::List(list)) = field(value, b"peers") {
        if list.len() > 10_000 {
            return Err("Too many tracker peers".into());
        }
        for p in list {
            let ip = value_bytes(field(p, b"ip"))
                .and_then(|v| std::str::from_utf8(v).ok())
                .and_then(|v| v.parse::<IpAddr>().ok());
            let port = match field(p, b"port") {
                Some(Value::Int(n)) => u16::try_from(*n).ok(),
                _ => None,
            };
            if let (Some(ip), Some(port)) = (ip, port)
                && port != 0
                && !ip.is_unspecified()
                && !ip.is_multicast()
            {
                peers.push(SocketAddr::new(ip, port));
            }
        }
    } else if field(value, b"peers").is_some() {
        return Err("Invalid tracker peer list".into());
    }
    if let Some(p) = value_bytes(field(value, b"peers6")) {
        peers.extend(decode_peers(p, true)?);
    } else if field(value, b"peers6").is_some() {
        return Err("Invalid tracker IPv6 peer list".into());
    }
    peers.sort_unstable();
    peers.dedup();
    // Counts are informative only: a malformed one is ignored, not an error.
    let count = |key: &[u8]| match field(value, key) {
        Some(Value::Int(n)) => u64::try_from(*n).ok(),
        _ => None,
    };
    Ok(TrackerReply {
        peers,
        interval,
        min_interval: min_interval.map(bounded_interval),
        seeders: count(b"complete"),
        leechers: count(b"incomplete"),
        warning: text_of(value, b"warning message", url),
    })
}

fn nonce() -> Result<u32> {
    Ok(u32::from_be_bytes(crate::crypto::random_bytes::<4>()?))
}
fn udp_exchange(
    socket: &dyn NetworkDatagram,
    address: SocketAddr,
    packet: &[u8],
    action: u32,
    tx: u32,
    url: &str,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let mut buf = [0; 65_507];
    for _ in 0..2 {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or("Tracker deadline exceeded")?;
        socket
            .set_read_timeout(Some(remaining.min(Duration::from_secs(2))))
            .map_err(|_| "Could not configure UDP timeout")?;
        socket
            .set_write_timeout(Some(remaining.min(Duration::from_secs(2))))
            .map_err(|_| "Could not configure UDP timeout")?;
        socket
            .send_to(packet, address)
            .map_err(|_| "Could not send UDP tracker request")?;
        match socket.recv_from(&mut buf) {
            Ok((n, from)) if from == address && n >= 8 && buf[4..8] == tx.to_be_bytes() => {
                if u32::from_be_bytes(buf[..4].try_into().map_err(|_| "Invalid UDP response")?) == 3
                {
                    return Err(with_reason(UDP_REFUSED, tracker_text(&buf[8..n], url)));
                }
                if buf[..4] != action.to_be_bytes() {
                    return Err("Unexpected UDP tracker response".into());
                }
                return Ok(buf[..n].to_vec());
            }
            Ok(_) => continue,
            Err(_) => continue,
        }
    }
    Err("UDP tracker did not respond".into())
}
fn udp_tracker(
    network: &dyn Network,
    url: &str,
    request: &TrackerRequest<'_>,
    deadline: Instant,
) -> Result<TrackerReply> {
    let rest = url.strip_prefix("udp://").ok_or("Invalid UDP tracker")?;
    let authority = rest.split('/').next().ok_or("Invalid UDP tracker")?;
    if authority.contains('@') {
        return Err("Invalid UDP tracker address".into());
    }
    let address = network
        .resolve(authority, deadline)
        .map_err(|_| "Could not resolve tracker address")?
        .into_iter()
        .next()
        .ok_or("Tracker has no address")?;
    let socket = network.datagram(address.is_ipv6())?;
    udp_announce(&*socket, address, url, request, deadline)
}

fn udp_announce(
    socket: &dyn NetworkDatagram,
    address: SocketAddr,
    url: &str,
    request: &TrackerRequest<'_>,
    deadline: Instant,
) -> Result<TrackerReply> {
    let tx = nonce()?;
    let mut connect = Vec::with_capacity(16);
    connect.extend_from_slice(&0x41727101980u64.to_be_bytes());
    connect.extend_from_slice(&0u32.to_be_bytes());
    connect.extend_from_slice(&tx.to_be_bytes());
    let response = udp_exchange(socket, address, &connect, 0, tx, url, deadline)?;
    if response.len() != 16 {
        return Err("Invalid UDP connection response".into());
    }
    let tx = nonce()?;
    let mut announce = Vec::with_capacity(98);
    announce.extend_from_slice(&response[8..16]);
    announce.extend_from_slice(&1u32.to_be_bytes());
    announce.extend_from_slice(&tx.to_be_bytes());
    announce.extend_from_slice(request.hash);
    announce.extend_from_slice(request.peer_id);
    announce.extend_from_slice(&request.downloaded.to_be_bytes());
    announce.extend_from_slice(&request.left.to_be_bytes());
    announce.extend_from_slice(&request.uploaded.to_be_bytes());
    announce.extend_from_slice(&request.event.udp_code().to_be_bytes());
    announce.extend_from_slice(&0u32.to_be_bytes());
    announce.extend_from_slice(&session_key(request).to_be_bytes());
    announce.extend_from_slice(&100i32.to_be_bytes());
    announce.extend_from_slice(&request.port.to_be_bytes());
    let response = udp_exchange(socket, address, &announce, 1, tx, url, deadline)?;
    if response.len() < 20 {
        return Err("Truncated UDP announcement response".into());
    }
    let interval = u32::from_be_bytes(
        response[8..12]
            .try_into()
            .map_err(|_| "Truncated UDP interval")?,
    );
    let count = |at: usize| {
        response[at..at + 4]
            .try_into()
            .ok()
            .map(|bytes| u64::from(u32::from_be_bytes(bytes)))
    };
    let peers = decode_peers(&response[20..], address.is_ipv6())?;
    Ok(TrackerReply {
        peers,
        interval: bounded_interval(u64::from(interval)),
        min_interval: None,
        leechers: count(12),
        seeders: count(16),
        warning: None,
    })
}

// A bounded iterative Kademlia lookup. Unknown metadata only performs get_peers;
// announcing is allowed after the caller established that the torrent is public.
// The IPv6 DHT (BEP 32) is a separate network: when the routers or seeds have
// IPv6 addresses and the network gives an IPv6 socket, it is searched at the
// same time and its peers are added.
pub fn dht_lookup(
    network: &dyn Network,
    hash: &[u8; 20],
    port: u16,
    announce: bool,
    stop: &AtomicBool,
    seeds: &[SocketAddr],
) -> Result<Vec<SocketAddr>> {
    let socket = network
        .datagram(false)
        .map_err(|_| "Could not create DHT socket")?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let (mut nodes, mut nodes6): (Vec<SocketAddr>, Vec<SocketAddr>) =
        seeds.iter().partition(|seed| seed.is_ipv4());
    if seeds.is_empty() {
        for host in [
            "router.bittorrent.com:6881",
            "router.utorrent.com:6881",
            "dht.transmissionbt.com:6881",
        ] {
            if let Ok(addresses) = network.resolve(host, deadline) {
                let (v4, v6): (Vec<_>, Vec<_>) =
                    addresses.into_iter().partition(SocketAddr::is_ipv4);
                nodes.extend(v4.into_iter().take(2));
                nodes6.extend(v6.into_iter().take(2));
            }
        }
    }
    let socket6 = (!nodes6.is_empty())
        .then(|| network.datagram(true).ok())
        .flatten();
    std::thread::scope(|scope| {
        let ipv6 = socket6.map(|socket6| {
            scope.spawn(move || dht_search(&*socket6, hash, port, announce, stop, nodes6, deadline))
        });
        let mut peers = dht_search(&*socket, hash, port, announce, stop, nodes, deadline)?;
        if let Some(Ok(Ok(more))) = ipv6.map(|search| search.join()) {
            peers.extend(more);
            peers.sort_unstable();
            peers.dedup();
            peers.truncate(DHT_PEERS);
        }
        Ok(peers)
    })
}

/// Queries in flight at once, and the closest responders a lookup settles on (BEP 5).
const DHT_PARALLEL: usize = 8;
const DHT_CLOSEST: usize = 16;
/// Bounds of one lookup: queries sent, candidate nodes kept, peers returned.
const DHT_QUERIES: usize = 256;
const DHT_CANDIDATES: usize = 512;
const DHT_PEERS: usize = 1000;
/// How soon a lookup that found no peer is tried again, instead of the
/// usual minute: one lost bootstrap reply should not stall a new download.
pub const DHT_RETRY: Duration = Duration::from_secs(10);
/// A node that has not answered by then is skipped.
const DHT_QUERY_TIMEOUT: Duration = Duration::from_secs(1);
/// Distance given to nodes whose id is unknown, such as bootstrap routers.
const UNKNOWN: [u8; 20] = [0xff; 20];

fn distance(id: &[u8], hash: &[u8; 20]) -> [u8; 20] {
    let mut out = [0; 20];
    for ((out, a), b) in out.iter_mut().zip(id).zip(hash) {
        *out = a ^ b;
    }
    out
}

/// An iterative Kademlia lookup: the closest unqueried nodes are asked, a few
/// at a time, until the closest responders have all answered. Peers come from
/// every answer; the announcement goes to the closest nodes that gave a token.
/// The seed nodes name the DHT: IPv6 ones search the IPv6 DHT, which answers
/// with `nodes6` (BEP 32).
fn dht_search(
    socket: &dyn NetworkDatagram,
    hash: &[u8; 20],
    port: u16,
    announce: bool,
    stop: &AtomicBool,
    nodes: Vec<SocketAddr>,
    deadline: Instant,
) -> Result<Vec<SocketAddr>> {
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|_| "Could not configure DHT timeout")?;
    let id = crate::crypto::random_bytes::<20>()?;
    let ipv6 = nodes.first().is_some_and(SocketAddr::is_ipv6);
    let (nodes_key, width): (&[u8], usize) = if ipv6 {
        (b"nodes6", 38)
    } else {
        (b"nodes", 26)
    };
    let mut candidates: BTreeSet<([u8; 20], SocketAddr)> =
        nodes.into_iter().map(|node| (UNKNOWN, node)).collect();
    let mut queried = BTreeSet::new();
    let mut responders: BTreeMap<([u8; 20], SocketAddr), Option<Vec<u8>>> = BTreeMap::new();
    let mut pending: BTreeMap<[u8; 4], (SocketAddr, Instant)> = BTreeMap::new();
    let mut peers = BTreeSet::new();
    let mut tx = nonce()?;
    let mut sent = 0;
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline && peers.len() < DHT_PEERS {
        // Settled once every candidate left is farther than the closest responders.
        let bound = responders.keys().nth(DHT_CLOSEST - 1).map(|(d, _)| *d);
        while pending.len() < DHT_PARALLEL && sent < DHT_QUERIES {
            let Some(&(near, target)) = candidates
                .iter()
                .find(|(_, address)| !queried.contains(address))
            else {
                break;
            };
            if bound.is_some_and(|bound| near > bound) {
                break;
            }
            queried.insert(target);
            tx = tx.wrapping_add(1);
            let transaction = tx.to_be_bytes();
            let query = dict(&[
                (b"t", Value::Bytes(transaction.to_vec())),
                (b"y", Value::Bytes(b"q".to_vec())),
                (b"q", Value::Bytes(b"get_peers".to_vec())),
                // Read-only (BEP 43): this short-lived socket is no node
                // to keep; the DHT node on the BitTorrent port is.
                (b"ro", Value::Int(1)),
                (
                    b"a",
                    dict(&[
                        (b"id", Value::Bytes(id.to_vec())),
                        (b"info_hash", Value::Bytes(hash.to_vec())),
                    ]),
                ),
            ]);
            sent += 1;
            if socket
                .send_to(&crate::bencode::encode(&query), target)
                .is_ok()
            {
                pending.insert(transaction, (target, Instant::now()));
            }
        }
        if pending.is_empty() {
            break;
        }
        let mut buf = [0; 4096];
        if let Ok((n, from)) = socket.recv_from(&mut buf)
            && let Ok(response) = crate::bencode::parse(&buf[..n])
            && let Some(transaction) = value_bytes(field(&response, b"t"))
                .and_then(|t| <[u8; 4]>::try_from(t).ok())
            // An answer counts only from the node it was asked of.
            && pending.get(&transaction).is_some_and(|(target, _)| *target == from)
        {
            pending.remove(&transaction);
            if value_bytes(field(&response, b"y")) == Some(b"r".as_slice())
                && let Some(r) = field(&response, b"r")
            {
                if let Some(Value::List(values)) = field(r, b"values") {
                    for value in values.iter().take(200) {
                        // Compact IPv4 or, from the IPv6 DHT, IPv6 peers.
                        if let Ok(raw) = super::metainfo::bytes(value)
                            && let Ok(found) = decode_peers(raw, raw.len() == 18)
                        {
                            peers.extend(found);
                        }
                    }
                }
                if let Some(raw) = value_bytes(field(r, nodes_key))
                    && raw.len() % width == 0
                {
                    for node in raw.chunks_exact(width).take(32) {
                        if let Ok(found) = decode_peers(&node[20..], ipv6) {
                            for address in found {
                                if !queried.contains(&address) {
                                    candidates.insert((distance(&node[..20], hash), address));
                                }
                            }
                        }
                    }
                    while candidates.len() > DHT_CANDIDATES {
                        candidates.pop_last();
                    }
                }
                let near = value_bytes(field(r, b"id"))
                    .filter(|id| id.len() == 20)
                    .map_or(UNKNOWN, |id| distance(id, hash));
                let token = value_bytes(field(r, b"token"))
                    .filter(|token| announce && token.len() <= 256)
                    .map(<[u8]>::to_vec);
                responders.insert((near, from), token);
            }
        }
        pending.retain(|_, (_, at)| at.elapsed() < DHT_QUERY_TIMEOUT);
    }
    if announce {
        for ((_, target), token) in responders
            .iter()
            .filter_map(|(key, token)| Some((key, token.as_ref()?)))
            .take(DHT_PARALLEL)
        {
            tx = tx.wrapping_add(1);
            let query = dict(&[
                (b"t", Value::Bytes(tx.to_be_bytes().to_vec())),
                (b"y", Value::Bytes(b"q".to_vec())),
                (b"q", Value::Bytes(b"announce_peer".to_vec())),
                (
                    b"a",
                    dict(&[
                        (b"id", Value::Bytes(id.to_vec())),
                        (b"info_hash", Value::Bytes(hash.to_vec())),
                        (b"port", Value::Int(i64::from(port))),
                        (b"token", Value::Bytes(token.clone())),
                    ]),
                ),
            ]);
            let _ = socket.send_to(&crate::bencode::encode(&query), *target);
        }
    }
    Ok(peers.into_iter().take(DHT_PEERS).collect())
}

pub fn pex_peers(payload: &[u8]) -> Result<Vec<SocketAddr>> {
    let value = crate::bencode::parse(payload)?;
    let mut peers = Vec::new();
    if let Some(raw) = value_bytes(field(&value, b"added")) {
        peers.extend(decode_peers(raw, false)?);
    }
    if let Some(raw) = value_bytes(field(&value, b"added6")) {
        peers.extend(decode_peers(raw, true)?);
    }
    Ok(peers)
}

pub fn value_dict(items: &[(&[u8], Value)]) -> Value {
    dict(items)
}
pub fn value_field<'a>(v: &'a Value, key: &[u8]) -> Option<&'a Value> {
    field(v, key)
}

/// Fuzzing entry: `data` as a tracker reply, compact peers and a PEX message.
#[doc(hidden)]
pub(crate) fn fuzz(data: &[u8]) {
    if let Ok(value) = crate::bencode::parse_lenient(data) {
        let _ = parse_tracker_reply(&value, "https://tracker.invalid/0123abcd/a");
    }
    let _ = tracker_text(data, "udp://tracker.invalid/0123abcd");
    let _ = decode_peers(data, false);
    let _ = decode_peers(data, true);
    let _ = pex_peers(data);
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::transport::Direct;
    use std::{
        collections::VecDeque,
        io::{Error, ErrorKind},
        net::UdpSocket,
        sync::{Arc, Mutex},
    };

    /// Host, port and request bytes of every HTTP connection.
    type HttpLog = Arc<Mutex<Vec<(String, u16, Vec<u8>)>>>;
    type Responder = Box<dyn FnMut(&[u8], SocketAddr) -> Vec<(Vec<u8>, SocketAddr)> + Send>;

    /// A non-socket datagram transport: every sent packet is recorded and the
    /// responder queues the replies that later receives return.
    struct Memory {
        sent: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
        inbox: Mutex<VecDeque<(Vec<u8>, SocketAddr)>>,
        responder: Mutex<Responder>,
    }

    impl Memory {
        fn new(responder: Responder) -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                inbox: Mutex::new(VecDeque::new()),
                responder: Mutex::new(responder),
            }
        }

        fn sent(&self) -> Vec<(Vec<u8>, SocketAddr)> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl NetworkDatagram for Memory {
        fn send_to(&self, packet: &[u8], target: SocketAddr) -> std::io::Result<usize> {
            self.sent.lock().unwrap().push((packet.to_vec(), target));
            let replies = (self.responder.lock().unwrap())(packet, target);
            self.inbox.lock().unwrap().extend(replies);
            Ok(packet.len())
        }

        fn recv_from(&self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
            let (packet, from) = self
                .inbox
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| Error::from(ErrorKind::TimedOut))?;
            buf[..packet.len()].copy_from_slice(&packet);
            Ok((packet.len(), from))
        }

        fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }

        fn set_write_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl NetworkDatagram for Arc<Memory> {
        fn send_to(&self, packet: &[u8], target: SocketAddr) -> std::io::Result<usize> {
            (**self).send_to(packet, target)
        }

        fn recv_from(&self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
            (**self).recv_from(buf)
        }

        fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
            (**self).set_read_timeout(timeout)
        }

        fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
            (**self).set_write_timeout(timeout)
        }
    }

    /// A non-socket torrent network: names resolve from a fixed table, the
    /// datagram sockets are `Memory`s, and HTTP answers with a canned response.
    /// It records every request, so a test sees each network operation. The
    /// IPv6 socket answers every query with one IPv6 peer.
    struct Fake {
        names: Vec<(&'static str, SocketAddr)>,
        socket: Arc<Memory>,
        socket6: Arc<Memory>,
        http_reply: Vec<u8>,
        resolved: Mutex<Vec<String>>,
        datagrams: Mutex<Vec<bool>>,
        http: HttpLog,
    }

    impl Fake {
        fn new(names: Vec<(&'static str, SocketAddr)>, responder: Responder) -> Self {
            Self {
                names,
                socket: Arc::new(Memory::new(responder)),
                socket6: Arc::new(Memory::new(Box::new(|packet, target| {
                    let query = crate::bencode::parse(packet).unwrap();
                    let t = value_bytes(field(&query, b"t")).unwrap().to_vec();
                    let mut peer = "2001:db8::9".parse::<Ipv6Addr>().unwrap().octets().to_vec();
                    peer.extend_from_slice(&6881u16.to_be_bytes());
                    let reply = dict(&[
                        (b"t", Value::Bytes(t)),
                        (b"y", Value::Bytes(b"r".to_vec())),
                        (
                            b"r",
                            dict(&[(b"values", Value::List(vec![Value::Bytes(peer)]))]),
                        ),
                    ]);
                    vec![(crate::bencode::encode(&reply), target)]
                }))),
                http_reply: Vec::new(),
                resolved: Mutex::new(Vec::new()),
                datagrams: Mutex::new(Vec::new()),
                http: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    struct Canned {
        reply: std::io::Cursor<Vec<u8>>,
        log: HttpLog,
    }

    impl std::io::Read for Canned {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reply.read(buf)
        }
    }

    impl std::io::Write for Canned {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if let Some(last) = self.log.lock().unwrap().last_mut() {
                last.2.extend_from_slice(data);
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl crate::net::NetworkStream for Canned {
        fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }

        fn set_write_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct CannedConnector {
        reply: Vec<u8>,
        log: HttpLog,
    }

    impl crate::net::HttpConnector for CannedConnector {
        fn connect(
            &self,
            host: &str,
            port: u16,
            _: Instant,
        ) -> Result<Box<dyn crate::net::NetworkStream>> {
            self.log
                .lock()
                .unwrap()
                .push((host.to_owned(), port, Vec::new()));
            Ok(Box::new(Canned {
                reply: std::io::Cursor::new(self.reply.clone()),
                log: self.log.clone(),
            }))
        }
    }

    impl Network for Fake {
        fn connect(
            &self,
            _: SocketAddr,
            _: Duration,
        ) -> Result<Box<dyn crate::net::NetworkStream>> {
            Err("No peer connection in this fixture".into())
        }

        fn resolve(&self, authority: &str, _: Instant) -> Result<Vec<SocketAddr>> {
            self.resolved.lock().unwrap().push(authority.to_owned());
            let found: Vec<_> = self
                .names
                .iter()
                .filter(|(name, _)| *name == authority)
                .map(|(_, address)| *address)
                .collect();
            if found.is_empty() {
                return Err("Unknown name".into());
            }
            Ok(found)
        }

        fn datagram(&self, ipv6: bool) -> Result<Box<dyn NetworkDatagram>> {
            self.datagrams.lock().unwrap().push(ipv6);
            Ok(Box::new(if ipv6 {
                self.socket6.clone()
            } else {
                self.socket.clone()
            }))
        }

        fn http(&self) -> crate::net::HttpClient {
            crate::net::HttpClient::new().with_connector(Arc::new(CannedConnector {
                reply: self.http_reply.clone(),
                log: self.http.clone(),
            }))
        }

        fn listen(
            &self,
            _: SocketAddr,
        ) -> Result<Box<dyn super::super::transport::NetworkListener>> {
            Err("No listener in this fixture".into())
        }
    }

    fn request() -> TrackerRequest<'static> {
        TrackerRequest {
            hash: &[7; 20],
            peer_id: &[9; 20],
            user_agent: None,
            port: 6882,
            left: 23,
            downloaded: 17,
            uploaded: 19,
            event: TrackerEvent::Started,
        }
    }

    #[test]
    fn udp_tracker_runs_over_a_non_socket_datagram_and_ignores_foreign_sources() {
        let tracker: SocketAddr = "192.0.2.1:6969".parse().unwrap();
        let foreign: SocketAddr = "192.0.2.2:6969".parse().unwrap();
        let mut forged = false;
        let socket = Memory::new(Box::new(move |packet, target| {
            assert_eq!(target, tracker);
            let mut reply = Vec::new();
            if packet.len() == 16 {
                reply.extend_from_slice(&0u32.to_be_bytes());
                reply.extend_from_slice(&packet[12..16]);
                reply.extend_from_slice(&17u64.to_be_bytes());
            } else {
                assert_eq!(packet.len(), 98);
                assert_eq!(&packet[..8], &17u64.to_be_bytes());
                reply.extend_from_slice(&1u32.to_be_bytes());
                reply.extend_from_slice(&packet[12..16]);
                reply.extend_from_slice(&30u32.to_be_bytes());
                reply.extend_from_slice(&[0; 8]);
                reply.extend_from_slice(&[198, 51, 100, 7, 0x1a, 0xe1]);
            }
            // The first connect answer comes from another host with the right
            // transaction; it must be dropped and the request sent again.
            let from = if forged { tracker } else { foreign };
            forged = true;
            vec![(reply, from)]
        }));
        let reply = udp_announce(
            &socket,
            tracker,
            "udp://tracker.example:6969/announce",
            &request(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(reply.peers, vec!["198.51.100.7:6881".parse().unwrap()]);
        assert_eq!(reply.interval, Duration::from_secs(30));
        let sent = socket.sent();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].0, sent[1].0);
        assert!(sent.iter().all(|(_, target)| *target == tracker));
    }

    #[test]
    fn udp_tracker_over_a_datagram_honours_its_deadline_and_silence() {
        let tracker: SocketAddr = "192.0.2.1:6969".parse().unwrap();
        let silent = Memory::new(Box::new(|_, _| Vec::new()));
        let url = "udp://tracker.example:6969/announce";
        let expired = udp_announce(&silent, tracker, url, &request(), Instant::now()).unwrap_err();
        assert!(expired.to_string().contains("deadline exceeded"));
        assert!(silent.sent().is_empty());
        let unanswered = udp_announce(
            &silent,
            tracker,
            url,
            &request(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(unanswered.to_string().contains("did not respond"));
        assert_eq!(silent.sent().len(), 2);
    }

    #[test]
    fn the_ipv6_dht_follows_nodes6_and_ignores_ipv4_nodes() {
        let first: SocketAddr = "[2001:db8::10]:6881".parse().unwrap();
        let second: SocketAddr = "[2001:db8::11]:6881".parse().unwrap();
        let socket = Memory::new(Box::new(move |packet, target| {
            let query = crate::bencode::parse(packet).unwrap();
            let t = value_bytes(field(&query, b"t")).unwrap().to_vec();
            let mut peer = "2001:db8::9".parse::<Ipv6Addr>().unwrap().octets().to_vec();
            peer.push(0x1a);
            peer.push(if target == first { 0xe1 } else { 0xe2 });
            let mut node6 = vec![1; 20];
            node6.extend_from_slice(&"2001:db8::11".parse::<Ipv6Addr>().unwrap().octets());
            node6.extend_from_slice(&[0x1a, 0xe1]);
            let mut node4 = vec![2; 20];
            node4.extend_from_slice(&[192, 0, 2, 12, 0x1a, 0xe1]);
            let reply = dict(&[
                (b"t", Value::Bytes(t)),
                (b"y", Value::Bytes(b"r".to_vec())),
                (
                    b"r",
                    dict(&[
                        (b"nodes", Value::Bytes(node4)),
                        (b"nodes6", Value::Bytes(node6)),
                        (b"values", Value::List(vec![Value::Bytes(peer)])),
                    ]),
                ),
            ]);
            vec![(crate::bencode::encode(&reply), target)]
        }));
        let peers = dht_search(
            &socket,
            &[7; 20],
            6882,
            false,
            &AtomicBool::new(false),
            vec![first],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        let targets: Vec<_> = socket.sent().iter().map(|(_, target)| *target).collect();
        assert_eq!(targets, vec![first, second]);
        assert_eq!(
            peers,
            vec![
                "[2001:db8::9]:6881".parse().unwrap(),
                "[2001:db8::9]:6882".parse().unwrap()
            ]
        );
    }

    #[test]
    fn dht_search_runs_over_a_non_socket_datagram() {
        let first: SocketAddr = "192.0.2.10:6881".parse().unwrap();
        let second: SocketAddr = "192.0.2.11:6881".parse().unwrap();
        let socket = Memory::new(Box::new(move |packet, target| {
            let query = crate::bencode::parse(packet).unwrap();
            if value_bytes(field(&query, b"q")) != Some(b"get_peers".as_slice()) {
                return Vec::new();
            }
            assert_eq!(field(&query, b"ro"), Some(&Value::Int(1)));
            assert!(field(field(&query, b"a").unwrap(), b"ro").is_none());
            let t = value_bytes(field(&query, b"t")).unwrap().to_vec();
            if target == second {
                // A reply for the second node delivered from the first must
                // not count as the second node's answer.
                let reply = dict(&[
                    (b"t", Value::Bytes(t)),
                    (b"y", Value::Bytes(b"r".to_vec())),
                    (
                        b"r",
                        dict(&[(
                            b"values",
                            Value::List(vec![Value::Bytes(vec![203, 0, 113, 9, 0, 9])]),
                        )]),
                    ),
                ]);
                return vec![(crate::bencode::encode(&reply), first)];
            }
            let mut node = vec![1; 20];
            node.extend_from_slice(&[192, 0, 2, 11, 0x1a, 0xe1]);
            let reply = dict(&[
                (b"t", Value::Bytes(t)),
                (b"y", Value::Bytes(b"r".to_vec())),
                (
                    b"r",
                    dict(&[
                        (
                            b"values",
                            Value::List(vec![Value::Bytes(vec![198, 51, 100, 7, 0x1a, 0xe1])]),
                        ),
                        (b"nodes", Value::Bytes(node)),
                        (b"token", Value::Bytes(b"tok".to_vec())),
                    ]),
                ),
            ]);
            vec![(crate::bencode::encode(&reply), target)]
        }));
        let stop = AtomicBool::new(false);
        let peers = dht_search(
            &socket,
            &[7; 20],
            6882,
            true,
            &stop,
            vec![first],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(peers, vec!["198.51.100.7:6881".parse().unwrap()]);
        let sent = socket.sent();
        let targets: Vec<_> = sent.iter().map(|(_, target)| *target).collect();
        // Both nodes are asked; only the one that answered itself, with a
        // token, receives the announcement.
        assert_eq!(targets, vec![first, second, first]);
        let announce = crate::bencode::parse(&sent[2].0).unwrap();
        assert_eq!(
            value_bytes(field(&announce, b"q")),
            Some(b"announce_peer".as_slice())
        );
        assert_eq!(
            value_bytes(field(field(&announce, b"a").unwrap(), b"token")),
            Some(b"tok".as_slice())
        );
    }

    #[test]
    fn udp_tracker_resolves_and_opens_its_socket_only_through_the_network() {
        let tracker: SocketAddr = "192.0.2.1:6969".parse().unwrap();
        let network = Fake::new(
            vec![("tracker.invalid:6969", tracker)],
            Box::new(move |packet, target| {
                assert_eq!(target, tracker);
                let mut reply = Vec::new();
                if packet.len() == 16 {
                    reply.extend_from_slice(&0u32.to_be_bytes());
                    reply.extend_from_slice(&packet[12..16]);
                    reply.extend_from_slice(&17u64.to_be_bytes());
                } else {
                    reply.extend_from_slice(&1u32.to_be_bytes());
                    reply.extend_from_slice(&packet[12..16]);
                    reply.extend_from_slice(&30u32.to_be_bytes());
                    reply.extend_from_slice(&[0; 8]);
                    reply.extend_from_slice(&[198, 51, 100, 7, 0x1a, 0xe1]);
                }
                vec![(reply, tracker)]
            }),
        );
        let reply = tracker_before(
            &network,
            "udp://tracker.invalid:6969/announce",
            &request(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(reply.peers, vec!["198.51.100.7:6881".parse().unwrap()]);
        assert_eq!(*network.resolved.lock().unwrap(), ["tracker.invalid:6969"]);
        assert_eq!(*network.datagrams.lock().unwrap(), [false]);
        assert_eq!(network.socket.sent().len(), 2);

        // A name the network cannot resolve fails without any socket.
        let unknown = Fake::new(Vec::new(), Box::new(|_, _| Vec::new()));
        let error = tracker_before(
            &unknown,
            "udp://other.invalid:6969/announce",
            &request(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Could not resolve tracker address")
        );
        assert!(unknown.datagrams.lock().unwrap().is_empty());
    }

    #[test]
    fn http_tracker_uses_the_client_of_its_network() {
        let body = crate::bencode::encode(&dict(&[
            (b"interval", Value::Int(45)),
            (b"peers", Value::Bytes(vec![198, 51, 100, 8, 0x1a, 0xe1])),
        ]));
        let mut network = Fake::new(Vec::new(), Box::new(|_, _| Vec::new()));
        network.http_reply =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        network.http_reply.extend_from_slice(&body);
        let reply = tracker_before(
            &network,
            "http://tracker.invalid:8080/announce?passkey=fixture",
            &request(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(reply.peers, vec!["198.51.100.8:6881".parse().unwrap()]);
        assert_eq!(reply.interval, Duration::from_secs(45));
        let http = network.http.lock().unwrap();
        assert_eq!(http.len(), 1);
        assert_eq!((http[0].0.as_str(), http[0].1), ("tracker.invalid", 8080));
        let sent = String::from_utf8_lossy(&http[0].2);
        assert!(sent.starts_with("GET /announce?passkey=fixture&info_hash="));
        assert!(network.resolved.lock().unwrap().is_empty());
        assert!(network.datagrams.lock().unwrap().is_empty());
    }

    #[test]
    fn an_http_tracker_reply_is_read_whatever_the_order_of_its_keys() {
        let reply = |body: &[u8]| {
            let mut network = Fake::new(Vec::new(), Box::new(|_, _| Vec::new()));
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            network.http_reply = [head.as_bytes(), body].concat();
            announce_before(
                &network,
                "http://tracker.invalid:8080/announce?passkey=fixture",
                &request(),
                Instant::now() + Duration::from_secs(5),
            )
        };
        // Keys out of order, and a repeated interval whose first value counts,
        // as in mainstream clients.
        let mut body = b"d8:intervali1800e5:peers6:".to_vec();
        body.extend_from_slice(&[198, 51, 100, 8, 0x1a, 0xe1]);
        body.extend_from_slice(b"8:completei5e10:incompletei2e8:intervali60ee");
        let read = reply(&body).unwrap();
        assert_eq!(read.peers, vec!["198.51.100.8:6881".parse().unwrap()]);
        assert_eq!(read.interval, Duration::from_secs(1800));
        assert_eq!((read.seeders, read.leechers), (Some(5), Some(2)));
        // A refusal out of order keeps its reason and the wait it asks for.
        let refused = reply(b"d12:min intervali300e14:failure reason4:Slowe").unwrap_err();
        assert_eq!(refused.error, format!("{ANNOUNCE_REFUSED}: Slow"));
        assert_eq!(refused.retry, Some(Duration::from_secs(300)));
    }

    #[test]
    fn dht_bootstrap_names_and_socket_come_from_the_network() {
        let router: SocketAddr = "192.0.2.10:6881".parse().unwrap();
        let network = Fake::new(
            vec![
                ("router.bittorrent.com:6881", router),
                (
                    "router.bittorrent.com:6881",
                    "[2001:db8::1]:6881".parse().unwrap(),
                ),
            ],
            Box::new(move |packet, target| {
                let query = crate::bencode::parse(packet).unwrap();
                let t = value_bytes(field(&query, b"t")).unwrap().to_vec();
                let reply = dict(&[
                    (b"t", Value::Bytes(t)),
                    (b"y", Value::Bytes(b"r".to_vec())),
                    (
                        b"r",
                        dict(&[(
                            b"values",
                            Value::List(vec![Value::Bytes(vec![203, 0, 113, 9, 0x1a, 0xe1])]),
                        )]),
                    ),
                ]);
                vec![(crate::bencode::encode(&reply), target)]
            }),
        );
        let peers = dht_lookup(
            &network,
            &[7; 20],
            6882,
            false,
            &AtomicBool::new(false),
            &[],
        )
        .unwrap();
        // The IPv6 router is searched in the IPv6 DHT, over its own socket.
        let peers6: SocketAddr = "[2001:db8::9]:6881".parse().unwrap();
        assert_eq!(peers, vec!["203.0.113.9:6881".parse().unwrap(), peers6]);
        assert_eq!(
            *network.resolved.lock().unwrap(),
            [
                "router.bittorrent.com:6881",
                "router.utorrent.com:6881",
                "dht.transmissionbt.com:6881"
            ]
        );
        assert_eq!(*network.datagrams.lock().unwrap(), [false, true]);
        let targets: Vec<_> = network.socket.sent().iter().map(|(_, to)| *to).collect();
        assert_eq!(targets, vec![router]);
        let targets: Vec<_> = network.socket6.sent().iter().map(|(_, to)| *to).collect();
        assert_eq!(targets, vec!["[2001:db8::1]:6881".parse().unwrap()]);

        // Explicit seeds need no name resolution.
        let seeded = Fake::new(Vec::new(), Box::new(|_, _| Vec::new()));
        let _ = dht_lookup(
            &seeded,
            &[7; 20],
            6882,
            false,
            &AtomicBool::new(true),
            &[router],
        );
        assert!(seeded.resolved.lock().unwrap().is_empty());
    }

    #[test]
    fn dht_search_over_a_datagram_stops_on_cancellation_and_deadline() {
        let node: SocketAddr = "192.0.2.10:6881".parse().unwrap();
        let socket = Memory::new(Box::new(|_, _| Vec::new()));
        let stopped = AtomicBool::new(true);
        let later = Instant::now() + Duration::from_secs(5);
        assert!(
            dht_search(&socket, &[7; 20], 6882, true, &stopped, vec![node], later)
                .unwrap()
                .is_empty()
        );
        let running = AtomicBool::new(false);
        assert!(
            dht_search(
                &socket,
                &[7; 20],
                6882,
                true,
                &running,
                vec![node],
                Instant::now()
            )
            .unwrap()
            .is_empty()
        );
        assert!(socket.sent().is_empty());
    }
    #[test]
    fn compact_peers_are_bounded() {
        assert_eq!(
            decode_peers(&[127, 0, 0, 1, 0x1a, 0xe1], false).expect("peer")[0].port(),
            6881
        );
        assert!(decode_peers(&[1], false).is_err());
        assert!(
            decode_peers(&[224, 0, 0, 1, 0, 1], false)
                .expect("multicast")
                .is_empty()
        );
    }

    #[test]
    fn real_udp_dht_lookup_and_authenticated_announce() {
        for announce in [false, true] {
            let server = UdpSocket::bind("127.0.0.1:0").expect("local DHT");
            server
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("timeout");
            let address = server.local_addr().expect("address");
            let hash = [19; 20];
            let worker = std::thread::spawn(move || {
                let mut packet = [0; 4096];
                let (n, peer) = server.recv_from(&mut packet).expect("get_peers");
                let query = crate::bencode::parse(&packet[..n]).expect("request");
                assert_eq!(
                    value_bytes(field(&query, b"q")),
                    Some(b"get_peers".as_slice())
                );
                assert_eq!(
                    value_bytes(field(field(&query, b"a").expect("args"), b"info_hash")),
                    Some(hash.as_slice())
                );
                let tx = field(&query, b"t").expect("transaction").clone();
                let response = dict(&[
                    (b"t", tx),
                    (b"y", Value::Bytes(b"r".to_vec())),
                    (
                        b"r",
                        dict(&[
                            (b"id", Value::Bytes([3; 20].to_vec())),
                            (b"token", Value::Bytes(b"proof".to_vec())),
                            (
                                b"values",
                                Value::List(vec![Value::Bytes(vec![127, 0, 0, 1, 0x1a, 0xe1])]),
                            ),
                        ]),
                    ),
                ]);
                server
                    .send_to(&crate::bencode::encode(&response), peer)
                    .expect("response");
                if announce {
                    let (n, _) = server.recv_from(&mut packet).expect("announce_peer");
                    let query = crate::bencode::parse(&packet[..n]).expect("announcement");
                    assert_eq!(
                        value_bytes(field(&query, b"q")),
                        Some(b"announce_peer".as_slice())
                    );
                    assert_eq!(
                        value_bytes(field(field(&query, b"a").expect("args"), b"token")),
                        Some(b"proof".as_slice())
                    );
                }
            });
            let peers = dht_lookup(
                &Direct,
                &hash,
                6881,
                announce,
                &AtomicBool::new(false),
                &[address],
            )
            .expect("discovery");
            assert_eq!(peers, vec!["127.0.0.1:6881".parse().expect("peer")]);
            worker.join().expect("server");
        }
    }

    #[test]
    fn tracker_intervals_are_bounded_and_minimum_is_respected() {
        let reply = |fields: &[(&[u8], Value)]| parse_tracker_reply(&dict(fields), "");
        assert_eq!(reply(&[]).unwrap().interval, DEFAULT_TRACKER_INTERVAL);
        assert_eq!(
            reply(&[(b"interval", Value::Int(0))]).unwrap().interval,
            Duration::from_secs(30)
        );
        assert_eq!(
            reply(&[(b"interval", Value::Int(i64::MAX))])
                .unwrap()
                .interval,
            Duration::from_secs(86_400)
        );
        assert_eq!(
            reply(&[
                (b"interval", Value::Int(30)),
                (b"min interval", Value::Int(90))
            ])
            .unwrap()
            .interval,
            Duration::from_secs(90)
        );
        // The minimum is kept apart too, for the next start.
        assert_eq!(reply(&[]).unwrap().min_interval, None);
        let kept = reply(&[(b"min interval", Value::Int(900))]).unwrap();
        assert_eq!(kept.min_interval, Some(Duration::from_secs(900)));
        assert!(reply(&[(b"interval", Value::Int(-1))]).is_err());
        assert!(reply(&[(b"interval", Value::Bytes(b"30".to_vec()))]).is_err());
        assert!(reply(&[(b"min interval", Value::Int(-1))]).is_err());
        assert!(reply(&[(b"failure reason", Value::Bytes(b"private refusal".to_vec()))]).is_err());
        assert!(parse_tracker_reply(&Value::Int(1), "").is_err());
        assert!(reply(&[(b"peers", Value::Bytes(vec![0; 6 * 10_001]))]).is_err());
    }

    #[test]
    fn a_tracker_refusal_keeps_its_reason_without_credentials() {
        let url = "https://tracker.example/announce?passkey=a1b2c3d4e5f6";
        let refusal = |reason: &[u8]| {
            let value = dict(&[(b"failure reason", Value::Bytes(reason.to_vec()))]);
            parse_tracker_reply(&value, url).unwrap_err()
        };
        let cases: [(&[u8], &str); 9] = [
            (b"Unregistered torrent", "Unregistered torrent"),
            (
                b"Passkey a1b2c3d4e5f6 is not valid",
                "Passkey [redacted] is not valid",
            ),
            (b"Passkey A1B2C3D4E5F6!", "Passkey [redacted]"),
            (
                b"Read https://tracker.example/rules?id=3 first",
                "Read [redacted] first",
            ),
            (
                b"Bad announce?passkey or key=x",
                "Bad [redacted] or [redacted]",
            ),
            (
                b"Torrent 0123456789abcdef0123456789abcdef unknown",
                "Torrent [redacted] unknown",
            ),
            (b"Token AbCdEf123456GhIjKl", "Token [redacted]"),
            (
                b"Client\nnot\tallowed\x07 \xe2\x80\xaeyet?",
                "Client not allowed yet?",
            ),
            (
                b"Ratio too low (0.42), see the rules.",
                "Ratio too low (0.42), see the rules.",
            ),
        ];
        for (reason, shown) in cases {
            let error = refusal(reason);
            assert_eq!(error, format!("{ANNOUNCE_REFUSED}: {shown}"));
            assert!(refused(&error));
            // The status report and the log keep it whole.
            assert_eq!(crate::integrations::report_text(&error, 256), error);
        }
        // Invalid UTF-8 is replaced, not refused.
        assert_eq!(
            refusal(b"Refus\xe9"),
            format!("{ANNOUNCE_REFUSED}: Refus\u{fffd}")
        );
        // Nothing printable, or no text at all: the generic refusal.
        assert_eq!(refusal(b" \x00\r\n\x1b "), ANNOUNCE_REFUSED);
        let number = dict(&[(b"failure reason", Value::Int(4))]);
        assert_eq!(
            parse_tracker_reply(&number, url).unwrap_err(),
            ANNOUNCE_REFUSED
        );
        // A long reason is cut at a character boundary.
        let long = "é".repeat(30) + " " + &"unregistered ".repeat(40);
        let error = refusal(long.as_bytes());
        let prefix = format!("{ANNOUNCE_REFUSED}: ");
        let shown = error.strip_prefix(&prefix).unwrap();
        assert!(shown.len() <= TRACKER_TEXT, "{shown}");
        assert!(shown.starts_with(&"é".repeat(30)));
        assert!(shown.ends_with("..."));
        let word = "é".repeat(200);
        let shown = tracker_text(word.as_bytes(), url).unwrap();
        assert!(shown.len() <= TRACKER_TEXT, "{shown}");
        assert!(shown.ends_with("..."));
        // A path passkey and URL credentials are never repeated either.
        let path = "https://user:hunter22@tracker.example/0f1e2d3c4b5a/announce";
        let shown = tracker_text(b"0F1E2D3C4B5A hunter22 announce", path);
        assert_eq!(shown.as_deref(), Some("[redacted] [redacted] announce"));
        assert!(!refused("Tracker deadline exceeded"));
        assert!(!refused("Could not resolve tracker address"));
    }

    #[test]
    fn a_tracker_warning_is_kept_safely_beside_a_working_reply() {
        let url = "https://tracker.example/abcdef123456/announce";
        let warning = Value::Bytes(b"Slow down abcdef123456\r\n".to_vec());
        let warned = dict(&[
            (b"interval", Value::Int(1800)),
            (b"warning message", warning),
        ]);
        let reply = parse_tracker_reply(&warned, url).unwrap();
        assert_eq!(reply.warning.as_deref(), Some("Slow down [redacted]"));
        let quiet = dict(&[(b"interval", Value::Int(1800))]);
        let reply = parse_tracker_reply(&quiet, url).unwrap();
        assert!(reply.warning.is_none());
    }

    #[test]
    fn a_udp_tracker_error_keeps_its_reason_without_credentials() {
        let tracker: SocketAddr = "192.0.2.1:6969".parse().unwrap();
        let url = "udp://tracker.example:6969/9f8e7d6c5b4a/announce";
        let socket = Memory::new(Box::new(|packet, target| {
            let mut reply = 3u32.to_be_bytes().to_vec();
            reply.extend_from_slice(&packet[12..16]);
            reply.extend_from_slice(b"Torrent not registered for 9f8e7d6c5b4a\0");
            vec![(reply, target)]
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        let error = udp_announce(&socket, tracker, url, &request(), deadline).unwrap_err();
        let shown = "Torrent not registered for [redacted]";
        assert_eq!(error, format!("{UDP_REFUSED}: {shown}"));
        assert!(refused(&error));
    }

    #[test]
    fn an_http_tracker_refusal_names_its_status_and_reason() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let reason = Value::Bytes(b"Client is not allowed".to_vec());
        let refusal = dict(&[(b"failure reason", reason)]);
        let replies = [
            ("403 Forbidden", crate::bencode::encode(&refusal)),
            ("502 Bad Gateway", b"<html>Bad gateway</html>".to_vec()),
            ("200 OK", b"d14:failure reason12:Unregisterede".to_vec()),
        ];
        let worker = std::thread::spawn(move || {
            for (status, body) in replies {
                let (mut stream, _) = server.accept().unwrap();
                crate::net::blocking(&stream).unwrap();
                let timeout = Some(Duration::from_secs(5));
                stream.set_read_timeout(timeout).unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let length = body.len();
                write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {length}\r\n").unwrap();
                stream.write_all(b"Connection: close\r\n\r\n").unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let url = format!("http://{address}/announce?passkey=fixture0123");
        let ask = || tracker(&Direct, &url, &request()).unwrap_err().error;
        let forbidden = format!("{REQUEST_REFUSED} (HTTP 403): Client is not allowed");
        assert_eq!(ask(), forbidden);
        assert_eq!(ask(), format!("{REQUEST_REFUSED} (HTTP 502)"));
        assert_eq!(ask(), format!("{ANNOUNCE_REFUSED}: Unregistered"));
        worker.join().unwrap();
    }

    #[test]
    fn a_refusing_tracker_is_asked_again_when_it_said() {
        let hint = |items: &[(&[u8], Value)]| retry_hint(&dict(items));
        let minutes = |n: u64| Some(Duration::from_secs(n * 60));
        assert_eq!(hint(&[(b"retry in", Value::Int(10))]), minutes(10));
        let never = Value::Bytes(b"never".to_vec());
        assert_eq!(hint(&[(b"retry in", never)]), minutes(24 * 60));
        // BEP 31 wins over the interval; an interval alone is a wait too.
        let retry = (b"retry in".as_slice(), Value::Int(2));
        let interval = (b"min interval".as_slice(), Value::Int(900));
        assert_eq!(hint(&[retry, interval]), minutes(2));
        assert_eq!(hint(&[(b"min interval", Value::Int(900))]), minutes(15));
        // Nonsense and silence ask for nothing; a tiny wait is bounded.
        assert_eq!(hint(&[(b"retry in", Value::Int(-1))]), None);
        assert_eq!(hint(&[]), None);
        assert_eq!(
            hint(&[(b"min interval", Value::Int(1))]),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn an_http_refusal_keeps_the_wait_the_tracker_asked_for() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let slow = b"d14:failure reason4:Slow12:min intervali300ee".to_vec();
        let replies = [
            ("429 Too Many Requests", "Retry-After: 120\r\n", Vec::new()),
            ("200 OK", "", slow),
        ];
        let worker = std::thread::spawn(move || {
            for (status, extra, body) in replies {
                let (mut stream, _) = server.accept().unwrap();
                crate::net::blocking(&stream).unwrap();
                let timeout = Some(Duration::from_secs(5));
                stream.set_read_timeout(timeout).unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let length = body.len();
                write!(stream, "HTTP/1.1 {status}\r\n{extra}").unwrap();
                write!(stream, "Content-Length: {length}\r\n").unwrap();
                stream.write_all(b"Connection: close\r\n\r\n").unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let url = format!("http://{address}/announce");
        let ask = || tracker(&Direct, &url, &request()).unwrap_err();
        let busy = ask();
        assert_eq!(busy.error, format!("{REQUEST_REFUSED} (HTTP 429)"));
        assert_eq!(busy.retry, Some(Duration::from_secs(120)));
        let slow = ask();
        assert_eq!(slow.error, format!("{ANNOUNCE_REFUSED}: Slow"));
        assert_eq!(slow.retry, Some(Duration::from_secs(300)));
        worker.join().unwrap();
    }

    #[test]
    fn real_http_tracker_events_counters_and_interval() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let address = server.local_addr().unwrap();
        let events = [
            (TrackerEvent::None, None),
            (TrackerEvent::Started, Some("started")),
            (TrackerEvent::Completed, Some("completed")),
            (TrackerEvent::Stopped, Some("stopped")),
        ];
        let worker = std::thread::spawn(move || {
            let mut first_key = None;
            for (_, expected) in events {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match server.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(1))
                        }
                        Err(error) => panic!("Local tracker unavailable: {error}"),
                    }
                };
                crate::net::blocking(&stream).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let query = line.split_whitespace().nth(1).unwrap();
                assert!(query.starts_with("/announce?passkey=fixture&info_hash="));
                assert!(query.contains("&downloaded=12345&left=54321"));
                assert!(query.contains("&uploaded=9876&"));
                assert!(query.contains("&port=6882&"));
                match expected {
                    Some(event) => assert!(query.ends_with(&format!("&event={event}"))),
                    None => assert!(!query.contains("event=")),
                }
                assert!(!query.contains("#ignored"));
                let key = query
                    .split('&')
                    .find_map(|part| part.strip_prefix("key="))
                    .unwrap()
                    .to_owned();
                assert_eq!(key.len(), 8);
                if let Some(previous) = &first_key {
                    assert_eq!(previous, &key);
                }
                first_key = Some(key);
                for _ in 0..32 {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = crate::bencode::encode(&dict(&[
                    (b"interval", Value::Int(5)),
                    (b"min interval", Value::Int(90)),
                    (b"peers", Value::Bytes(vec![127, 0, 0, 1, 0x1a, 0xe1])),
                ]));
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                reader.get_mut().write_all(&body).unwrap();
            }
        });
        for (event, _) in events {
            let reply = tracker(
                &Direct,
                &format!("http://{address}/announce?passkey=fixture#ignored"),
                &TrackerRequest {
                    hash: &[7; 20],
                    peer_id: &[9; 20],
                    user_agent: None,
                    port: 6882,
                    left: 54321,
                    uploaded: 9876,
                    downloaded: 12345,
                    event,
                },
            )
            .unwrap();
            assert_eq!(reply.interval, Duration::from_secs(90));
            assert_eq!(reply.peers, vec!["127.0.0.1:6881".parse().unwrap()]);
        }
        worker.join().unwrap();
    }

    #[test]
    fn real_udp_tracker_all_event_codes_and_counters() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let address = server.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let mut first_key = None;
            for code in [0u32, 1, 2, 3] {
                let mut buf = [0u8; 1024];
                let (n, peer) = server.recv_from(&mut buf).unwrap();
                assert_eq!(n, 16);
                let mut reply = vec![0; 4];
                reply.extend_from_slice(&buf[12..16]);
                reply.extend_from_slice(&99u64.to_be_bytes());
                server.send_to(&reply, peer).unwrap();
                let (n, peer) = server.recv_from(&mut buf).unwrap();
                assert_eq!(n, 98);
                assert_eq!(&buf[56..64], &12345u64.to_be_bytes());
                assert_eq!(&buf[64..72], &54321u64.to_be_bytes());
                assert_eq!(&buf[72..80], &9876u64.to_be_bytes());
                assert_eq!(&buf[80..84], &code.to_be_bytes());
                let key: [u8; 4] = buf[88..92].try_into().unwrap();
                if let Some(previous) = first_key {
                    assert_eq!(previous, key);
                }
                first_key = Some(key);
                let mut reply = 1u32.to_be_bytes().to_vec();
                reply.extend_from_slice(&buf[12..16]);
                reply.extend_from_slice(&5u32.to_be_bytes());
                reply.extend_from_slice(&[0; 8]);
                server.send_to(&reply, peer).unwrap();
            }
        });
        for event in [
            TrackerEvent::None,
            TrackerEvent::Completed,
            TrackerEvent::Started,
            TrackerEvent::Stopped,
        ] {
            let reply = tracker(
                &Direct,
                &format!("udp://{address}/announce"),
                &TrackerRequest {
                    hash: &[7; 20],
                    peer_id: &[9; 20],
                    user_agent: None,
                    port: 6882,
                    left: 54321,
                    uploaded: 9876,
                    downloaded: 12345,
                    event,
                },
            )
            .unwrap();
            assert_eq!(reply.interval, Duration::from_secs(30));
            assert!(reply.peers.is_empty());
        }
        worker.join().unwrap();
    }

    #[test]
    fn real_udp_tracker_connect_and_announce() {
        let server = UdpSocket::bind("127.0.0.1:0").expect("tracker");
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let address = server.local_addr().expect("address");
        let hash = [7; 20];
        let id = [9; 20];
        let worker = std::thread::spawn(move || {
            let mut buf = [0; 1024];
            let (n, peer) = server.recv_from(&mut buf).expect("connect");
            assert_eq!(n, 16);
            let mut reply = 0u32.to_be_bytes().to_vec();
            reply.extend_from_slice(&buf[12..16]);
            reply.extend_from_slice(&17u64.to_be_bytes());
            server.send_to(&reply, peer).expect("reply");
            let (n, peer) = server.recv_from(&mut buf).expect("announce");
            assert_eq!(n, 98);
            assert_eq!(&buf[16..36], &hash);
            assert_eq!(&buf[36..56], &id);
            assert_eq!(&buf[56..64], &17u64.to_be_bytes());
            assert_eq!(&buf[64..72], &23u64.to_be_bytes());
            assert_eq!(&buf[72..80], &19u64.to_be_bytes());
            assert_eq!(&buf[80..84], &2u32.to_be_bytes());
            let mut reply = 1u32.to_be_bytes().to_vec();
            reply.extend_from_slice(&buf[12..16]);
            reply.extend_from_slice(&30u32.to_be_bytes());
            reply.extend_from_slice(&1u32.to_be_bytes());
            reply.extend_from_slice(&1u32.to_be_bytes());
            reply.extend_from_slice(&[127, 0, 0, 1, 0x1a, 0xe1]);
            server.send_to(&reply, peer).expect("reply");
        });
        assert_eq!(
            tracker(
                &Direct,
                &format!("udp://{address}/announce"),
                &TrackerRequest {
                    hash: &hash,
                    peer_id: &id,
                    user_agent: None,
                    port: 6882,
                    left: 23,
                    downloaded: 17,
                    uploaded: 19,
                    event: TrackerEvent::Started
                }
            )
            .expect("peers")
            .peers,
            vec!["127.0.0.1:6881".parse().expect("peer")]
        );
        worker.join().expect("worker");
    }
}
