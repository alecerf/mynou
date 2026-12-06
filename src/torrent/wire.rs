use super::{
    discovery::{value_dict, value_field},
    metainfo::{BLOCK, MAX_META, Meta, pair, zero_hash},
};
use crate::{Result, bencode::Value, net::NetworkStream};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Read,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub const EXT_METADATA: u8 = 1;
pub const EXT_PEX: u8 = 2;
pub struct PeerSettings<'a> {
    pub meta: Option<&'a Meta>,
    pub port: u16,
    pub pex: bool,
    /// What the extension handshake names this client (its `v`).
    pub client_name: &'a str,
    pub v2_wire: bool,
    pub counters: Arc<super::TransferCounters>,
    pub download_gate: Arc<super::RateGate>,
    pub local_download_gate: Arc<super::RateGate>,
    /// The only way this peer reaches the network.
    pub network: &'a dyn super::transport::Network,
    /// Verified pieces this side uploads while it downloads.
    pub serving: Option<Serving>,
}

/// The pieces of a download already verified on disk, shared by its peers so
/// each can announce and serve them.
pub struct Pieces {
    bits: Vec<AtomicU8>,
    version: AtomicU64,
}
impl Pieces {
    pub fn new(have: &[bool]) -> Self {
        let bits: Vec<_> = (0..have.len().div_ceil(8))
            .map(|_| AtomicU8::new(0))
            .collect();
        for (index, _) in have.iter().enumerate().filter(|(_, have)| **have) {
            bits[index / 8].fetch_or(0x80 >> (index % 8), Ordering::Relaxed);
        }
        Self {
            bits,
            version: AtomicU64::new(0),
        }
    }
    /// Once `index` is written and verified.
    pub fn add(&self, index: usize) {
        if let Some(byte) = self.bits.get(index / 8) {
            byte.fetch_or(0x80 >> (index % 8), Ordering::Release);
        }
        self.version.fetch_add(1, Ordering::Release);
    }
    pub fn has(&self, index: usize) -> bool {
        self.bits
            .get(index / 8)
            .is_some_and(|byte| byte.load(Ordering::Acquire) & (0x80 >> (index % 8)) != 0)
    }
    /// The version is read first: a later addition is announced next time.
    fn snapshot(&self) -> (u64, Vec<u8>) {
        let version = self.version.load(Ordering::Acquire);
        let bits = self
            .bits
            .iter()
            .map(|byte| byte.load(Ordering::Acquire))
            .collect();
        (version, bits)
    }
}

/// A piece this peer was fetching arrived from another one first.
pub const ABANDONED: &str = "Piece was verified from another peer";

/// What a downloading peer needs to upload verified pieces.
#[derive(Clone)]
pub struct Serving {
    pub pieces: Arc<Pieces>,
    /// The download's data directory.
    pub base: PathBuf,
    pub upload_gate: Arc<super::RateGate>,
    pub local_upload_gate: Arc<super::RateGate>,
}

/// Uploading state on a download connection.
struct Upload {
    serving: Serving,
    /// Pieces this peer was told of, by bitfield or HAVE.
    announced: Vec<u8>,
    version: u64,
    interested: bool,
    unchoked: bool,
    requests: VecDeque<[u32; 3]>,
    /// Metadata pieces asked for by a peer that has only a magnet link.
    metadata: VecDeque<usize>,
    served: super::Served,
    last_block: Arc<Mutex<Option<Instant>>>,
}

/// Blocks served after each downloaded message, so uploads never hold up the
/// download for long; between pieces a connection serves more at once.
const UPLOAD_BATCH: usize = 4;
const IDLE_UPLOAD_BATCH: usize = 64;
pub struct Peer {
    pub stream: Box<dyn NetworkStream>,
    pub metadata_id: Option<u8>,
    pub pex_id: Option<u8>,
    pub metadata_size: Option<usize>,
    pub bitfield: Vec<u8>,
    pub choked: bool,
    pub extensions: bool,
    pub discovered: Vec<SocketAddr>,
    pub pex_allowed: bool,
    pub v2_wire: bool,
    counters: Arc<super::TransferCounters>,
    download_gate: Arc<super::RateGate>,
    local_download_gate: Arc<super::RateGate>,
    piece_count: Option<usize>,
    bitfield_received: bool,
    availability_known: bool,
    request_limit: usize,
    request_sent: Option<Instant>,
    request_rtt: Option<Duration>,
    ahead: VecDeque<Blocks>,
    haves: Vec<u8>,
    upload: Option<Upload>,
    /// Availability or choking changed since `take_fresh`.
    fresh: bool,
    /// Pieces verified by any peer of this download.
    done: Option<Arc<Pieces>>,
    pex_out: Option<PexOut>,
    /// Pieces abandoned here, whose late blocks are ignored.
    cancelled: VecDeque<usize>,
}

/// The connectable peers of one public download, which its connections pass
/// on to their peers in PEX messages (BEP 11). The download refreshes it.
#[derive(Default)]
pub struct Swarm(RwLock<Vec<SocketAddr>>);
impl Swarm {
    pub fn set(&self, peers: Vec<SocketAddr>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = peers;
    }
    fn get(&self) -> Vec<SocketAddr> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// At most one PEX message a minute (BEP 11), with at most 50 peers added and
/// 50 dropped.
const PEX_EVERY: Duration = Duration::from_secs(60);
const PEX_MAX: usize = 50;

/// What this connection told its peer about the swarm.
struct PexOut {
    swarm: Arc<Swarm>,
    sent: BTreeSet<SocketAddr>,
    next: Instant,
    /// The peer's own address, never sent back to it.
    own: SocketAddr,
}

/// Compact peers: 4 or 16 address bytes and the port, big-endian.
fn compact(peers: &[SocketAddr], ipv6: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for peer in peers.iter().filter(|peer| peer.is_ipv6() == ipv6) {
        match peer.ip() {
            std::net::IpAddr::V4(ip) => out.extend_from_slice(&ip.octets()),
            std::net::IpAddr::V6(ip) => out.extend_from_slice(&ip.octets()),
        }
        out.extend_from_slice(&peer.port().to_be_bytes());
    }
    out
}

/// A `ut_pex` payload. Each added peer is flagged reachable (0x10): only
/// peers this side dialled are shared.
pub fn pex_message(added: &[SocketAddr], dropped: &[SocketAddr]) -> Vec<u8> {
    let flags = |ipv6: bool| {
        Value::Bytes(vec![
            0x10;
            added.iter().filter(|p| p.is_ipv6() == ipv6).count()
        ])
    };
    crate::bencode::encode(&value_dict(&[
        (b"added", Value::Bytes(compact(added, false))),
        (b"added.f", flags(false)),
        (b"added6", Value::Bytes(compact(added, true))),
        (b"added6.f", flags(true)),
        (b"dropped", Value::Bytes(compact(dropped, false))),
        (b"dropped6", Value::Bytes(compact(dropped, true))),
    ]))
}

/// An incoming connection whose handshake named a torrent being downloaded,
/// handed to that download before this side answers.
pub struct Inbound {
    pub stream: Box<dyn NetworkStream>,
    pub address: SocketAddr,
    pub hash: [u8; 20],
    pub extensions: bool,
}

/// Maximum requested blocks, including pieces requested ahead. Peers which
/// omit `reqq` keep the conservative 16-block window. The worker memory budget
/// accounts for this maximum before connections are allocated.
pub const PIPELINE: usize = 512;
pub const PIECES_IN_FLIGHT: usize = 8;
const DEFAULT_REQUEST_LIMIT: usize = 16;
/// Pieces up to this size are fetched two or more at a time per peer, so that
/// its requests flow on from one piece into the next. A larger piece keeps
/// them flowing on its own, and a second one would only double what the peer
/// holds before verification.
const PIPELINED_PIECE: usize = 16 * 1024 * 1024;

pub fn piece_claims(meta: &Meta) -> usize {
    if meta.piece_length > PIPELINED_PIECE {
        return 1;
    }
    (PIPELINE * BLOCK)
        .div_ceil(meta.piece_length)
        .clamp(2, PIECES_IN_FLIGHT)
}

/// One piece's blocks: requested in order, stored as they arrive.
struct Blocks {
    index: usize,
    size: usize,
    data: Vec<u8>,
    received: Vec<bool>,
    /// Offset and length of each request when only parts of the piece are
    /// fetched; otherwise the piece's whole blocks in order.
    spans: Option<Vec<(usize, usize)>>,
    next: usize,
    pending: usize,
}

impl Blocks {
    /// Allocate once: queued pieces can complete out of order, and growing an
    /// ahead buffer while a verified result waits would add a transient copy.
    fn new(meta: &Meta, index: usize, v2_wire: bool) -> Self {
        let size = meta.wire_piece_size(index, v2_wire);
        let length = meta.piece_size(index);
        Self {
            index,
            size,
            data: vec![0; length],
            received: vec![false; size.div_ceil(BLOCK)],
            spans: None,
            next: 0,
            pending: 0,
        }
    }
    /// The offset and length of request `n`.
    fn span(&self, n: usize) -> (usize, usize) {
        match &self.spans {
            Some(spans) => spans[n],
            None => {
                let offset = n * BLOCK;
                (offset, (self.size - offset).min(BLOCK))
            }
        }
    }
    /// Which request a received block answers, if any.
    fn position(&self, offset: usize, length: usize) -> Option<usize> {
        match &self.spans {
            Some(spans) => spans
                .binary_search_by_key(&offset, |span| span.0)
                .ok()
                .filter(|n| spans[*n].1 == length),
            None => (offset.is_multiple_of(BLOCK)
                && offset < self.size
                && length == (self.size - offset).min(BLOCK))
            .then_some(offset / BLOCK),
        }
    }
}

#[cfg(test)]
pub fn handshake(
    stream: &mut dyn NetworkStream,
    hash: &[u8; 20],
    id: &[u8; 20],
    outgoing: bool,
) -> Result<bool> {
    handshake_deadline(
        stream,
        hash,
        id,
        outgoing,
        None,
        Instant::now() + Duration::from_secs(5),
    )
}

fn handshake_deadline(
    stream: &mut dyn NetworkStream,
    hash: &[u8; 20],
    id: &[u8; 20],
    outgoing: bool,
    stop: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<bool> {
    let mut packet = [0u8; 68];
    packet[0] = 19;
    packet[1..20].copy_from_slice(b"BitTorrent protocol");
    packet[25] = 0x10;
    packet[27] = 0;
    packet[28..48].copy_from_slice(hash);
    packet[48..].copy_from_slice(id);
    let mut response = [0; 68];
    if outgoing {
        write_all_deadline(stream, &packet, stop, deadline)?;
    }
    read_exact_deadline(stream, &mut response, stop, deadline)?;
    if response[0] != 19 || &response[1..20] != b"BitTorrent protocol" || response[28..48] != *hash
    {
        return Err("Invalid peer handshake".into());
    }
    if !outgoing {
        write_all_deadline(stream, &packet, stop, deadline)?;
    }
    Ok(response[25] & 0x10 != 0)
}

const CLOSED: &str = "Peer connection closed";
const EXPIRED: &str = "Peer exceeded read deadline";
const RESET: &str = "Peer read interrupted";
/// The deadline passed inside a message: the stream is out of step with its frames.
const PARTIAL: &str = "Peer stalled inside a message";

pub fn read_exact_deadline(
    stream: &mut dyn NetworkStream,
    buffer: &mut [u8],
    stop: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<()> {
    read_exact_from(stream, buffer, stop, deadline, false)
}

/// `inside` tells that bytes of this message were already read, so that an
/// expiry reports `PARTIAL` rather than `EXPIRED`.
fn read_exact_from(
    stream: &mut dyn NetworkStream,
    mut buffer: &mut [u8],
    stop: Option<&AtomicBool>,
    deadline: Instant,
    mut inside: bool,
) -> Result<()> {
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|_| "Could not configure peer reads")?;
    while !buffer.is_empty() {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("Download interrupted".into());
        }
        if Instant::now() >= deadline {
            return Err(if inside { PARTIAL } else { EXPIRED }.into());
        }
        match stream.read(buffer) {
            Ok(0) => return Err(CLOSED.into()),
            Ok(n) => {
                let (_, remaining) = buffer.split_at_mut(n);
                buffer = remaining;
                inside = true;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return Err(RESET.into()),
        }
    }
    Ok(())
}
pub fn write_all_deadline(
    stream: &mut dyn NetworkStream,
    mut buffer: &[u8],
    stop: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<()> {
    stream
        .set_write_timeout(Some(Duration::from_millis(100)))
        .map_err(|_| "Could not configure peer writes")?;
    while !buffer.is_empty() {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err("Download interrupted".into());
        }
        if Instant::now() >= deadline {
            return Err("Peer exceeded write deadline".into());
        }
        match stream.write(buffer) {
            Ok(0) => return Err("Peer connection closed".into()),
            Ok(n) => buffer = &buffer[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return Err("Peer write interrupted".into()),
        }
    }
    Ok(())
}
pub fn write_message(
    stream: &mut dyn NetworkStream,
    id: u8,
    payload: &[u8],
    stop: Option<&AtomicBool>,
) -> Result<()> {
    write_message_deadline(
        stream,
        id,
        payload,
        stop,
        Instant::now() + Duration::from_secs(15),
    )
}

fn write_message_deadline(
    stream: &mut dyn NetworkStream,
    id: u8,
    payload: &[u8],
    stop: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<()> {
    write_all_deadline(stream, &frame(id, payload)?, stop, deadline)
}
/// A length-prefixed message in one buffer: written at once, it leaves in one
/// segment instead of one per part, which matters most over the VPN where
/// every segment is its own encrypted datagram.
fn frame(id: u8, payload: &[u8]) -> Result<Vec<u8>> {
    let length = u32::try_from(payload.len().checked_add(1).ok_or("Message is too large")?)
        .map_err(|_| "Message is too large")?;
    let mut message = Vec::with_capacity(5 + payload.len());
    message.extend_from_slice(&length.to_be_bytes());
    message.push(id);
    message.extend_from_slice(payload);
    Ok(message)
}
/// Count payload bytes only after the socket accepts them, including a partial
/// write before a later network failure. Protocol headers are never charged.
pub fn write_payload_message(
    stream: &mut dyn NetworkStream,
    header: &[u8],
    mut payload: &[u8],
    stop: &AtomicBool,
    uploaded: &std::sync::atomic::AtomicU64,
) -> Result<()> {
    let length = header
        .len()
        .checked_add(payload.len())
        .and_then(|n| n.checked_add(1))
        .and_then(|n| u32::try_from(n).ok())
        .ok_or("Message is too large")?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut prefix = Vec::with_capacity(5 + header.len());
    prefix.extend_from_slice(&length.to_be_bytes());
    prefix.push(7);
    prefix.extend_from_slice(header);
    // The header leaves in its own write: the tunnel stream takes 16 KiB per
    // write, so a whole message would end in a 13-byte remainder that waits
    // for send space, measured 2.5 times slower over loopback WireGuard.
    write_all_deadline(stream, &prefix, Some(stop), deadline)?;
    stream
        .set_write_timeout(Some(Duration::from_millis(100)))
        .map_err(|_| "Could not configure peer writes")?;
    while !payload.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Err("Download interrupted".into());
        }
        if Instant::now() >= deadline {
            return Err("Peer exceeded write deadline".into());
        }
        match stream.write(payload) {
            Ok(0) => return Err("Peer connection closed".into()),
            Ok(n) => {
                super::add_payload(uploaded, n as u64);
                payload = &payload[n..];
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return Err("Peer write interrupted".into()),
        }
    }
    Ok(())
}
pub fn reserve_payload(
    stream: &mut dyn NetworkStream,
    aggregate: &super::RateGate,
    local: &super::RateGate,
    bytes: u64,
    stop: &AtomicBool,
) -> Result<()> {
    let mut keepalive = Instant::now();
    super::RateGate::reserve_pair_with(aggregate, local, bytes, stop, || {
        if keepalive.elapsed() >= Duration::from_secs(5) {
            write_all_deadline(
                stream,
                &[0; 4],
                Some(stop),
                Instant::now() + Duration::from_secs(5),
            )?;
            keepalive = Instant::now();
        }
        Ok(())
    })
}
pub fn read_message(
    stream: &mut dyn NetworkStream,
    stop: Option<&AtomicBool>,
) -> Result<(u8, Vec<u8>)> {
    read_bounded(
        stream,
        stop,
        Instant::now() + Duration::from_secs(15),
        message_limit(None),
    )
}

/// The largest message a peer may send. Once the piece count is known it is a
/// block, a bitfield, a proof or a PEX list, never metadata-sized: a download
/// connection then holds well under a megabyte instead of `MAX_META`.
pub fn message_limit(piece_count: Option<usize>) -> usize {
    piece_count.map_or(MAX_META, |count| count.div_ceil(8).max(64 * 1024)) + 1024
}

fn read_message_deadline(
    stream: &mut dyn NetworkStream,
    stop: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<(u8, Vec<u8>)> {
    read_bounded(stream, stop, deadline, message_limit(None))
}

fn read_bounded(
    stream: &mut dyn NetworkStream,
    stop: Option<&AtomicBool>,
    deadline: Instant,
    limit: usize,
) -> Result<(u8, Vec<u8>)> {
    let mut length = [0; 4];
    read_exact_deadline(stream, &mut length, stop, deadline)?;
    read_body(stream, length, stop, deadline, limit)
}
fn read_body(
    stream: &mut dyn NetworkStream,
    length: [u8; 4],
    stop: Option<&AtomicBool>,
    deadline: Instant,
    limit: usize,
) -> Result<(u8, Vec<u8>)> {
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 {
        return Ok((255, Vec::new()));
    }
    if length > limit {
        return Err("Peer message is too large".into());
    }
    let mut payload = vec![0; length];
    // Its length prefix is already read.
    read_exact_from(stream, &mut payload, stop, deadline, true)?;
    Ok((payload[0], payload[1..].to_vec()))
}
/// The extension handshake: `client` is the name it gives this side.
pub fn extended_handshake(meta: Option<&Meta>, port: u16, pex: bool, client: &str) -> Vec<u8> {
    let mut extensions = BTreeMap::new();
    extensions.insert(b"ut_metadata".to_vec(), Value::Int(i64::from(EXT_METADATA)));
    if pex && meta.is_some_and(|m| !m.private) {
        extensions.insert(b"ut_pex".to_vec(), Value::Int(i64::from(EXT_PEX)));
    }
    let mut fields = BTreeMap::new();
    fields.insert(b"m".to_vec(), Value::Dict(extensions));
    fields.insert(b"v".to_vec(), Value::Bytes(client.as_bytes().to_vec()));
    fields.insert(b"reqq".to_vec(), Value::Int(PIPELINE as i64));
    fields.insert(b"p".to_vec(), Value::Int(i64::from(port)));
    if let Some(meta) = meta {
        fields.insert(
            b"metadata_size".to_vec(),
            Value::Int(meta.info.len() as i64),
        );
    }
    let mut out = vec![0];
    out.extend(crate::bencode::encode(&Value::Dict(fields)));
    out
}

fn valid_spare_bits(bitfield: &[u8], count: usize) -> bool {
    count.is_multiple_of(8)
        || bitfield
            .get(count / 8)
            .is_none_or(|byte| byte & ((1u8 << (8 - count % 8)) - 1) == 0)
}

fn validate_bitfield(bitfield: &[u8], count: Option<usize>) -> Result<()> {
    if bitfield.len() > 1024 * 1024 {
        return Err("Bitfield exceeds limits".into());
    }
    if let Some(count) = count
        && (bitfield.len() != count.div_ceil(8) || !valid_spare_bits(bitfield, count))
    {
        return Err("Bitfield does not match metadata piece count".into());
    }
    Ok(())
}

impl Peer {
    pub fn connect(
        address: SocketAddr,
        hash: &[u8; 20],
        id: &[u8; 20],
        settings: PeerSettings<'_>,
    ) -> Result<Self> {
        Self::connect_with_stop(address, hash, id, settings, None, None)
    }

    pub fn connect_cancellable(
        address: SocketAddr,
        hash: &[u8; 20],
        id: &[u8; 20],
        settings: PeerSettings<'_>,
        stop: &AtomicBool,
    ) -> Result<Self> {
        Self::connect_with_stop(address, hash, id, settings, Some(stop), None)
    }

    pub fn connect_before(
        address: SocketAddr,
        hash: &[u8; 20],
        id: &[u8; 20],
        settings: PeerSettings<'_>,
        deadline: Instant,
    ) -> Result<Self> {
        Self::connect_with_stop(address, hash, id, settings, None, Some(deadline))
    }

    fn connect_with_stop(
        address: SocketAddr,
        hash: &[u8; 20],
        id: &[u8; 20],
        settings: PeerSettings<'_>,
        stop: Option<&AtomicBool>,
        end: Option<Instant>,
    ) -> Result<Self> {
        let PeerSettings {
            meta,
            port,
            pex,
            client_name,
            v2_wire,
            counters,
            download_gate,
            local_download_gate,
            network,
            serving,
        } = settings;
        // Standard-library connects cannot be cancelled in flight. One
        // bounded attempt avoids resetting the handshake on slower networks;
        // the parallel scheduler isolates this wait from established peers.
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("Download interrupted".into());
        }
        let connect_timeout = if stop.is_some() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(2)
        };
        let connect_timeout = match end {
            Some(deadline) => connect_timeout.min(
                deadline
                    .checked_duration_since(Instant::now())
                    .filter(|remaining| !remaining.is_zero())
                    .ok_or("Torrent metadata deadline exceeded")?,
            ),
            None => connect_timeout,
        };
        let connection = network.connect(address, connect_timeout);
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("Download interrupted".into());
        }
        let mut stream = connection?;
        // A VPN that accepts connections itself (Proton's VPN Accelerator)
        // connects even a dead peer at once: only the handshake tells. Live
        // peers answered within 0.8 s through it (p99, torrent-benchmark.md),
        // so a download waits 3 seconds for the answer, metadata 5.
        let wait = Duration::from_secs(if stop.is_some() { 3 } else { 5 });
        let deadline = end
            .unwrap_or(Instant::now() + wait)
            .min(Instant::now() + wait);
        let extensions = match handshake_deadline(&mut *stream, hash, id, true, stop, deadline) {
            Ok(extensions) => extensions,
            // Peers that require encryption hang up on a plaintext handshake.
            Err(e) if e == CLOSED || e == RESET => {
                let connection = network.connect(address, connect_timeout);
                if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err("Download interrupted".into());
                }
                stream = super::mse::initiate(connection?, hash, stop, deadline)?;
                handshake_deadline(&mut *stream, hash, id, true, stop, deadline)?
            }
            Err(e) => return Err(e),
        };
        let settings = PeerSettings {
            meta,
            port,
            pex,
            client_name,
            v2_wire,
            counters,
            download_gate,
            local_download_gate,
            network,
            serving,
        };
        Self::open(stream, extensions, settings, stop, deadline)
    }

    /// Answers an incoming peer whose handshake was already read, then asks
    /// for its pieces as an outgoing connection would.
    pub fn accept(
        inbound: Inbound,
        id: &[u8; 20],
        settings: PeerSettings<'_>,
        stop: &AtomicBool,
    ) -> Result<Self> {
        let Inbound {
            mut stream,
            hash,
            extensions,
            ..
        } = inbound;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut packet = [0u8; 68];
        packet[0] = 19;
        packet[1..20].copy_from_slice(b"BitTorrent protocol");
        packet[25] = 0x10;
        packet[28..48].copy_from_slice(&hash);
        packet[48..].copy_from_slice(id);
        write_all_deadline(&mut *stream, &packet, Some(stop), deadline)?;
        Self::open(stream, extensions, settings, Some(stop), deadline)
    }

    fn open(
        mut stream: Box<dyn NetworkStream>,
        extensions: bool,
        settings: PeerSettings<'_>,
        stop: Option<&AtomicBool>,
        deadline: Instant,
    ) -> Result<Self> {
        let PeerSettings {
            meta,
            port,
            pex,
            client_name,
            v2_wire,
            counters,
            download_gate,
            local_download_gate,
            serving,
            ..
        } = settings;
        if extensions {
            write_message_deadline(
                &mut *stream,
                20,
                &extended_handshake(meta, port, pex, client_name),
                stop,
                deadline,
            )?;
        }
        let upload = match serving {
            Some(serving) => {
                // Even empty: a peer must not take this side for a seed.
                let (version, announced) = serving.pieces.snapshot();
                write_message_deadline(&mut *stream, 5, &announced, stop, deadline)?;
                Some(Upload {
                    serving,
                    announced,
                    version,
                    interested: false,
                    unchoked: false,
                    requests: VecDeque::new(),
                    metadata: VecDeque::new(),
                    served: super::Served::default(),
                    last_block: Arc::default(),
                })
            }
            None => None,
        };
        write_message_deadline(&mut *stream, 2, &[], stop, deadline)?;
        Ok(Self {
            stream,
            v2_wire,
            counters,
            download_gate,
            local_download_gate,
            metadata_id: None,
            pex_id: None,
            metadata_size: None,
            bitfield: Vec::new(),
            choked: true,
            extensions,
            discovered: Vec::new(),
            pex_allowed: pex && meta.is_some_and(|m| !m.private),
            piece_count: meta.map(Meta::count),
            bitfield_received: false,
            availability_known: false,
            request_limit: DEFAULT_REQUEST_LIMIT,
            request_sent: None,
            request_rtt: None,
            ahead: VecDeque::new(),
            haves: Vec::new(),
            upload,
            fresh: false,
            done: None,
            pex_out: None,
            cancelled: VecDeque::new(),
        })
    }

    /// Passes the download's swarm on to this peer, at `address`, once a
    /// minute, when PEX is allowed (never for a private torrent). The first
    /// message waits a minute too, so a short connection sends none.
    pub fn share_swarm(&mut self, swarm: Arc<Swarm>, address: SocketAddr) {
        if self.pex_allowed {
            self.pex_out = Some(PexOut {
                swarm,
                sent: BTreeSet::new(),
                next: Instant::now() + PEX_EVERY,
                own: address,
            });
        }
    }

    /// Sends the peers added to and dropped from the swarm since the last
    /// message, when one is due and the peer takes `ut_pex`.
    pub fn send_pex(&mut self, stop: &AtomicBool) -> Result<()> {
        let (Some(out), Some(ext)) = (&mut self.pex_out, self.pex_id) else {
            return Ok(());
        };
        if Instant::now() < out.next {
            return Ok(());
        }
        out.next = Instant::now() + PEX_EVERY;
        let now: BTreeSet<SocketAddr> = out
            .swarm
            .get()
            .into_iter()
            .filter(|peer| *peer != out.own)
            .collect();
        let added: Vec<_> = now.difference(&out.sent).take(PEX_MAX).copied().collect();
        let dropped: Vec<_> = out.sent.difference(&now).take(PEX_MAX).copied().collect();
        if added.is_empty() && dropped.is_empty() {
            return Ok(());
        }
        for peer in &dropped {
            out.sent.remove(peer);
        }
        out.sent.extend(&added);
        let mut payload = vec![ext];
        payload.extend(pex_message(&added, &dropped));
        write_message(&mut *self.stream, 20, &payload, Some(stop))
    }

    /// Pieces of this download verified meanwhile through other peers are
    /// abandoned here, with their outstanding requests cancelled.
    pub fn watch(&mut self, done: Arc<Pieces>) {
        self.done = Some(done);
    }

    /// Read the initial availability and unchoke before assigning any payload
    /// piece. Peers which omit a bitfield retain unknown availability; an
    /// advertised all-zero bitfield is explicitly unavailable.
    pub fn prepare_download(&mut self, meta: &Meta, stop: &AtomicBool) -> Result<()> {
        self.bind_metadata(meta)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..128 {
            if stop.load(Ordering::Acquire) {
                return Err("Download interrupted".into());
            }
            if !self.choked {
                return Ok(());
            }
            let read = read_bounded(
                &mut *self.stream,
                Some(stop),
                deadline,
                message_limit(self.piece_count),
            );
            let (id, payload) = match read {
                Ok(message) => message,
                // It may unchoke later; meanwhile it fetches from this side.
                // An expiry inside a message (`PARTIAL`) ends the connection.
                Err(e) if e == EXPIRED && self.interested() => return Ok(()),
                Err(e) => return Err(e),
            };
            self.ancillary(id, &payload)?;
            self.upload(meta, stop, UPLOAD_BATCH)?;
        }
        if self.interested() {
            return Ok(());
        }
        Err("Peer keeps the download choked".into())
    }

    /// Whether the peer is interested in what this side uploads.
    fn interested(&self) -> bool {
        self.upload.as_ref().is_some_and(|upload| upload.interested)
    }

    /// Shares completed payload uploads with the coordinator. Interest and
    /// metadata requests do not count as payload activity.
    pub fn watch_uploads(&mut self, last: Arc<Mutex<Option<Instant>>>) {
        if let Some(upload) = &mut self.upload {
            upload.last_block = last;
        }
    }

    /// Whether availability or choking changed since the last call.
    pub fn take_fresh(&mut self) -> bool {
        std::mem::take(&mut self.fresh)
    }

    pub fn availability(&self) -> Option<&[u8]> {
        self.availability_known.then_some(self.bitfield.as_slice())
    }

    pub fn has_piece(&self, index: usize) -> bool {
        self.piece_count.is_none_or(|count| index < count)
            && (!self.availability_known
                || self
                    .bitfield
                    .get(index / 8)
                    .is_some_and(|byte| byte & (0x80 >> (index % 8)) != 0))
    }

    /// One message, within what this peer may send at this point.
    fn read(&mut self, stop: &AtomicBool) -> Result<(u8, Vec<u8>)> {
        read_bounded(
            &mut *self.stream,
            Some(stop),
            Instant::now() + Duration::from_secs(15),
            message_limit(self.piece_count),
        )
    }

    fn bind_metadata(&mut self, meta: &Meta) -> Result<()> {
        let count = meta.count();
        if self.piece_count.is_some_and(|old| old != count) {
            return Err("Peer metadata piece count changed".into());
        }
        if self.bitfield_received {
            validate_bitfield(&self.bitfield, Some(count))?;
        } else if self.bitfield.len() > count.div_ceil(8)
            || !valid_spare_bits(&self.bitfield, count)
        {
            return Err("Have index exceeds metadata piece count".into());
        }
        self.piece_count = Some(count);
        Ok(())
    }

    fn ancillary(&mut self, id: u8, payload: &[u8]) -> Result<()> {
        match id {
            0 => {
                if !payload.is_empty() {
                    return Err("Invalid choke message".into());
                }
                self.choked = true;
                self.fresh = true;
            }
            1 => {
                if !payload.is_empty() {
                    return Err("Invalid unchoke message".into());
                }
                self.choked = false;
                self.fresh = true;
            }
            4 => {
                if payload.len() != 4 {
                    return Err("Invalid have message".into());
                }
                let n = u32::from_be_bytes(payload.try_into().map_err(|_| "Invalid have index")?)
                    as usize;
                if n >= 8 * 1024 * 1024 {
                    return Err("Have index exceeds limits".into());
                }
                if self.piece_count.is_some_and(|count| n >= count) {
                    return Err("Have index exceeds metadata piece count".into());
                }
                if self.bitfield.len() <= n / 8 {
                    self.bitfield.resize(n / 8 + 1, 0);
                }
                self.bitfield[n / 8] |= 0x80 >> (n % 8);
                self.availability_known = true;
                self.fresh = true;
            }
            5 => {
                if self.bitfield_received {
                    return Err("Peer sent a repeated bitfield".into());
                }
                validate_bitfield(payload, self.piece_count)?;
                self.bitfield = payload.to_vec();
                self.bitfield_received = true;
                self.availability_known = true;
                self.fresh = true;
            }
            20 if payload.first() == Some(&0) => {
                let v = crate::bencode::parse(&payload[1..])?;
                // Like libtorrent and Transmission, ignore a nonpositive hint.
                if let Some(Value::Int(n)) = value_field(&v, b"reqq")
                    && let Some(n) = usize::try_from(*n).ok().filter(|n| *n > 0)
                {
                    self.request_limit = n.min(PIPELINE);
                }
                if let Some(m) = value_field(&v, b"m") {
                    for (key, slot) in [
                        (b"ut_metadata".as_slice(), &mut self.metadata_id),
                        (b"ut_pex".as_slice(), &mut self.pex_id),
                    ] {
                        if let Some(Value::Int(n)) = value_field(m, key) {
                            *slot = u8::try_from(*n).ok().filter(|n| *n != 0);
                        }
                    }
                }
                if let Some(Value::Int(n)) = value_field(&v, b"metadata_size") {
                    let n = usize::try_from(*n).map_err(|_| "Invalid metadata size")?;
                    if !(1..=MAX_META).contains(&n) {
                        return Err("Peer metadata is too large".into());
                    }
                    self.metadata_size = Some(n);
                }
            }
            20 if payload.first() == Some(&EXT_PEX) && self.pex_allowed => {
                self.discovered
                    .extend(super::discovery::pex_peers(&payload[1..])?);
                self.discovered.truncate(1000);
            }
            2 | 3 if let Some(upload) = &mut self.upload => upload.interested = id == 2,
            20 if payload.first() == Some(&EXT_METADATA)
                && let Some(upload) = &mut self.upload =>
            {
                let v = crate::bencode::parse(&payload[1..])?;
                if let Some(Value::Int(0)) = value_field(&v, b"msg_type")
                    && let Some(Value::Int(piece)) = value_field(&v, b"piece")
                    && upload.metadata.len() < 16
                {
                    let piece = usize::try_from(*piece).map_err(|_| "Negative metadata index")?;
                    upload.metadata.push_back(piece);
                }
            }
            6 | 8 if let Some(upload) = &mut self.upload => {
                if payload.len() != 12 {
                    return Err("Invalid block request".into());
                }
                let request: [u32; 3] = std::array::from_fn(|i| {
                    u32::from_be_bytes(payload[4 * i..4 * i + 4].try_into().unwrap())
                });
                if id == 8 {
                    upload.requests.retain(|queued| *queued != request);
                } else if upload.unchoked && upload.requests.len() < PIPELINE {
                    // Requests beyond the announced queue are dropped, as
                    // are those sent while choked.
                    upload.requests.push_back(request);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Announces newly verified pieces, unchokes an interested peer and
    /// serves a few of its requests within the upload quotas. Never waits for
    /// quota: the download on this connection goes on meanwhile.
    fn upload(&mut self, meta: &Meta, stop: &AtomicBool, batch: usize) -> Result<()> {
        let complete = self.complete();
        let Some(upload) = &mut self.upload else {
            return Ok(());
        };
        if upload.serving.pieces.version.load(Ordering::Acquire) != upload.version {
            let (version, pieces) = upload.serving.pieces.snapshot();
            upload.version = version;
            for (index, (old, new)) in upload.announced.iter_mut().zip(&pieces).enumerate() {
                let added = *new & !*old;
                *old = *new;
                // A seed needs none of them.
                for bit in (0..8).filter(|bit| !complete && added & (0x80 >> bit) != 0) {
                    self.haves
                        .extend(frame(4, &((index * 8 + bit) as u32).to_be_bytes())?);
                }
            }
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        while let Some(piece) = upload.metadata.pop_front() {
            let ext = self
                .metadata_id
                .ok_or("Metadata extension has not been negotiated")?;
            if piece >= meta.info.len().div_ceil(BLOCK) {
                return Err("Metadata index is out of bounds".into());
            }
            let header = value_dict(&[
                (b"msg_type", Value::Int(1)),
                (b"piece", Value::Int(piece as i64)),
                (b"total_size", Value::Int(meta.info.len() as i64)),
            ]);
            let mut reply = vec![ext];
            reply.extend(crate::bencode::encode(&header));
            let start = piece * BLOCK;
            reply.extend_from_slice(&meta.info[start..(start + BLOCK).min(meta.info.len())]);
            write_message_deadline(&mut *self.stream, 20, &reply, Some(stop), deadline)?;
        }
        if !upload.interested || complete {
            return Ok(());
        }
        if !upload.unchoked {
            write_message_deadline(&mut *self.stream, 1, &[], Some(stop), deadline)?;
            upload.unchoked = true;
        }
        for _ in 0..batch {
            let Some(&[index, offset, length]) = upload.requests.front() else {
                break;
            };
            let (index, offset, length) = (index as usize, offset as usize, length as usize);
            if index >= meta.count()
                || length == 0
                || length > BLOCK
                || offset
                    .checked_add(length)
                    .is_none_or(|end| end > meta.wire_piece_size(index, self.v2_wire))
            {
                return Err("Block request is out of bounds".into());
            }
            let held = upload.announced[index / 8] & (0x80 >> (index % 8)) != 0;
            if !held {
                upload.requests.pop_front();
                continue;
            }
            if !super::RateGate::try_reserve_pair(
                &upload.serving.upload_gate,
                &upload.serving.local_upload_gate,
                length as u64,
                stop,
            )? {
                break;
            }
            upload.requests.pop_front();
            let (base, span) = (&upload.serving.base, offset..offset + length);
            let block = upload.served.block(meta, base, index, span)?;
            let mut header = [0; 8];
            header[..4].copy_from_slice(&(index as u32).to_be_bytes());
            header[4..].copy_from_slice(&(offset as u32).to_be_bytes());
            write_payload_message(
                &mut *self.stream,
                &header,
                &block,
                stop,
                &self.counters.uploaded,
            )?;
            *upload
                .last_block
                .lock()
                .map_err(|_| "Peer upload state lock is poisoned")? = Some(Instant::now());
        }
        Ok(())
    }

    /// Whether the peer advertises every piece.
    fn complete(&self) -> bool {
        self.availability_known
            && self.piece_count.is_some_and(|count| {
                self.bitfield
                    .iter()
                    .map(|b| b.count_ones() as usize)
                    .sum::<usize>()
                    == count
            })
    }

    /// Between pieces, answers a peer that fetches from this side: reads the
    /// messages already arrived, then serves its requests. True while
    /// requests remain, so the caller checks back soon.
    pub fn serve_between_pieces(&mut self, meta: &Meta, stop: &AtomicBool) -> Result<bool> {
        // Blocks requested ahead may still arrive: they are read with the
        // next piece.
        if self.upload.is_none() || !self.ahead.is_empty() {
            return Ok(false);
        }
        if !self.haves.is_empty() {
            write_all_deadline(
                &mut *self.stream,
                &std::mem::take(&mut self.haves),
                Some(stop),
                Instant::now() + Duration::from_secs(15),
            )?;
        }
        self.stream
            .set_read_timeout(Some(Duration::from_millis(1)))
            .map_err(|_| "Could not configure peer reads")?;
        for _ in 0..IDLE_UPLOAD_BATCH {
            let mut first = [0; 1];
            match self.stream.read(&mut first) {
                Ok(0) => return Err(CLOSED.into()),
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    break;
                }
                Err(_) => return Err(RESET.into()),
            }
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut rest = [0; 3];
            read_exact_from(&mut *self.stream, &mut rest, Some(stop), deadline, true)?;
            let (id, payload) = read_body(
                &mut *self.stream,
                [first[0], rest[0], rest[1], rest[2]],
                Some(stop),
                deadline,
                message_limit(self.piece_count),
            )?;
            if id == 7 {
                let piece = payload
                    .get(..4)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
                if piece.is_some_and(|piece| self.cancelled.contains(&(piece as usize))) {
                    continue;
                }
                return Err("Unsolicited or inconsistent piece block".into());
            }
            if id != 255 {
                self.ancillary(id, &payload)?;
            }
        }
        self.upload(meta, stop, IDLE_UPLOAD_BATCH)?;
        Ok(self
            .upload
            .as_ref()
            .is_some_and(|upload| !upload.requests.is_empty()))
    }
    pub fn metadata(
        &mut self,
        expected_v1: Option<[u8; 20]>,
        expected_v2: Option<[u8; 32]>,
        stop: &AtomicBool,
    ) -> Result<Meta> {
        self.metadata_before(expected_v1, expected_v2, stop, None)
    }

    pub fn metadata_before(
        &mut self,
        expected_v1: Option<[u8; 20]>,
        expected_v2: Option<[u8; 32]>,
        stop: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Result<Meta> {
        if !self.extensions {
            return Err("Peer does not provide metadata".into());
        }
        let started = Instant::now();
        let handshake_deadline = deadline.unwrap_or(started + Duration::from_secs(5));
        for _ in 0..64 {
            if stop.load(Ordering::Relaxed) {
                return Err("Download interrupted".into());
            }
            if self.metadata_id.is_some() && self.metadata_size.is_some() {
                break;
            }
            let (id, payload) =
                read_message_deadline(&mut *self.stream, Some(stop), handshake_deadline)?;
            self.ancillary(id, &payload)?;
        }
        let ext = self.metadata_id.ok_or("Missing metadata extension")?;
        let size = self.metadata_size.ok_or("Missing metadata size")?;
        // Anchor the whole exchange to entry, allowing one round trip per block.
        let deadline = deadline.unwrap_or(
            started
                + Duration::from_secs(5)
                + Duration::from_millis(250) * size.div_ceil(BLOCK) as u32,
        );
        let mut info = vec![0; size];
        for piece in 0..size.div_ceil(BLOCK) {
            if stop.load(Ordering::Relaxed) {
                return Err("Download interrupted".into());
            }
            let request = value_dict(&[
                (b"msg_type", Value::Int(0)),
                (b"piece", Value::Int(piece as i64)),
            ]);
            let mut request_bytes = vec![ext];
            request_bytes.extend(crate::bencode::encode(&request));
            write_message_deadline(&mut *self.stream, 20, &request_bytes, Some(stop), deadline)?;
            let mut received = false;
            for _ in 0..128 {
                if stop.load(Ordering::Relaxed) {
                    return Err("Download interrupted".into());
                }
                let (id, payload) = read_message_deadline(&mut *self.stream, Some(stop), deadline)?;
                if id == 20 && payload.first() == Some(&EXT_METADATA) {
                    let (header, length) = crate::bencode::parse_prefix(&payload[1..])?;
                    let kind = match value_field(&header, b"msg_type") {
                        Some(Value::Int(n)) => *n,
                        _ => return Err("Invalid metadata response".into()),
                    };
                    let index = match value_field(&header, b"piece") {
                        Some(Value::Int(n)) => {
                            usize::try_from(*n).map_err(|_| "Invalid metadata index")?
                        }
                        _ => return Err("Missing metadata index".into()),
                    };
                    if index != piece {
                        continue;
                    }
                    if kind == 2 {
                        return Err("Peer rejected metadata request".into());
                    }
                    if kind != 1 {
                        continue;
                    }
                    let actual_size = match value_field(&header, b"total_size") {
                        Some(Value::Int(n)) => {
                            usize::try_from(*n).map_err(|_| "Invalid metadata size")?
                        }
                        _ => return Err("Missing metadata size".into()),
                    };
                    let block = &payload[1 + length..];
                    let start = piece * BLOCK;
                    let n = (size - start).min(BLOCK);
                    if actual_size != size || block.len() != n {
                        return Err("Metadata block mismatch".into());
                    }
                    info[start..start + n].copy_from_slice(block);
                    received = true;
                    break;
                }
                self.ancillary(id, &payload)?;
            }
            if !received {
                return Err("Missing metadata block".into());
            }
        }
        if expected_v1.is_some_and(|v| crate::crypto::sha1(&info) != v)
            || expected_v2.is_some_and(|v| crate::crypto::sha256(&info) != v)
        {
            return Err("Metadata hash mismatch".into());
        }
        let mut encoded = b"d4:info".to_vec();
        encoded.extend_from_slice(&info);
        encoded.push(b'e');
        let meta = Meta::from_info(info, encoded)?;
        self.bind_metadata(&meta)?;
        Ok(meta)
    }
    /// A verified piece, first fetching its v2 hash from the peer when the
    /// metadata lacks it. `upcoming` names the piece to fetch next, if known:
    /// its first blocks are requested while this one's last blocks arrive, and
    /// the next call must then be for that piece.
    pub fn fetch_piece(
        &mut self,
        meta: &mut Meta,
        index: usize,
        upcoming: &mut dyn FnMut(usize) -> Option<usize>,
        stop: &AtomicBool,
    ) -> Result<Vec<u8>> {
        self.ready_for(meta, index, stop)?;
        if needs_hashes(meta, index) {
            self.fetch_hashes(meta, index, stop)?;
        }
        self.download_piece(meta, index, upcoming, stop)
    }
    /// A piece whose hash the metadata already holds: shared metadata stays unchanged.
    pub fn fetch_known_piece(
        &mut self,
        meta: &Meta,
        index: usize,
        upcoming: &mut dyn FnMut(usize) -> Option<usize>,
        stop: &AtomicBool,
    ) -> Result<Vec<u8>> {
        self.ready_for(meta, index, stop)?;
        if needs_hashes(meta, index) {
            return Err("V2 hash mismatch".into());
        }
        self.download_piece(meta, index, upcoming, stop)
    }
    /// A known piece of which this side already holds every byte outside
    /// `ranges`, given in `data`: only those ranges are requested, at any
    /// offset, and the whole piece is then verified.
    pub fn fetch_piece_ranges(
        &mut self,
        meta: &Meta,
        index: usize,
        data: Vec<u8>,
        ranges: &[(usize, usize)],
        stop: &AtomicBool,
    ) -> Result<Vec<u8>> {
        if index >= meta.count() || data.len() != meta.piece_size(index) || self.v2_wire {
            return Err("Invalid partial piece".into());
        }
        let mut spans = Vec::new();
        let mut end = 0;
        for &(start, length) in ranges {
            if start < end
                || start
                    .checked_add(length)
                    .is_none_or(|last| last > data.len())
            {
                return Err("Invalid partial piece".into());
            }
            end = start + length;
            spans.extend(
                (start..end)
                    .step_by(BLOCK)
                    .map(|offset| (offset, (end - offset).min(BLOCK))),
            );
        }
        if spans.is_empty() {
            return if meta.verify(index, &data) {
                Ok(data)
            } else {
                Err("Piece hash mismatch".into())
            };
        }
        if !self.ahead.is_empty() {
            return Err("Peer pipeline skipped a requested piece".into());
        }
        self.ready_for(meta, index, stop)?;
        if needs_hashes(meta, index) {
            return Err("V2 hash mismatch".into());
        }
        self.ahead.push_front(Blocks {
            index,
            size: data.len(),
            data,
            received: vec![false; spans.len()],
            spans: Some(spans),
            next: 0,
            pending: 0,
        });
        self.download_piece(meta, index, &mut |_| None, stop)
    }
    fn ready_for(&mut self, meta: &Meta, index: usize, stop: &AtomicBool) -> Result<()> {
        if index >= meta.count() {
            return Err("Invalid piece index".into());
        }
        if self.ahead.front().is_some_and(|ahead| ahead.index != index) {
            return Err("Peer pipeline skipped a requested piece".into());
        }
        // A choking peer discards the requests sent ahead.
        if self.choked && !self.ahead.is_empty() {
            self.ahead.clear();
            return Err("Peer choked a pipelined piece".into());
        }
        self.prepare_download(meta, stop)?;
        if !self.has_piece(index) {
            return Err("Peer does not advertise the requested piece".into());
        }
        Ok(())
    }
    fn download_piece(
        &mut self,
        meta: &Meta,
        index: usize,
        upcoming: &mut dyn FnMut(usize) -> Option<usize>,
        stop: &AtomicBool,
    ) -> Result<Vec<u8>> {
        self.download_piece_with_timeout(meta, index, upcoming, stop, Duration::from_secs(120))
    }

    fn download_piece_with_timeout(
        &mut self,
        meta: &Meta,
        index: usize,
        upcoming: &mut dyn FnMut(usize) -> Option<usize>,
        stop: &AtomicBool,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let aggregate = self.download_gate.clone();
        let local = self.local_download_gate.clone();
        let _aggregate_use = aggregate.participate();
        let _local_use = (!Arc::ptr_eq(&aggregate, &local)).then(|| local.participate());
        let mut current = self
            .ahead
            .pop_front()
            .unwrap_or_else(|| Blocks::new(meta, index, self.v2_wire));
        let mut deadline = Instant::now() + timeout;
        let mut messages = current.received.len() * 8 + 256;
        while current.received.iter().any(|v| !v) {
            if self.done.as_ref().is_some_and(|done| done.has(index)) {
                let mut cancels = Vec::new();
                for block in (0..current.next).filter(|block| !current.received[*block]) {
                    let (offset, length) = current.span(block);
                    let mut cancel = Vec::with_capacity(12);
                    cancel.extend_from_slice(&(index as u32).to_be_bytes());
                    cancel.extend_from_slice(&(offset as u32).to_be_bytes());
                    cancel.extend_from_slice(&(length as u32).to_be_bytes());
                    cancels.extend(frame(8, &cancel)?);
                }
                write_all_deadline(
                    &mut *self.stream,
                    &cancels,
                    Some(stop),
                    Instant::now() + Duration::from_secs(15),
                )?;
                if self.cancelled.len() == 8 {
                    self.cancelled.pop_front();
                }
                self.cancelled.push_back(index);
                return Err(ABANDONED.into());
            }
            if Instant::now() >= deadline || messages == 0 {
                return Err("Peer did not provide the requested piece".into());
            }
            messages -= 1;
            if stop.load(Ordering::Relaxed) {
                return Err("Download interrupted".into());
            }
            if self.choked {
                // Our handshake never enables BEP 6: CHOKE discards requests.
                self.ahead.clear();
                return Err("Peer choked a pipelined piece".into());
            }
            // Reserve at most two observed round trips of quota (4..100 ms),
            // then drain its replies. At low latency, small batches avoid
            // introducing a long pause just to assemble the next requests.
            // Unlimited refills use nonblocking credit checks in case a limit
            // is enabled meanwhile.
            let rate = [aggregate.share(), local.share()]
                .into_iter()
                .filter(|rate| *rate != 0)
                .min();
            let pipeline = rate.map_or(self.request_limit, |rate| {
                let horizon = self.request_rtt.map_or(Duration::from_millis(100), |rtt| {
                    (rtt * 2).clamp(Duration::from_millis(4), Duration::from_millis(100))
                });
                let bytes = u128::from(rate) * horizon.as_nanos() / 1_000_000_000;
                self.request_limit
                    .min((bytes / BLOCK as u128).max(1) as usize)
            });
            let in_flight =
                current.pending + self.ahead.iter().map(|a| a.pending).sum::<usize>() > 0;
            // The requests of one round leave in one write. Once this piece
            // is all requested, the pipeline continues into the next one, so it
            // does not drain for a round trip at every piece boundary.
            let mut requests = Vec::new();
            loop {
                // Drain a limited batch completely before reserving another.
                // Refilling one block of credit per arriving response keeps a
                // nearly empty window alive forever on a high-latency link.
                if rate.is_some() && in_flight {
                    break;
                }
                let ahead: usize = self.ahead.iter().map(|ahead| ahead.pending).sum();
                if current.pending + ahead >= pipeline {
                    break;
                }
                let ahead_unrequested = self.ahead.iter().any(|a| a.next < a.received.len());
                if current.next == current.received.len() && !ahead_unrequested {
                    if pipeline <= 1 || self.ahead.len() >= piece_claims(meta) - 1 {
                        break;
                    }
                    // Only a piece whose hash is known goes ahead: fetching a
                    // v2 proof reads messages outside this loop.
                    match upcoming(self.ahead.len()) {
                        Some(next)
                            if next != index
                                && next < meta.count()
                                && !self.ahead.iter().any(|a| a.index == next)
                                && self.has_piece(next)
                                && !needs_hashes(meta, next) =>
                        {
                            self.ahead.push_back(Blocks::new(meta, next, self.v2_wire));
                        }
                        _ => break,
                    }
                }
                let target = if current.next < current.received.len() {
                    &mut current
                } else {
                    // A slow last block must not let the next piece outgrow
                    // the blocks it holds while ahead.
                    match self.ahead.iter_mut().find(|a| a.next < a.received.len()) {
                        Some(ahead) if pipeline > 1 => ahead,
                        _ => break,
                    }
                };
                let (offset, length) = target.span(target.next);
                let waiting = Instant::now();
                if in_flight {
                    if !super::RateGate::try_reserve_pair(
                        &self.download_gate,
                        &self.local_download_gate,
                        length as u64,
                        stop,
                    )? {
                        break;
                    }
                } else {
                    reserve_payload(
                        &mut *self.stream,
                        &self.download_gate,
                        &self.local_download_gate,
                        length as u64,
                        stop,
                    )?;
                }
                // Rate waits are outside both the piece's network deadline and
                // the fresh per-message deadline established below.
                deadline = deadline
                    .checked_add(waiting.elapsed())
                    .ok_or("Peer deadline overflow")?;
                let mut request = Vec::with_capacity(12);
                request.extend_from_slice(&(target.index as u32).to_be_bytes());
                request.extend_from_slice(&(offset as u32).to_be_bytes());
                request.extend_from_slice(&(length as u32).to_be_bytes());
                requests.extend(frame(6, &request)?);
                target.next += 1;
                target.pending += 1;
            }
            if !requests.is_empty() {
                if !self.haves.is_empty() {
                    requests.splice(0..0, std::mem::take(&mut self.haves));
                }
                write_all_deadline(
                    &mut *self.stream,
                    &requests,
                    Some(stop),
                    Instant::now() + Duration::from_secs(15),
                )?;
                if !in_flight {
                    self.request_sent = Some(Instant::now());
                }
            }
            let reading = Instant::now();
            let (id, payload) = read_bounded(
                &mut *self.stream,
                Some(stop),
                deadline.min(reading + Duration::from_secs(15)),
                message_limit(self.piece_count),
            )?;
            if id == 255 && reading.elapsed() >= Duration::from_secs(1) {
                // A deliberately paced peer keeps its connection alive while
                // waiting for payload credit, but cannot extend stalled block
                // requests. Rapid keepalives still consume the message budget.
                messages += 1;
                continue;
            }
            if id == 7 {
                if payload.len() < 8 {
                    return Err("Truncated piece block".into());
                }
                let piece =
                    u32::from_be_bytes(payload[..4].try_into().map_err(|_| "Invalid piece index")?)
                        as usize;
                let offset = u32::from_be_bytes(
                    payload[4..8]
                        .try_into()
                        .map_err(|_| "Invalid piece offset")?,
                ) as usize;
                // Blocks already on their way when a piece was abandoned.
                if self.cancelled.contains(&piece)
                    && piece != current.index
                    && !self.ahead.iter().any(|ahead| ahead.index == piece)
                {
                    messages += 1;
                    continue;
                }
                let target = if piece == current.index {
                    Some(&mut current)
                } else {
                    self.ahead.iter_mut().find(|ahead| ahead.index == piece)
                };
                let Some((target, block)) = target.and_then(|target| {
                    target
                        .position(offset, payload.len() - 8)
                        .filter(|block| *block < target.next)
                        .map(|block| (target, block))
                }) else {
                    return Err("Unsolicited or inconsistent piece block".into());
                };
                if let Some(sent) = self.request_sent.take() {
                    let sample = sent.elapsed().min(Duration::from_millis(50));
                    self.request_rtt = Some(
                        self.request_rtt
                            .map_or(sample, |old| (old * 3 + sample) / 4),
                    );
                }
                super::add_payload(&self.counters.downloaded, (payload.len() - 8) as u64);
                if !target.received[block] {
                    target.data[offset..offset + payload.len() - 8].copy_from_slice(&payload[8..]);
                    target.received[block] = true;
                    target.pending -= 1;
                    deadline = Instant::now() + timeout;
                    // A block of the next piece is that piece's progress,
                    // not a message this one waited through.
                    if piece != index {
                        messages += 1;
                    }
                }
            } else {
                self.ancillary(id, &payload)?;
                // Upload traffic is not a message this piece waited through.
                if matches!(id, 2 | 3 | 6 | 8) {
                    messages += 1;
                }
            }
            self.upload(meta, stop, UPLOAD_BATCH)?;
        }
        let data = current.data;
        if !meta.verify(index, &data) {
            return Err("Piece hash mismatch".into());
        }
        if stop.load(Ordering::Acquire) {
            return Err("Download interrupted".into());
        }
        // A peer may close after sending its final permitted block. HAVE is an
        // advisory announcement and cannot invalidate the verified payload.
        // While pieces are in flight it waits for the next requests: writing
        // to a peer that closed would reset the connection and discard blocks
        // it already sent but this side has not read yet.
        self.haves.extend(frame(4, &(index as u32).to_be_bytes())?);
        if self.ahead.is_empty() {
            let _ = write_all_deadline(
                &mut *self.stream,
                &std::mem::take(&mut self.haves),
                Some(stop),
                Instant::now() + Duration::from_secs(15),
            );
        }
        if stop.load(Ordering::Acquire) {
            return Err("Download interrupted".into());
        }
        Ok(data)
    }
}

/// Whether a piece of a v2 torrent has no hash yet, to be asked of a peer.
pub fn needs_hashes(meta: &Meta, index: usize) -> bool {
    meta.v2.is_some() && meta.v2_pieces[index].is_none() && meta.pieces[index].is_none()
}

impl Peer {
    pub fn fetch_hashes(&mut self, meta: &mut Meta, piece: usize, stop: &AtomicBool) -> Result<()> {
        let file = meta.v2_file(piece).ok_or("Missing v2 file")?.clone();
        let root = file.root.ok_or("Missing v2 root")?;
        let count = file.length.div_ceil(meta.piece_length as u64) as usize;
        if count <= 1 {
            return Err("V2 hash mismatch".into());
        }
        let file_start = file.offset as usize / meta.piece_length;
        let index = piece - file_start;
        // Ask for one leaf with a full authentication path to the file root.
        let base = (meta.piece_length / BLOCK).ilog2();
        let height = count.next_power_of_two().ilog2();
        let proof = height - 1;
        let first = index & !1;
        let mut request = Vec::with_capacity(48);
        request.extend_from_slice(&root);
        request.extend_from_slice(&base.to_be_bytes());
        request.extend_from_slice(&(first as u32).to_be_bytes());
        request.extend_from_slice(&2u32.to_be_bytes());
        request.extend_from_slice(&proof.to_be_bytes());
        write_message(&mut *self.stream, 21, &request, Some(stop))?;
        for _ in 0..128 {
            if stop.load(Ordering::Relaxed) {
                return Err("Download interrupted".into());
            }
            let (id, payload) = self.read(stop)?;
            if id == 23 && payload == request {
                return Err("Peer rejected v2 proof request".into());
            }
            if id == 22 {
                if payload.len() != 48 + (2 + proof as usize) * 32 || payload[..48] != request {
                    return Err("Unsolicited or inconsistent v2 proof".into());
                }
                let mut left = [0; 32];
                left.copy_from_slice(&payload[48..80]);
                let mut right = [0; 32];
                right.copy_from_slice(&payload[80..112]);
                if first + 1 >= count && right != zero_hash(meta.piece_length / BLOCK) {
                    return Err("Invalid v2 proof padding".into());
                }
                let mut hash = pair(&left, &right);
                for (level, sibling) in payload[112..].as_chunks::<32>().0.iter().enumerate() {
                    let mut s = [0; 32];
                    s.copy_from_slice(sibling);
                    hash = if first & (1 << (level + 1)) == 0 {
                        pair(&hash, &s)
                    } else {
                        pair(&s, &hash)
                    };
                }
                if hash != root {
                    return Err("V2 proof has not been authenticated".into());
                }
                meta.v2_pieces[file_start + first] = Some(left);
                if first + 1 < count {
                    meta.v2_pieces[file_start + first + 1] = Some(right);
                }
                return Ok(());
            }
            self.ancillary(id, &payload)?;
        }
        Err("Missing v2 piece proof".into())
    }
}

pub fn hash_response(
    meta: &Meta,
    request: &[u8],
    storage: Option<&std::path::Path>,
) -> Result<Vec<u8>> {
    if request.len() != 48 {
        return Err("Invalid v2 proof request".into());
    }
    let mut root = [0; 32];
    root.copy_from_slice(&request[..32]);
    let get = |i| -> Result<usize> {
        Ok(u32::from_be_bytes(
            request[i..i + 4]
                .try_into()
                .map_err(|_| "Invalid v2 request")?,
        ) as usize)
    };
    let base = get(32)?;
    let index = get(36)?;
    let length = get(40)?;
    let proof = get(44)?;
    let file = meta
        .files
        .iter()
        .find(|f| f.root == Some(root))
        .ok_or("Unknown v2 root")?;
    let piece_base = (meta.piece_length / BLOCK).ilog2() as usize;
    let blocks = file.length.div_ceil(BLOCK as u64) as usize;
    let height = blocks.max(1).next_power_of_two().ilog2() as usize;
    if (base != 0 && base != piece_base)
        || base > height
        || !(2..=512).contains(&length)
        || !length.is_power_of_two()
        || index % length != 0
    {
        return Err("Invalid v2 proof geometry".into());
    }
    let width = 1usize << (height - base);
    let subtree = length.ilog2() as usize;
    if proof > height.saturating_sub(base + 1)
        || index >= blocks.div_ceil(1 << base)
        || index.checked_add(length).is_none_or(|v| v > width)
    {
        return Err("Invalid v2 proof range".into());
    }
    fn hash_at(
        meta: &Meta,
        file: &super::metainfo::MediaFile,
        layer: usize,
        index: usize,
        storage: Option<&std::path::Path>,
    ) -> Result<[u8; 32]> {
        let piece_base = (meta.piece_length / BLOCK).ilog2() as usize;
        if layer >= piece_base {
            let count = file.length.div_ceil(meta.piece_length as u64) as usize;
            let start = file.offset as usize / meta.piece_length;
            let width = 1usize << (layer - piece_base);
            let first = index * width;
            let mut hashes = Vec::with_capacity(width);
            for i in first..first + width {
                hashes.push(if i < count {
                    meta.v2_pieces[start + i].ok_or("Incomplete v2 layer")?
                } else {
                    zero_hash(meta.piece_length / BLOCK)
                });
            }
            return Ok(super::metainfo::merkle_hashes(
                &hashes,
                zero_hash(meta.piece_length / BLOCK),
            ));
        }
        let width = 1usize << layer;
        let offset = index as u64 * width as u64 * BLOCK as u64;
        if offset >= file.length {
            return Ok(zero_hash(width));
        }
        let storage = storage.ok_or("Block proof requires file data")?;
        let path = super::metainfo::confined(storage, &file.path)?;
        super::inspect_media_file(&path)?;
        let mut input = std::fs::File::open(path).map_err(|_| "Could not read v2 blocks")?;
        let length = (file.length - offset).min((width * BLOCK) as u64) as usize;
        use std::io::Seek;
        input
            .seek(std::io::SeekFrom::Start(offset))
            .map_err(|_| "Truncated v2 block read")?;
        // Up to half a piece: hashed in parts rather than held.
        let mut hashes = super::metainfo::BlockHashes::new(length);
        let mut buffer = vec![0; length.min(super::CHUNK)];
        let mut left = length;
        while left > 0 {
            let n = left.min(buffer.len());
            input
                .read_exact(&mut buffer[..n])
                .map_err(|_| "Truncated v2 block read")?;
            hashes.update(&buffer[..n]);
            left -= n;
        }
        Ok(hashes.root(width))
    }
    let mut response = request.to_vec();
    for i in index..index + length {
        response.extend_from_slice(&hash_at(meta, file, base, i, storage)?);
    }
    for layer in base + subtree..(base + proof + 1).min(height) {
        let position = index >> (layer - base);
        response.extend_from_slice(&hash_at(meta, file, layer, position ^ 1, storage)?);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpStream};

    fn peer_pair(meta: Option<&Meta>) -> (Peer, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let stream = TcpStream::connect(listener.local_addr().expect("address")).expect("client");
        let (remote, _) = listener.accept().expect("peer");
        (memory_peer(Box::new(stream), meta), remote)
    }

    fn memory_peer(stream: Box<dyn NetworkStream>, meta: Option<&Meta>) -> Peer {
        Peer {
            stream,
            metadata_id: None,
            pex_id: None,
            metadata_size: None,
            bitfield: Vec::new(),
            choked: true,
            extensions: false,
            discovered: Vec::new(),
            pex_allowed: false,
            v2_wire: false,
            counters: Arc::new(super::super::TransferCounters::default()),
            download_gate: Arc::new(super::super::RateGate::default()),
            local_download_gate: Arc::new(super::super::RateGate::default()),
            piece_count: meta.map(Meta::count),
            bitfield_received: false,
            availability_known: false,
            request_limit: DEFAULT_REQUEST_LIMIT,
            request_sent: None,
            request_rtt: None,
            ahead: VecDeque::new(),
            haves: Vec::new(),
            upload: None,
            fresh: false,
            done: None,
            pex_out: None,
            cancelled: VecDeque::new(),
        }
    }

    #[test]
    fn pex_passes_on_added_and_dropped_peers_once_a_minute() {
        let a: SocketAddr = "192.0.2.1:6881".parse().unwrap();
        let b: SocketAddr = "[2001:db8::2]:51413".parse().unwrap();
        let c: SocketAddr = "198.51.100.3:7000".parse().unwrap();
        let own: SocketAddr = "203.0.113.9:6881".parse().unwrap();
        let payload = pex_message(&[a, b], &[c]);
        assert_eq!(
            super::super::discovery::pex_peers(&payload).unwrap(),
            [a, b]
        );
        let parsed = crate::bencode::parse(&payload).unwrap();
        assert_eq!(
            value_field(&parsed, b"added.f").unwrap().as_bytes(),
            Some(&[0x10][..])
        );
        assert_eq!(
            value_field(&parsed, b"dropped")
                .unwrap()
                .as_bytes()
                .unwrap()
                .len(),
            6
        );

        let swarm = Arc::new(Swarm::default());
        swarm.set(vec![a, b, own]);
        let (mut peer, mut remote) = peer_pair(None);
        // A private torrent never shares its swarm.
        peer.share_swarm(swarm.clone(), own);
        assert!(peer.pex_out.is_none());
        peer.pex_allowed = true;
        peer.pex_id = Some(7);
        peer.share_swarm(swarm.clone(), own);
        let stop = AtomicBool::new(false);
        let read = |remote: &mut TcpStream| {
            let mut head = [0; 6];
            remote.read_exact(&mut head).unwrap();
            assert_eq!(&head[4..], &[20, 7]);
            let mut body = vec![0; u32::from_be_bytes(head[..4].try_into().unwrap()) as usize - 2];
            remote.read_exact(&mut body).unwrap();
            crate::bencode::parse(&body).unwrap()
        };
        // Nothing before a minute has passed.
        peer.send_pex(&stop).unwrap();
        peer.pex_out.as_mut().unwrap().next = Instant::now();
        peer.send_pex(&stop).unwrap();
        let first = read(&mut remote);
        assert_eq!(
            value_field(&first, b"added")
                .unwrap()
                .as_bytes()
                .unwrap()
                .len(),
            6
        );
        assert_eq!(
            value_field(&first, b"added6")
                .unwrap()
                .as_bytes()
                .unwrap()
                .len(),
            18
        );
        swarm.set(vec![b, c]);
        peer.pex_out.as_mut().unwrap().next = Instant::now();
        peer.send_pex(&stop).unwrap();
        let second = read(&mut remote);
        let peers = |value: &Value, key: &[u8]| {
            super::super::discovery::decode_peers(
                value_field(value, key).unwrap().as_bytes().unwrap(),
                false,
            )
            .unwrap()
        };
        assert_eq!(peers(&second, b"added"), [c]);
        assert_eq!(peers(&second, b"dropped"), [a]);
        // No change, no message: the next one read is a later change.
        peer.pex_out.as_mut().unwrap().next = Instant::now();
        peer.send_pex(&stop).unwrap();
        swarm.set(vec![b]);
        peer.pex_out.as_mut().unwrap().next = Instant::now();
        peer.send_pex(&stop).unwrap();
        assert_eq!(peers(&read(&mut remote), b"dropped"), [c]);
    }

    fn three_piece_meta() -> Meta {
        let info = value_dict(&[
            (b"name", Value::Bytes(b"availability.bin".to_vec())),
            (b"piece length", Value::Int(BLOCK as i64)),
            (b"length", Value::Int((BLOCK * 3) as i64)),
            (b"pieces", Value::Bytes(vec![1; 60])),
        ]);
        Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)])))
            .expect("synthetic metadata")
    }

    #[test]
    fn metadata_keepalives_do_not_renew_the_call_deadline() {
        let meta = three_piece_meta();
        let started = Instant::now();
        let stream = TimedMessages {
            frames: [
                (1000, vec![0; 4]),
                (
                    2000,
                    frame(20, &extended_handshake(Some(&meta), 0, false, "Test/1.0")).unwrap(),
                ),
                (4000, vec![0; 4]),
                (5000, vec![0; 4]),
                (6000, vec![0; 4]),
            ]
            .into_iter()
            .map(|(ms, bytes)| (started + Duration::from_millis(ms), bytes))
            .collect(),
            input: MemoryStream {
                input: Vec::new(),
                output: Vec::new(),
            },
        };
        let mut peer = memory_peer(Box::new(stream), None);
        peer.extensions = true;
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (finished, pending) = std::sync::mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            if pending.recv_timeout(Duration::from_secs(7)).is_err() {
                cancel.store(true, Ordering::Release);
            }
        });
        let error = peer
            .metadata_before(meta.v1, None, &stop, None)
            .unwrap_err();
        let _ = finished.send(());
        watchdog.join().unwrap();
        assert_eq!(error, EXPIRED);
        assert!(!stop.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    #[test]
    fn mid_piece_choke_requeues_the_pipeline_without_more_requests() {
        let meta = three_piece_meta();
        for window in [1, 2] {
            let mut input = frame(0, &[]).unwrap();
            input.extend(frame(1, &[]).unwrap());
            let mut peer = memory_peer(
                Box::new(MemoryStream {
                    input,
                    output: Vec::new(),
                }),
                Some(&meta),
            );
            peer.choked = false;
            peer.request_limit = window;
            let error = peer
                .download_piece_with_timeout(
                    &meta,
                    0,
                    &mut |_| Some(1),
                    &AtomicBool::new(false),
                    Duration::from_millis(100),
                )
                .unwrap_err();
            assert_eq!(error, "Peer choked a pipelined piece");
            assert!(peer.choked);
            assert!(peer.ahead.is_empty());
        }
    }

    #[test]
    fn upload_activity_requires_a_served_payload_block() {
        let meta = three_piece_meta();
        let stop = AtomicBool::new(false);
        let base = std::env::temp_dir().join(format!(
            "mynou-wire-upload-{}-{}",
            std::process::id(),
            super::super::hex(&crate::crypto::random_bytes::<8>().unwrap())
        ));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("availability.bin"), vec![42; 3 * BLOCK]).unwrap();
        let mut peer = memory_peer(
            Box::new(MemoryStream {
                input: Vec::new(),
                output: Vec::new(),
            }),
            Some(&meta),
        );
        peer.upload = Some(Upload {
            serving: Serving {
                pieces: Arc::new(Pieces::new(&[true, false, false])),
                base: base.clone(),
                upload_gate: Arc::default(),
                local_upload_gate: Arc::default(),
            },
            announced: vec![0x80],
            version: 0,
            interested: false,
            unchoked: false,
            requests: VecDeque::new(),
            metadata: VecDeque::new(),
            // Its fixture hashes are not those of the file: taken as verified.
            served: super::super::Served(VecDeque::from([0])),
            last_block: Arc::default(),
        });
        let last_upload = Arc::new(Mutex::new(None));
        peer.watch_uploads(last_upload.clone());
        peer.ancillary(2, &[]).unwrap();
        peer.upload(&meta, &stop, UPLOAD_BATCH).unwrap();
        assert!(peer.interested());
        assert!(last_upload.lock().unwrap().is_none());
        assert_eq!(peer.counters.uploaded.load(Ordering::Relaxed), 0);

        let mut request = vec![0; 8];
        request.extend_from_slice(&(BLOCK as u32).to_be_bytes());
        peer.ancillary(6, &request).unwrap();
        assert!(last_upload.lock().unwrap().is_none());
        let before = Instant::now();
        peer.upload(&meta, &stop, UPLOAD_BATCH).unwrap();
        let first = last_upload.lock().unwrap().unwrap();
        assert!(first >= before);
        assert_eq!(peer.counters.uploaded.load(Ordering::Relaxed), BLOCK as u64);

        peer.upload(&meta, &stop, UPLOAD_BATCH).unwrap();
        assert_eq!(*last_upload.lock().unwrap(), Some(first));
        peer.ancillary(6, &request).unwrap();
        peer.upload(&meta, &stop, UPLOAD_BATCH).unwrap();
        assert!(
            last_upload
                .lock()
                .unwrap()
                .is_some_and(|last| last >= first)
        );
        assert_eq!(
            peer.counters.uploaded.load(Ordering::Relaxed),
            (2 * BLOCK) as u64
        );
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn prepare_download_fails_after_a_partial_frame_expires() {
        let meta = three_piece_meta();
        // A quiet interested peer stays to download from this side; one that
        // stalls inside a message is out of step and dropped.
        for (input, expected) in [(vec![], Ok(())), (vec![0, 0, 0, 5, 4, 0], Err(PARTIAL))] {
            let mut peer = memory_peer(
                Box::new(MemoryStream {
                    input,
                    output: Vec::new(),
                }),
                Some(&meta),
            );
            peer.upload = Some(Upload {
                serving: Serving {
                    pieces: Arc::new(Pieces::new(&[false; 3])),
                    base: PathBuf::new(),
                    upload_gate: Arc::default(),
                    local_upload_gate: Arc::default(),
                },
                announced: vec![0],
                version: 0,
                interested: true,
                unchoked: true,
                requests: VecDeque::new(),
                metadata: VecDeque::new(),
                served: super::super::Served::default(),
                last_block: Arc::default(),
            });
            assert!(peer.interested());
            assert_eq!(
                peer.prepare_download(&meta, &AtomicBool::new(false)),
                expected.map_err(String::from)
            );
        }
    }

    #[test]
    fn cancelled_startup_does_not_connect_or_wait_for_a_silent_handshake() {
        use std::{net::TcpListener, sync::mpsc};
        let settings = || PeerSettings {
            meta: None,
            port: 6881,
            pex: false,
            client_name: "Test/1.0",
            v2_wire: false,
            counters: Arc::new(super::super::TransferCounters::default()),
            download_gate: Arc::new(super::super::RateGate::default()),
            local_download_gate: Arc::new(super::super::RateGate::default()),
            network: &crate::torrent::transport::Direct,
            serving: None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        assert!(
            Peer::connect_cancellable(
                listener.local_addr().expect("address"),
                &[1; 20],
                &[2; 20],
                settings(),
                &AtomicBool::new(true),
            )
            .is_err()
        );
        assert_eq!(
            listener
                .accept()
                .expect_err("no connection after cancellation")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );

        listener.set_nonblocking(false).expect("blocking listener");
        let address = listener.local_addr().expect("address");
        let flag = Arc::new(AtomicBool::new(false));
        let cancel = flag.clone();
        let (ready, received) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("peer");
            read_exact_deadline(
                &mut stream,
                &mut [0; 68],
                None,
                Instant::now() + Duration::from_secs(2),
            )
            .expect("outgoing handshake");
            ready.send(()).expect("announce pending handshake");
            assert!(
                read_exact_deadline(
                    &mut stream,
                    &mut [0; 1],
                    None,
                    Instant::now() + Duration::from_secs(2),
                )
                .is_err()
            );
        });
        let canceller = std::thread::spawn(move || {
            received
                .recv_timeout(Duration::from_secs(2))
                .expect("handshake started");
            cancel.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let error = Peer::connect_cancellable(address, &[1; 20], &[2; 20], settings(), &flag)
            .err()
            .expect("silent handshake must be interrupted");
        assert_eq!(error, "Download interrupted");
        assert!(started.elapsed() < Duration::from_secs(2));
        canceller.join().expect("canceller");
        server.join().expect("server");
    }

    #[test]
    fn sparse_availability_is_read_before_assigning_a_piece() {
        let meta = three_piece_meta();
        let (mut peer, mut remote) = peer_pair(Some(&meta));
        let server = std::thread::spawn(move || {
            write_message(&mut remote, 5, &[0x40], None).expect("sparse bitfield");
            write_message(&mut remote, 1, &[], None).expect("unchoke");
        });
        peer.prepare_download(&meta, &AtomicBool::new(false))
            .expect("initial availability");
        server.join().expect("server");
        assert_eq!(peer.availability(), Some([0x40].as_slice()));
        assert!(!peer.has_piece(0));
        assert!(peer.has_piece(1));
        assert!(!peer.has_piece(2));
        assert!(!peer.has_piece(3));

        let (mut peer, _remote) = peer_pair(Some(&meta));
        assert!(peer.has_piece(0), "omitted availability remains unknown");
        assert_eq!(peer.availability(), None);
        peer.ancillary(5, &[0])
            .expect("explicit empty availability");
        assert!(
            !peer.has_piece(0),
            "an all-zero bitfield is known unavailable"
        );
        assert_eq!(peer.availability(), Some([0].as_slice()));
    }

    #[test]
    fn authenticated_metadata_rejects_malformed_or_out_of_range_availability() {
        let meta = three_piece_meta();
        for bitfield in [vec![], vec![0, 0], vec![0x21]] {
            let (mut peer, _remote) = peer_pair(Some(&meta));
            assert!(peer.ancillary(5, &bitfield).is_err());
            assert_eq!(
                peer.availability(),
                None,
                "invalid payload must not mutate availability"
            );
        }
        let (mut peer, _remote) = peer_pair(Some(&meta));
        assert!(peer.ancillary(4, &3u32.to_be_bytes()).is_err());
        assert!(peer.ancillary(4, &[0; 3]).is_err());
        assert_eq!(peer.availability(), None);
        peer.ancillary(5, &[0x20]).expect("valid bitfield");
        assert!(
            peer.ancillary(5, &[0x40]).is_err(),
            "repeated bitfield is invalid"
        );
        assert_eq!(peer.availability(), Some([0x20].as_slice()));
        peer.ancillary(4, &1u32.to_be_bytes()).expect("valid have");
        assert!(peer.has_piece(1));

        for before_metadata in [false, true] {
            let (mut peer, _remote) = peer_pair(None);
            if before_metadata {
                peer.ancillary(5, &[0x10])
                    .expect("bounded unauthenticated bitfield");
            } else {
                peer.ancillary(4, &3u32.to_be_bytes())
                    .expect("bounded unauthenticated have");
            }
            assert!(
                peer.bind_metadata(&meta).is_err(),
                "authentication must revalidate availability"
            );
        }
        assert!(validate_bitfield(&vec![0; 1024 * 1024 + 1], None).is_err());
    }

    #[test]
    fn an_incoming_peer_is_answered_and_asked_for_pieces() {
        let meta = three_piece_meta();
        let (peer, mut remote) = peer_pair(None);
        let inbound = Inbound {
            stream: peer.stream,
            address: remote.local_addr().expect("address"),
            hash: [7; 20],
            extensions: false,
        };
        let settings = PeerSettings {
            meta: Some(&meta),
            port: 6881,
            pex: false,
            client_name: "Test/1.0",
            v2_wire: false,
            counters: Arc::new(super::super::TransferCounters::default()),
            download_gate: Arc::new(super::super::RateGate::default()),
            local_download_gate: Arc::new(super::super::RateGate::default()),
            network: &crate::torrent::transport::Direct,
            serving: None,
        };
        let peer =
            Peer::accept(inbound, &[9; 20], settings, &AtomicBool::new(false)).expect("answered");
        assert!(peer.choked && !peer.extensions);
        let mut answer = [0; 68];
        std::io::Read::read_exact(&mut remote, &mut answer).expect("handshake");
        assert_eq!(&answer[1..20], b"BitTorrent protocol");
        assert_eq!(answer[28..48], [7; 20], "the hash the peer asked for");
        assert_eq!(answer[48..], [9; 20]);
        assert_eq!(read_message(&mut remote, None).expect("interest").0, 2);
    }

    #[test]
    fn both_handshakes_carry_the_identity_they_are_given() {
        let meta = three_piece_meta();
        let (peer, mut remote) = peer_pair(None);
        let inbound = Inbound {
            stream: peer.stream,
            address: remote.local_addr().expect("address"),
            hash: [7; 20],
            extensions: true,
        };
        let settings = PeerSettings {
            meta: Some(&meta),
            port: 6881,
            pex: false,
            client_name: "ExampleClient/1.0",
            v2_wire: false,
            counters: Arc::new(super::super::TransferCounters::default()),
            download_gate: Arc::new(super::super::RateGate::default()),
            local_download_gate: Arc::new(super::super::RateGate::default()),
            network: &crate::torrent::transport::Direct,
            serving: None,
        };
        let id = *b"-XX1234-abcdefABCDEF";
        let stop = AtomicBool::new(false);
        let peer = Peer::accept(inbound, &id, settings, &stop).expect("answered");
        assert!(peer.extensions);
        let mut answer = [0; 68];
        std::io::Read::read_exact(&mut remote, &mut answer).expect("handshake");
        assert_eq!(answer[48..], id);
        let (kind, payload) = read_message(&mut remote, None).expect("extension handshake");
        assert_eq!((kind, payload[0]), (20, 0));
        let fields = crate::bencode::parse(&payload[1..]).expect("bencoded");
        let name = fields.get(b"v").and_then(Value::as_bytes);
        assert_eq!(name, Some(&b"ExampleClient/1.0"[..]));
    }

    #[test]
    fn the_next_piece_is_requested_before_the_current_one_arrives() {
        let payload: Vec<u8> = (0..BLOCK * 6).map(|index| (index % 251) as u8).collect();
        let hashes: Vec<u8> = payload
            .chunks(BLOCK * 2)
            .flat_map(crate::crypto::sha1)
            .collect();
        let info = value_dict(&[
            (b"name", Value::Bytes(b"pipeline.bin".to_vec())),
            (b"piece length", Value::Int((BLOCK * 2) as i64)),
            (b"length", Value::Int(payload.len() as i64)),
            (b"pieces", Value::Bytes(hashes)),
        ]);
        let meta = Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)])))
            .expect("synthetic metadata");
        let (mut peer, mut remote) = peer_pair(Some(&meta));
        peer.choked = false;
        let blocks = payload.clone();
        let server = std::thread::spawn(move || {
            // Every request arrives before any block is sent.
            let mut requested = Vec::new();
            for _ in 0..4 {
                let (id, request) = read_message(&mut remote, None).expect("block request");
                assert_eq!(id, 6);
                let field = |at: usize| {
                    u32::from_be_bytes(request[at..at + 4].try_into().unwrap()) as usize
                };
                requested.push((field(0), field(4)));
            }
            for (piece, offset) in &requested {
                let start = piece * BLOCK * 2 + offset;
                let mut block = Vec::new();
                block.extend_from_slice(&(*piece as u32).to_be_bytes());
                block.extend_from_slice(&(*offset as u32).to_be_bytes());
                block.extend_from_slice(&blocks[start..start + BLOCK]);
                write_message(&mut remote, 7, &block, None).expect("block");
            }
            let mut later = Vec::new();
            while let Ok((id, _)) = read_message(&mut remote, None) {
                later.push(id);
            }
            (requested, later)
        });
        let stop = AtomicBool::new(false);
        let first = peer
            .fetch_known_piece(&meta, 0, &mut |_| Some(1), &stop)
            .expect("first piece");
        let second = peer
            .fetch_known_piece(&meta, 1, &mut |_| None, &stop)
            .expect("piece requested ahead");
        drop(peer);
        let (requested, later) = server.join().expect("server");
        assert_eq!(first, payload[..BLOCK * 2]);
        assert_eq!(second, payload[BLOCK * 2..BLOCK * 4]);
        assert_eq!(requested, [(0, 0), (0, BLOCK), (1, 0), (1, BLOCK)]);
        assert_eq!(
            later,
            [4, 4],
            "only HAVE follows: nothing is requested twice"
        );

        // The piece requested ahead must be the next one fetched.
        let (mut peer, _remote) = peer_pair(Some(&meta));
        peer.choked = false;
        peer.ahead.push_back(Blocks::new(&meta, 1, false));
        assert!(
            peer.fetch_known_piece(&meta, 2, &mut |_| None, &stop)
                .is_err()
        );
    }

    #[test]
    fn an_advertised_request_queue_keeps_thirty_two_blocks_in_flight() {
        let high = 1_073_741_824;
        for (global, local, window) in [
            (0, 0, 32),
            (high, 0, 32),
            (0, high, 32),
            (high, high, 2),
            (16 << 20, 0, 32),
        ] {
            // Three windows in a single final piece also catch a limiter that
            // fills its first batch but then falls back to one request per RTT.
            let payload: Vec<u8> = (0..BLOCK * 96).map(|n| (n % 251) as u8).collect();
            let info = value_dict(&[
                (b"name", Value::Bytes(b"window.bin".to_vec())),
                (b"piece length", Value::Int((BLOCK * 128) as i64)),
                (b"length", Value::Int(payload.len() as i64)),
                (
                    b"pieces",
                    Value::Bytes(crate::crypto::sha1(&payload).to_vec()),
                ),
            ]);
            let meta =
                Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)]))).unwrap();
            let (mut peer, mut remote) = peer_pair(Some(&meta));
            peer.choked = false;
            peer.download_gate = Arc::new(super::super::RateGate::new(global).unwrap());
            peer.local_download_gate = Arc::new(super::super::RateGate::new(local).unwrap());
            peer.ancillary(20, format!("\0d4:reqqi{window}ee").as_bytes())
                .unwrap();
            let blocks = payload.clone();
            let server = std::thread::spawn(move || {
                remote
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                // Demand a useful window before sending anything: a stop-and-wait
                // client or the old 16-block window cannot satisfy this peer.
                for first in (0..blocks.len()).step_by(window * BLOCK) {
                    for offset in (first..first + window * BLOCK).step_by(BLOCK) {
                        let mut request = [0; 17];
                        remote
                            .read_exact(&mut request)
                            .expect("the full advertised window before the first reply");
                        assert_eq!(&request[..5], &[0, 0, 0, 13, 6]);
                        assert_eq!(
                            u32::from_be_bytes(request[9..13].try_into().unwrap()) as usize,
                            offset
                        );
                    }
                    remote
                        .set_read_timeout(Some(Duration::from_millis(20)))
                        .unwrap();
                    assert!(
                        matches!(remote.peek(&mut [0; 1]), Err(error)
                    if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)),
                        "requests exceeded the peer's advertised queue"
                    );
                    remote
                        .set_read_timeout(Some(Duration::from_millis(500)))
                        .unwrap();
                    for offset in (first..first + window * BLOCK).step_by(BLOCK).rev() {
                        let mut response = vec![0; 4];
                        response.extend_from_slice(&(offset as u32).to_be_bytes());
                        response.extend_from_slice(&blocks[offset..offset + BLOCK]);
                        write_message(&mut remote, 7, &response, None).unwrap();
                    }
                }
            });
            let downloaded =
                peer.fetch_known_piece(&meta, 0, &mut |_| None, &AtomicBool::new(false));
            server.join().expect("window peer");
            assert_eq!(downloaded.unwrap(), payload);
        }
    }

    #[test]
    fn partial_payload_writes_count_only_accepted_payload_bytes() {
        struct Capture {
            bytes: Vec<u8>,
            allowance: usize,
        }
        impl std::io::Read for Capture {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Ok(0)
            }
        }
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.allowance == 0 {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                let n = bytes.len().min(self.allowance);
                self.bytes.extend_from_slice(&bytes[..n]);
                self.allowance -= n;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl NetworkStream for Capture {
            fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
                Ok(())
            }
            fn set_write_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
                Ok(())
            }
        }
        let header = [0; 8];
        let payload = [9; 128];
        let mut body = header.to_vec();
        body.extend_from_slice(&payload);
        let expected = frame(7, &body).unwrap();
        for allowance in [usize::MAX, 7, 13, 30] {
            let mut stream = Capture {
                bytes: Vec::new(),
                allowance,
            };
            let counter = std::sync::atomic::AtomicU64::new(0);
            let result = write_payload_message(
                &mut stream,
                &header,
                &payload,
                &AtomicBool::new(false),
                &counter,
            );
            let accepted = expected.len().min(allowance);
            assert_eq!(stream.bytes, expected[..accepted]);
            assert_eq!(
                counter.load(Ordering::Relaxed),
                accepted.saturating_sub(13) as u64
            );
            assert_eq!(result.is_ok(), allowance == usize::MAX);
        }
    }

    #[test]
    fn eight_piece_window_accepts_out_of_order_replies_before_the_first_piece() {
        let piece = 1 << 20;
        let payload: Vec<u8> = (0..piece * 8).map(|n| (n % 251) as u8).collect();
        let info = value_dict(&[
            (b"name", Value::Bytes(b"deep-window.bin".to_vec())),
            (b"piece length", Value::Int(piece as i64)),
            (b"length", Value::Int(payload.len() as i64)),
            (
                b"pieces",
                Value::Bytes(
                    payload
                        .chunks(piece)
                        .flat_map(crate::crypto::sha1)
                        .collect(),
                ),
            ),
        ]);
        let meta = Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)]))).unwrap();
        let (mut peer, mut remote) = peer_pair(Some(&meta));
        peer.choked = false;
        peer.ancillary(20, b"\0d4:reqqi512ee").unwrap();
        let blocks = payload.clone();
        let server = std::thread::spawn(move || {
            remote
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            for index in 0..8 {
                for offset in (0..piece).step_by(BLOCK) {
                    let mut request = [0; 17];
                    remote
                        .read_exact(&mut request)
                        .expect("eight pieces requested before replies");
                    assert_eq!(&request[..5], &[0, 0, 0, 13, 6]);
                    assert_eq!(
                        u32::from_be_bytes(request[5..9].try_into().unwrap()) as usize,
                        index
                    );
                    assert_eq!(
                        u32::from_be_bytes(request[9..13].try_into().unwrap()) as usize,
                        offset
                    );
                }
            }
            for index in (0..8).rev() {
                for offset in (0..piece).step_by(BLOCK).rev() {
                    let mut block = (index as u32).to_be_bytes().to_vec();
                    block.extend_from_slice(&(offset as u32).to_be_bytes());
                    block.extend_from_slice(
                        &blocks[index * piece + offset..index * piece + offset + BLOCK],
                    );
                    write_message(&mut remote, 7, &block, None).unwrap();
                }
            }
        });
        let mut next = 1..8;
        let stop = AtomicBool::new(false);
        let first = peer.fetch_known_piece(&meta, 0, &mut |_| next.next(), &stop);
        let mut actual = first.unwrap();
        for index in 1..8 {
            actual.extend(
                peer.fetch_known_piece(&meta, index, &mut |_| next.next(), &stop)
                    .unwrap(),
            );
        }
        server.join().unwrap();
        assert_eq!(actual, payload);
    }

    #[test]
    fn peer_request_queue_is_respected_and_bounded() {
        let (mut peer, _remote) = peer_pair(None);
        assert_eq!(peer.request_limit, 16);
        peer.ancillary(20, b"\0d4:reqqi2ee").unwrap();
        assert_eq!(peer.request_limit, 2);
        peer.ancillary(20, b"\0d4:reqqi2000ee").unwrap();
        assert_eq!(peer.request_limit, 512);
        peer.ancillary(20, b"\0d4:reqqi0ee").unwrap();
        peer.ancillary(20, b"\0d4:reqqi-1ee").unwrap();
        assert_eq!(peer.request_limit, 512, "nonpositive hints are ignored");
    }

    #[test]
    fn verified_final_piece_survives_a_failed_have_announcement() {
        use std::net::{Shutdown, TcpListener};
        for length in [32, BLOCK * 3 + 5] {
            let payload: Vec<u8> = (0..length).map(|index| (index % 251) as u8).collect();
            let info = value_dict(&[
                (b"name", Value::Bytes(b"final.bin".to_vec())),
                (b"piece length", Value::Int((BLOCK * 4) as i64)),
                (b"length", Value::Int(payload.len() as i64)),
                (
                    b"pieces",
                    Value::Bytes(crate::crypto::sha1(&payload).to_vec()),
                ),
            ]);
            let mut meta = Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)])))
                .expect("synthetic metadata");
            let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
            let stream =
                TcpStream::connect(listener.local_addr().expect("address")).expect("client");
            let (mut remote, _) = listener.accept().expect("peer");
            let client_writer = stream.try_clone().expect("shared client socket");
            let expected = payload.clone();
            let (finished, wait) = std::sync::mpsc::channel::<()>();
            let server = std::thread::spawn(move || {
                let mut requests = Vec::new();
                for block in 0..payload.len().div_ceil(BLOCK) {
                    let (id, request) = read_message(&mut remote, None).expect("block request");
                    assert_eq!(id, 6);
                    assert_eq!(request.len(), 12);
                    assert_eq!(u32::from_be_bytes(request[..4].try_into().unwrap()), 0);
                    assert_eq!(
                        u32::from_be_bytes(request[4..8].try_into().unwrap()) as usize,
                        block * BLOCK
                    );
                    assert_eq!(
                        u32::from_be_bytes(request[8..12].try_into().unwrap()) as usize,
                        (payload.len() - block * BLOCK).min(BLOCK)
                    );
                    requests.push(request);
                }
                // Disable announcements only after all pipelined requests are
                // received. Reads remain available for every final block.
                client_writer
                    .shutdown(Shutdown::Write)
                    .expect("disable announcements");
                for (request, payload) in requests.iter().zip(payload.chunks(BLOCK)) {
                    let mut block = request[..8].to_vec();
                    block.extend_from_slice(payload);
                    write_message(&mut remote, 7, &block, None).expect("final block");
                }
                // macOS refuses socket options once both directions are shut
                // down, so the peer stays open until the client has read every
                // block.
                let _ = wait.recv_timeout(Duration::from_secs(5));
            });
            let counters = Arc::new(super::super::TransferCounters::default());
            let mut peer = Peer {
                stream: Box::new(stream),
                metadata_id: None,
                pex_id: None,
                metadata_size: None,
                bitfield: Vec::new(),
                choked: false,
                extensions: false,
                discovered: Vec::new(),
                pex_allowed: false,
                v2_wire: false,
                counters: counters.clone(),
                download_gate: Arc::new(super::super::RateGate::default()),
                local_download_gate: Arc::new(super::super::RateGate::default()),
                piece_count: Some(meta.count()),
                bitfield_received: false,
                availability_known: false,
                request_limit: DEFAULT_REQUEST_LIMIT,
                request_sent: None,
                request_rtt: None,
                ahead: VecDeque::new(),
                haves: Vec::new(),
                upload: None,
                fresh: false,
                done: None,
                pex_out: None,
                cancelled: VecDeque::new(),
            };
            let result = peer.fetch_piece(&mut meta, 0, &mut |_| None, &AtomicBool::new(false));
            let _ = finished.send(());
            server.join().expect("server");
            assert_eq!(result.expect("verified piece is retained"), expected);
            assert_eq!(
                counters.downloaded.load(Ordering::Relaxed),
                expected.len() as u64
            );
            assert!(
                write_message(&mut *peer.stream, 4, &0u32.to_be_bytes(), None).is_err(),
                "the write half must remain unavailable for HAVE"
            );
        }
    }

    #[test]
    fn slow_keepalives_do_not_extend_stalled_piece_requests() {
        let meta = three_piece_meta();
        let started = Instant::now();
        // A keepalive once per second used to refund both the time spent
        // reading and the message budget indefinitely.
        let stream = TimedMessages {
            frames: (1..=3)
                .map(|n| (started + Duration::from_millis(n * 1050), vec![0; 4]))
                .collect(),
            input: MemoryStream {
                input: Vec::new(),
                output: Vec::new(),
            },
        };
        let mut peer = memory_peer(Box::new(stream), Some(&meta));
        peer.choked = false;
        let stop = Arc::new(AtomicBool::new(false));
        // A watchdog also bounds the unfixed implementation's runtime.
        let (finished, pending) = std::sync::mpsc::channel();
        let cancelled = stop.clone();
        let watchdog = std::thread::spawn(move || {
            if pending.recv_timeout(Duration::from_millis(2400)).is_err() {
                cancelled.store(true, Ordering::Release);
            }
        });
        let error = peer
            .download_piece_with_timeout(
                &meta,
                0,
                &mut |_| None,
                &stop,
                Duration::from_millis(1150),
            )
            .unwrap_err();
        let _ = finished.send(());
        watchdog.join().unwrap();
        assert!(
            !stop.load(Ordering::Acquire),
            "keepalives stalled the request until cancellation"
        );
        assert!(matches!(
            error.as_str(),
            EXPIRED | "Peer did not provide the requested piece"
        ));
        assert!(started.elapsed() < Duration::from_millis(2000));
    }

    #[test]
    fn only_new_piece_data_extends_the_request_deadline() {
        let payload = vec![42; BLOCK * 3];
        let info = value_dict(&[
            (b"name", Value::Bytes(b"progress.bin".to_vec())),
            (b"piece length", Value::Int((BLOCK * 4) as i64)),
            (b"length", Value::Int(payload.len() as i64)),
            (
                b"pieces",
                Value::Bytes(crate::crypto::sha1(&payload).to_vec()),
            ),
        ]);
        let meta = Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)]))).unwrap();
        for duplicate in [false, true] {
            let started = Instant::now();
            let frames = (0..3)
                .map(|n| {
                    let mut body = vec![0; 4];
                    let offset = if duplicate { 0 } else { n * BLOCK };
                    body.extend_from_slice(&(offset as u32).to_be_bytes());
                    body.extend_from_slice(&payload[offset..offset + BLOCK]);
                    (
                        started + Duration::from_millis(100 + n as u64 * 200),
                        frame(7, &body).unwrap(),
                    )
                })
                .collect();
            let stream = TimedMessages {
                frames,
                input: MemoryStream {
                    input: Vec::new(),
                    output: Vec::new(),
                },
            };
            let mut peer = memory_peer(Box::new(stream), Some(&meta));
            peer.choked = false;
            let result = peer.download_piece_with_timeout(
                &meta,
                0,
                &mut |_| None,
                &AtomicBool::new(false),
                Duration::from_millis(300),
            );
            if duplicate {
                assert!(matches!(
                    result.unwrap_err().as_str(),
                    EXPIRED | "Peer did not provide the requested piece"
                ));
            } else {
                assert_eq!(result.unwrap(), payload);
                assert!(started.elapsed() >= Duration::from_millis(500));
            }
        }
    }

    #[test]
    fn slow_drip_read_obeys_an_absolute_deadline_and_cancellation() {
        use std::net::TcpListener;
        for cancel in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
            let address = listener.local_addr().expect("address");
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("peer");
                for _ in 0..100 {
                    if stream.write_all(&[1]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            let mut stream = TcpStream::connect(address).expect("peer");
            let flag = Arc::new(AtomicBool::new(false));
            let canceller = if cancel {
                let flag = flag.clone();
                Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(40));
                    flag.store(true, Ordering::Release);
                }))
            } else {
                None
            };
            let started = Instant::now();
            let deadline = started
                + if cancel {
                    Duration::from_secs(30)
                } else {
                    Duration::from_millis(100)
                };
            assert!(
                read_exact_deadline(&mut stream, &mut [0; 4096], Some(&flag), deadline).is_err()
            );
            assert!(started.elapsed() < Duration::from_millis(500));
            drop(stream);
            if let Some(canceller) = canceller {
                canceller.join().expect("cancel");
            }
            server.join().expect("server");
        }
    }
    /// A non-socket stream: scripted input in small chunks, captured output,
    /// and `WouldBlock` once the input is exhausted, like an idle peer.
    struct MemoryStream {
        input: Vec<u8>,
        output: Vec<u8>,
    }

    struct TimedMessages {
        frames: VecDeque<(Instant, Vec<u8>)>,
        input: MemoryStream,
    }
    impl std::io::Read for TimedMessages {
        fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
            if self.input.input.is_empty()
                && let Some((_, frame)) = self.frames.pop_front_if(|(at, _)| Instant::now() >= *at)
            {
                self.input.input = frame;
            }
            self.input.read(data)
        }
    }
    impl Write for TimedMessages {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.input.write(data)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl NetworkStream for TimedMessages {
        fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }
        fn set_write_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl std::io::Read for MemoryStream {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.input.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let n = buffer.len().min(self.input.len()).min(7);
            buffer[..n].copy_from_slice(&self.input[..n]);
            self.input.drain(..n);
            Ok(n)
        }
    }

    impl Write for MemoryStream {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            let n = buffer.len().min(5);
            self.output.extend_from_slice(&buffer[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl NetworkStream for MemoryStream {
        fn set_read_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }

        fn set_write_timeout(&self, _: Option<Duration>) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn wire_protocol_runs_over_a_non_socket_stream() {
        let hash = [7; 20];
        let mut reply = vec![19];
        reply.extend_from_slice(b"BitTorrent protocol");
        reply.extend_from_slice(&[0, 0, 0, 0, 0, 0x10, 0, 0]);
        reply.extend_from_slice(&hash);
        reply.extend_from_slice(&[9; 20]);
        reply.extend_from_slice(&[0, 0, 0, 3, 5, 0xa0, 0x40]);
        let mut stream: Box<dyn NetworkStream> = Box::new(MemoryStream {
            input: reply,
            output: Vec::new(),
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(handshake_deadline(&mut *stream, &hash, &[1; 20], true, None, deadline).unwrap());
        assert_eq!(
            read_message_deadline(&mut *stream, None, deadline).unwrap(),
            (5, vec![0xa0, 0x40])
        );
        write_message_deadline(&mut *stream, 2, &[], None, deadline).unwrap();

        // An idle stream ends at the absolute deadline, and promptly on stop.
        for stop in [false, true] {
            let flag = AtomicBool::new(stop);
            let started = Instant::now();
            let deadline = started
                + if stop {
                    Duration::from_secs(30)
                } else {
                    Duration::from_millis(50)
                };
            let error = read_message_deadline(&mut *stream, Some(&flag), deadline)
                .unwrap_err()
                .to_string();
            let expected = if stop {
                "Download interrupted"
            } else {
                "Peer exceeded read deadline"
            };
            assert_eq!(error, expected);
            assert!(started.elapsed() < Duration::from_secs(1));
        }
    }

    /// A network that hands out one scripted `MemoryStream` and records the
    /// requested peer and timeout; it has no resolver, UDP or HTTP.
    struct Scripted {
        reply: Vec<u8>,
        dialed: std::sync::Mutex<Vec<(SocketAddr, Duration)>>,
    }

    impl super::super::transport::Network for Scripted {
        fn connect(
            &self,
            address: SocketAddr,
            timeout: Duration,
        ) -> Result<Box<dyn NetworkStream>> {
            self.dialed.lock().unwrap().push((address, timeout));
            Ok(Box::new(MemoryStream {
                input: self.reply.clone(),
                output: Vec::new(),
            }))
        }

        fn resolve(&self, _: &str, _: Instant) -> Result<Vec<SocketAddr>> {
            Err("No resolver in this fixture".into())
        }

        fn datagram(&self, _: bool) -> Result<Box<dyn crate::net::NetworkDatagram>> {
            Err("No UDP in this fixture".into())
        }

        fn http(&self) -> crate::net::HttpClient {
            unreachable!("peer connections never use HTTP")
        }

        fn listen(
            &self,
            _: SocketAddr,
        ) -> Result<Box<dyn super::super::transport::NetworkListener>> {
            Err("No listener in this fixture".into())
        }
    }

    #[test]
    fn peer_connections_dial_only_through_their_network() {
        let hash = [7; 20];
        let mut reply = vec![19];
        reply.extend_from_slice(b"BitTorrent protocol");
        reply.extend_from_slice(&[0; 8]);
        reply.extend_from_slice(&hash);
        reply.extend_from_slice(&[9; 20]);
        let network = Scripted {
            reply,
            dialed: std::sync::Mutex::new(Vec::new()),
        };
        // A documentation address: an ordinary dial could not reach it.
        let address: SocketAddr = "192.0.2.1:6881".parse().unwrap();
        let peer = Peer::connect_before(
            address,
            &hash,
            &[1; 20],
            PeerSettings {
                meta: None,
                port: 6881,
                pex: false,
                client_name: "Test/1.0",
                v2_wire: false,
                counters: Arc::new(super::super::TransferCounters::default()),
                download_gate: Arc::new(super::super::RateGate::default()),
                local_download_gate: Arc::new(super::super::RateGate::default()),
                network: &network,
                serving: None,
            },
            Instant::now() + Duration::from_millis(1500),
        )
        .unwrap();
        assert!(!peer.extensions);
        let dialed = network.dialed.lock().unwrap();
        assert_eq!(dialed.len(), 1);
        assert_eq!(dialed[0].0, address);
        assert!(dialed[0].1 <= Duration::from_millis(1500));
        drop(dialed);

        // A cancelled connection never asks the network for a stream.
        let stop = AtomicBool::new(true);
        let refused = Peer::connect_cancellable(
            address,
            &hash,
            &[1; 20],
            PeerSettings {
                meta: None,
                port: 6881,
                pex: false,
                client_name: "Test/1.0",
                v2_wire: false,
                counters: Arc::new(super::super::TransferCounters::default()),
                download_gate: Arc::new(super::super::RateGate::default()),
                local_download_gate: Arc::new(super::super::RateGate::default()),
                network: &network,
                serving: None,
            },
            &stop,
        );
        assert!(refused.is_err());
        assert_eq!(network.dialed.lock().unwrap().len(), 1);
    }

    #[test]
    fn malicious_hash_request_is_rejected() {
        let info = value_dict(&[
            (b"name", Value::Bytes(b"x".to_vec())),
            (b"piece length", Value::Int(BLOCK as i64)),
            (b"length", Value::Int(0)),
            (b"pieces", Value::Bytes(Vec::new())),
        ]);
        let encoded = crate::bencode::encode(&value_dict(&[(b"info", info)]));
        let meta = Meta::parse(&encoded).expect("empty torrent");
        assert!(hash_response(&meta, &[0; 48], None).is_err());
    }

    #[test]
    fn real_tcp_pex_is_accepted_only_for_public_metadata() {
        use std::net::TcpListener;
        for private in [false, true] {
            let info = value_dict(&[
                (b"name", Value::Bytes(b"x".to_vec())),
                (b"piece length", Value::Int(BLOCK as i64)),
                (b"length", Value::Int(0)),
                (b"pieces", Value::Bytes(Vec::new())),
                (b"private", Value::Int(i64::from(private))),
            ]);
            let meta = Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)])))
                .expect("meta");
            let hash = meta.v1.expect("v1");
            let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
            let address = listener.local_addr().expect("address");
            let worker = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("peer");
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("timeout");
                handshake(&mut stream, &hash, &[2; 20], false).expect("handshake");
                let (id, body) = read_message(&mut stream, None).expect("extended");
                assert_eq!(id, 20);
                let ext = crate::bencode::parse(&body[1..]).expect("ext");
                assert_eq!(
                    value_field(value_field(&ext, b"m").expect("m"), b"ut_pex").is_some(),
                    !private
                );
                assert_eq!(read_message(&mut stream, None).expect("interested").0, 2);
                let payload =
                    value_dict(&[(b"added", Value::Bytes(vec![127, 0, 0, 1, 0x1a, 0xe1]))]);
                let mut body = vec![EXT_PEX];
                body.extend(crate::bencode::encode(&payload));
                write_message(&mut stream, 20, &body, None).expect("pex");
            });
            let mut peer = Peer::connect(
                address,
                &hash,
                &[1; 20],
                PeerSettings {
                    meta: Some(&meta),
                    port: 6882,
                    pex: true,
                    client_name: "Test/1.0",
                    v2_wire: false,
                    counters: Arc::new(super::super::TransferCounters::default()),
                    download_gate: Arc::new(super::super::RateGate::default()),
                    local_download_gate: Arc::new(super::super::RateGate::default()),
                    network: &crate::torrent::transport::Direct,
                    serving: None,
                },
            )
            .expect("peer");
            let (id, body) = read_message(&mut *peer.stream, None).expect("pex");
            peer.ancillary(id, &body).expect("accept");
            if private {
                assert!(peer.discovered.is_empty());
            } else {
                assert_eq!(
                    peer.discovered,
                    vec!["127.0.0.1:6881".parse().expect("address")]
                );
            }
            worker.join().expect("worker");
        }
    }

    #[test]
    fn a_peer_requiring_encryption_is_reached_through_mse() {
        use std::net::TcpListener;
        let info = value_dict(&[
            (b"name", Value::Bytes(b"x".to_vec())),
            (b"piece length", Value::Int(BLOCK as i64)),
            (b"length", Value::Int(0)),
            (b"pieces", Value::Bytes(Vec::new())),
        ]);
        let meta =
            Meta::parse(&crate::bencode::encode(&value_dict(&[(b"info", info)]))).expect("meta");
        let hash = meta.v1.expect("v1");
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            // The plaintext attempt is dropped unanswered.
            let (mut plain, _) = listener.accept().expect("plaintext");
            let mut first = [0; 68];
            read_exact_deadline(&mut plain, &mut first, None, deadline).expect("handshake");
            assert_eq!(first[0], 19);
            drop(plain);
            let (stream, _) = listener.accept().expect("encrypted");
            let mut stream: Box<dyn NetworkStream> = Box::new(stream);
            read_exact_deadline(&mut *stream, &mut first, None, deadline).expect("key");
            assert_ne!(first[0], 19);
            let marker = super::super::mse::torrent_marker(&hash);
            let (mut stream, found) = super::super::mse::respond(
                stream,
                &first,
                |seen| Ok((*seen == marker).then_some(hash)),
                None,
                deadline,
            )
            .expect("encrypted handshake");
            assert_eq!(found, hash);
            handshake(&mut *stream, &hash, &[2; 20], false).expect("handshake");
            let (id, _) = read_message(&mut *stream, None).expect("extended");
            assert_eq!(id, 20);
        });
        Peer::connect(
            address,
            &hash,
            &[1; 20],
            PeerSettings {
                meta: Some(&meta),
                port: 6882,
                pex: false,
                client_name: "Test/1.0",
                v2_wire: false,
                counters: Arc::new(super::super::TransferCounters::default()),
                download_gate: Arc::new(super::super::RateGate::default()),
                local_download_gate: Arc::new(super::super::RateGate::default()),
                network: &crate::torrent::transport::Direct,
                serving: None,
            },
        )
        .expect("peer");
        worker.join().expect("worker");
    }
}
