//! One receiver per opt-in source; one shared shutdown monitor interrupts sockets.
use super::{
    Source,
    protocol::{Decoder, Event, Protocol},
};
use crate::{
    Result,
    engine::{Engine, lock},
    json::Value,
    net::DeadlineStream,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) struct Health {
    phase: String,
    attempts: u64,
    received: u64,
    duplicates: u64,
    rejected: u64,
    /// Releases announced in a category that is not followed, or while
    /// downloads are off.
    ignored: u64,
    last_received: u64,
    last_error: Option<String>,
    /// Why the last attempt failed, when known, until the next failure or join.
    reason: Option<String>,
    retry_in_secs: u64,
    sasl_authenticated: bool,
    nickserv_authenticated: bool,
    /// The last prefix that used the sender's nickname from another user or
    /// host, so that a moved announcer can be configured again.
    unexpected_sender: Option<String>,
}
impl Health {
    /// Counts the outcome of a release announcement.
    fn count(&mut self, outcome: &str) {
        if matches!(outcome, "unmatched" | "rejected") {
            self.rejected = self.rejected.saturating_add(1);
            return;
        }
        self.received = self.received.saturating_add(1);
        self.last_received = crate::store::now();
        match outcome {
            "duplicate" => self.duplicates = self.duplicates.saturating_add(1),
            "ignored" => self.ignored = self.ignored.saturating_add(1),
            _ => {}
        }
    }
    pub(crate) fn to_json(&self) -> Value {
        let mut v = Value::object();
        v.insert("phase", self.phase.clone());
        v.insert("sasl_authenticated", self.sasl_authenticated);
        v.insert("nickserv_authenticated", self.nickserv_authenticated);
        for (k, n) in [
            ("attempts", self.attempts),
            ("received", self.received),
            ("duplicates", self.duplicates),
            ("rejected", self.rejected),
            ("ignored", self.ignored),
            ("last_received", self.last_received),
            ("retry_in_secs", self.retry_in_secs),
        ] {
            v.insert(k, n.to_string());
        }
        v.insert(
            "last_error",
            self.last_error.clone().map_or(Value::Null, Value::from),
        );
        v.insert(
            "reason",
            self.reason.clone().map_or(Value::Null, Value::from),
        );
        v.insert(
            "unexpected_sender",
            self.unexpected_sender
                .clone()
                .map_or(Value::Null, Value::from),
        );
        v
    }
}
pub(crate) struct Runtime {
    pub health: BTreeMap<String, Health>,
    sockets: BTreeMap<String, crate::source_network::direct::Irc>,
    started: BTreeSet<String>,
    monitor_started: bool,
}
impl Runtime {
    pub(crate) fn new(sources: &[Source]) -> Self {
        Self {
            health: sources
                .iter()
                .map(|s| {
                    (
                        s.id.clone(),
                        Health {
                            phase: if s.enabled {
                                "disconnected"
                            } else {
                                "disabled"
                            }
                            .into(),
                            attempts: 0,
                            received: 0,
                            duplicates: 0,
                            rejected: 0,
                            ignored: 0,
                            last_received: 0,
                            last_error: None,
                            reason: None,
                            retry_in_secs: 0,
                            sasl_authenticated: false,
                            nickserv_authenticated: false,
                            unexpected_sender: None,
                        },
                    )
                })
                .collect(),
            sockets: BTreeMap::new(),
            started: BTreeSet::new(),
            monitor_started: false,
        }
    }
}
fn health(engine: &Engine, id: &str, phase: &str, error: Option<&str>, delay: u64) {
    if let Ok(mut runtime) = engine.irc_runtime.lock()
        && let Some(h) = runtime.health.get_mut(id)
    {
        h.phase = phase.into();
        h.last_error = error.map(str::to_owned);
        h.retry_in_secs = delay;
        if matches!(phase, "connecting" | "backoff" | "stopped") {
            h.sasl_authenticated = false;
            h.nickserv_authenticated = false;
        }
        if matches!(phase, "connected" | "backoff" | "stopped") {
            h.reason = None;
        }
    }
}
/// Why a source failed, when its configuration explains it.
fn explained(source: &Source, error: &str) -> Option<(&'static str, String)> {
    super::invite::failure(source, error).or_else(|| super::release::failure(source, error))
}
pub(crate) fn start(engine: &Arc<Engine>, handles: &mut Vec<JoinHandle<()>>) {
    let sources = if let Ok(mut runtime) = engine.irc_runtime.lock() {
        engine
            .config
            .irc
            .sources
            .iter()
            .filter(|s| s.enabled && runtime.started.insert(s.id.clone()))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        return;
    };
    if sources.is_empty() {
        return;
    }
    let monitor = if let Ok(mut r) = engine.irc_runtime.lock() {
        let start = !r.monitor_started;
        r.monitor_started = true;
        start
    } else {
        false
    };
    if monitor {
        let e = engine.clone();
        handles.push(thread::spawn(move || {
            while !e.stopped.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(50));
            }
            if let Ok(r) = e.irc_runtime.lock() {
                for socket in r.sockets.values() {
                    socket.shutdown();
                }
            }
        }));
    }
    for source in sources {
        let engine = engine.clone();
        handles.push(thread::spawn(move || {
            let mut delay = source.reconnect_min_secs;
            while !engine.stopped.load(Ordering::Acquire) {
                health(&engine, &source.id, "connecting", None, 0);
                if let Ok(mut r) = engine.irc_runtime.lock()
                    && let Some(h) = r.health.get_mut(&source.id)
                {
                    h.attempts = h.attempts.saturating_add(1);
                }
                let started = Instant::now();
                let result = connected(&engine, &source);
                if let Ok(mut r) = engine.irc_runtime.lock() {
                    r.sockets.remove(&source.id);
                }
                if engine.stopped.load(Ordering::Acquire) {
                    break;
                }
                let failure = result.as_ref().err().and_then(|e| explained(&source, e));
                if failure.is_some() {
                    // Asking a bot again at once would only repeat its refusal.
                    delay = source.reconnect_max_secs;
                } else if started.elapsed() >= Duration::from_secs(30) {
                    delay = source.reconnect_min_secs;
                }
                match &result {
                    Err(error) => crate::warn!("IRC {}: {error}; again in {delay} s", source.id),
                    Ok(()) => crate::info!("IRC {}: disconnected; again in {delay} s", source.id),
                }
                health(
                    &engine,
                    &source.id,
                    "backoff",
                    Some(match (&failure, &result) {
                        (Some((code, _)), _) => code,
                        (None, Err(_)) => "connection_or_protocol_failed",
                        (None, Ok(())) => "connection_closed",
                    }),
                    delay,
                );
                if let Some((_, reason)) = failure
                    && let Ok(mut r) = engine.irc_runtime.lock()
                    && let Some(h) = r.health.get_mut(&source.id)
                {
                    h.reason = Some(reason);
                }
                engine.wait(delay * 1000);
                delay = delay.saturating_mul(2).min(source.reconnect_max_secs);
            }
            health(&engine, &source.id, "stopped", None, 0);
        }));
    }
}
struct ProtectedStream {
    stream: Box<dyn crate::net::NetworkStream>,
    engine: std::sync::Weak<Engine>,
    timeout: std::sync::Mutex<Option<Duration>>,
}
impl Read for ProtectedStream {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let timeout = *self.timeout.lock().map_err(|_| std::io::ErrorKind::Other)?;
        let deadline = Instant::now() + timeout.unwrap_or(Duration::from_secs(180));
        loop {
            if self.engine.upgrade().is_none_or(|e| {
                e.stopped.load(Ordering::Acquire) || e.source_network.generation().is_err()
            }) {
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(std::io::ErrorKind::TimedOut)?;
            self.stream
                .set_read_timeout(Some(remaining.min(Duration::from_millis(100))))?;
            match self.stream.read(bytes) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                result => return result,
            }
        }
    }
}
impl Write for ProtectedStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.stream.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}
impl crate::net::NetworkStream for ProtectedStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        *self.timeout.lock().map_err(|_| std::io::ErrorKind::Other)? = timeout;
        Ok(())
    }
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }
}
enum Stream {
    Tcp(DeadlineStream),
    Tls(Box<crate::tls::TlsStream>),
}
impl Stream {
    fn deadline(&mut self, deadline: Instant) {
        match self {
            Self::Tcp(s) => s.set_deadline(deadline),
            Self::Tls(s) => s.set_deadline(deadline),
        }
    }
    fn buffered(&self) -> bool {
        match self {
            Self::Tcp(_) => false,
            Self::Tls(s) => s.buffered(),
        }
    }
}
/// The connection under TLS, shared with the receive loop so that it can wait
/// for input until a timer: a timeout inside a TLS record would end the
/// connection, a timeout before any byte of one does not.
#[derive(Clone)]
struct Wire(Arc<std::sync::Mutex<WireState>>);
struct WireState {
    stream: DeadlineStream,
    ahead: Vec<u8>,
    end: bool,
}
impl Wire {
    fn new(stream: DeadlineStream) -> Self {
        Self(Arc::new(std::sync::Mutex::new(WireState {
            stream,
            ahead: Vec::new(),
            end: false,
        })))
    }
    fn state(&self) -> std::io::Result<std::sync::MutexGuard<'_, WireState>> {
        self.0.lock().map_err(|_| std::io::ErrorKind::Other.into())
    }
    /// Waits until input arrives, keeping it for the next read, or `until`:
    /// false when nothing came by then.
    fn wait(&self, until: Instant) -> Result<bool> {
        let mut state = self.state().map_err(|_| "IRC: read failed")?;
        if !state.ahead.is_empty() || state.end {
            return Ok(true);
        }
        if until <= Instant::now() {
            return Ok(false);
        }
        state.stream.set_deadline(until);
        let mut bytes = [0; 4096];
        match state.stream.read(&mut bytes) {
            Ok(0) => state.end = true,
            Ok(n) => state.ahead.extend_from_slice(&bytes[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(read_failure(&e)),
        }
        Ok(true)
    }
}
impl Read for Wire {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let mut state = self.state()?;
        if !state.ahead.is_empty() {
            let n = bytes.len().min(state.ahead.len());
            bytes[..n].copy_from_slice(&state.ahead[..n]);
            state.ahead.drain(..n);
            return Ok(n);
        }
        if state.end {
            return Ok(0);
        }
        state.stream.read(bytes)
    }
}
impl Write for Wire {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.state()?.stream.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.state()?.stream.flush()
    }
}
impl crate::net::NetworkStream for Wire {
    // The deadline stream above sets the remaining time before each operation.
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.state()?
            .stream
            .set_deadline(Instant::now() + timeout.unwrap_or(Duration::from_secs(180)));
        Ok(())
    }
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)
    }
}
impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(b),
            Self::Tls(s) => s.read(b),
        }
    }
}
impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(b),
            Self::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}
/// Why a read failed: a timeout, or the reason the connection gave, such as
/// a TLS server's alert.
fn read_failure(error: &std::io::Error) -> String {
    if crate::net::timed_out(error) {
        "IRC: read timed out".into()
    } else {
        format!("IRC: read failed: {error}")
    }
}
fn credential(variable: &Option<String>) -> Result<Option<String>> {
    variable
        .as_ref()
        .map(|name| {
            let v =
                crate::config::lookup(name).ok_or("IRC: configured credential is unavailable")?;
            if v.is_empty() || v.len() > 256 || v.bytes().any(|b| b <= 32 || b == 127) {
                return Err("IRC: configured credential is invalid".into());
            }
            Ok(v)
        })
        .transpose()
}
fn send(stream: &mut Stream, line: &str) -> Result<()> {
    if line.len() > 510 || line.chars().any(char::is_control) {
        return Err("IRC: outgoing command exceeds bounds".into());
    }
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.write_all(b"\r\n"))
        .map_err(|_| "IRC: cannot send command".into())
}
pub(crate) fn connected(engine: &Arc<Engine>, source: &Source) -> Result<()> {
    source.protection.check(Some(&engine.source_network))?;
    if let Some(release) = &source.announcement_release {
        release.credential()?;
    }
    let password = credential(&source.password_env)?;
    let key = credential(&source.join_key_env)?;
    let mut authentication = source
        .sasl
        .as_ref()
        .map(super::sasl::Settings::commands)
        .transpose()?;
    let mut identification = source
        .nickserv
        .as_ref()
        .map(super::NickServ::command)
        .transpose()?;
    let invitation = source
        .invite
        .as_ref()
        .map(super::Invite::command)
        .transpose()?;
    let (url, tls) = source.endpoint()?;
    let mut deadline = Instant::now() + Duration::from_secs(10);
    let stream = if source.protection == crate::source_network::Protection::Protected {
        let network = &engine.source_network;
        let authority = if url.host.contains(':') {
            format!("[{}]:{}", url.host, url.port)
        } else {
            format!("{}:{}", url.host, url.port)
        };
        let mut connected = None;
        for address in network.resolve(&authority, deadline)?.into_iter().take(8) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("IRC: connection deadline exceeded")?;
            if let Ok(stream) = network.connect(address, remaining) {
                connected = Some(stream);
                break;
            }
        }
        DeadlineStream::from_stream(
            Box::new(ProtectedStream {
                stream: connected.ok_or("IRC: connection failed")?,
                engine: Arc::downgrade(engine),
                timeout: std::sync::Mutex::new(None),
            }),
            deadline,
        )
    } else {
        let (stream, socket) = crate::source_network::direct::irc(&url.host, url.port, deadline)?;
        let mut runtime = lock(&engine.irc_runtime)?;
        runtime.sockets.insert(source.id.clone(), socket);
        if engine.stopped.load(Ordering::Acquire) {
            runtime
                .sockets
                .get(&source.id)
                .ok_or("IRC: shutdown handle unavailable")?
                .shutdown();
            return Ok(());
        }
        drop(runtime);
        stream
    };
    let wire = Wire::new(stream);
    let stream = DeadlineStream::from_stream(Box::new(wire.clone()), deadline);
    let mut stream = if tls {
        // IRC has no ALPN name: an ALPN offer could route it to a web server.
        Stream::Tls(Box::new(crate::tls::TlsStream::connect_stream(
            stream, &url.host, None,
        )?))
    } else {
        Stream::Tcp(stream)
    };
    health(engine, &source.id, "registering", None, 0);
    if let Some(password) = password {
        send(&mut stream, &format!("PASS {password}"))?;
    }
    if source.sasl.is_some() {
        send(&mut stream, "CAP LS 302")?;
    }
    send(&mut stream, &format!("NICK {}", source.nickname))?;
    send(&mut stream, &format!("USER {} 0 * :Mynou", source.nickname))?;
    let mut protocol = Protocol::new(source.clone());
    let mut decoder = Decoder::default();
    let mut buffer = [0; 4096];
    let mut partial_started = None;
    let mut last_complete = Instant::now();
    let mut ready = false;
    let mut window = Instant::now();
    let mut messages = 0_u32;
    // The wait for an invitation, or the delay before asking again. Each one
    // moves the registration deadline once, and their number is bounded.
    let mut timer: Option<Instant> = None;
    while !engine.stopped.load(Ordering::Acquire) {
        if let Some(at) = timer
            && !stream.buffered()
            && Instant::now() < at
            && !wire.wait(at.min(deadline))?
            && Instant::now() < deadline
        {
            continue;
        }
        let inputs = if timer.is_some_and(|at| Instant::now() >= at) {
            timer = None;
            vec![None]
        } else {
            let until = if !ready {
                deadline
            } else if let Some(started) = partial_started {
                started + Duration::from_secs(10)
            } else {
                last_complete + Duration::from_secs(source.idle_timeout_secs)
            };
            stream.deadline(until);
            let n = stream.read(&mut buffer).map_err(|e| read_failure(&e))?;
            if n == 0 {
                return Ok(());
            }
            let was_partial = decoder.has_partial();
            let decoded = decoder.feed(&buffer[..n])?;
            if !decoded.is_empty() {
                last_complete = Instant::now();
            }
            if decoder.has_partial() {
                if !was_partial || !decoded.is_empty() {
                    partial_started = Some(Instant::now());
                }
            } else {
                partial_started = None;
            }
            decoded.into_iter().map(Some).collect::<Vec<_>>()
        };
        for input in inputs {
            let event = match input {
                None => protocol.elapsed(),
                Some(message) => {
                    if window.elapsed() >= Duration::from_secs(1) {
                        window = Instant::now();
                        messages = 0;
                    }
                    messages += 1;
                    if messages > 256 {
                        return Err("IRC: message rate exceeds bounds".into());
                    }
                    protocol.receive(&message)?
                }
            };
            match event {
                Event::Ignore => {}
                Event::Reply(reply) => {
                    send(&mut stream, &reply)?;
                    if reply == "AUTHENTICATE PLAIN" {
                        health(engine, &source.id, "authenticating", None, 0);
                    } else if reply == "CAP END" {
                        if let Some(h) = lock(&engine.irc_runtime)?.health.get_mut(&source.id) {
                            h.sasl_authenticated = true;
                        }
                        health(engine, &source.id, "registering", None, 0);
                    }
                }
                Event::Authenticate => {
                    for command in authentication
                        .take()
                        .ok_or("IRC: SASL response already sent")?
                    {
                        send(&mut stream, &command)?;
                    }
                }
                Event::Identify => {
                    health(engine, &source.id, "identifying", None, 0);
                    send(
                        &mut stream,
                        &identification
                            .take()
                            .ok_or("IRC: NickServ identification already sent")?,
                    )?;
                }
                Event::Invite => {
                    if source.nickserv.is_some()
                        && let Some(h) = lock(&engine.irc_runtime)?.health.get_mut(&source.id)
                    {
                        h.nickserv_authenticated = true;
                    }
                    let (command, wait) = invitation
                        .as_ref()
                        .zip(source.invite.as_ref())
                        .ok_or("IRC: no invite command is configured")?;
                    health(engine, &source.id, "inviting", None, 0);
                    send(&mut stream, command)?;
                    let at = Instant::now() + Duration::from_secs(wait.timeout_secs);
                    timer = Some(at);
                    deadline = at + Duration::from_secs(10);
                }
                Event::Retry(secs) => {
                    health(engine, &source.id, "inviting", None, secs);
                    let at = Instant::now() + Duration::from_secs(secs);
                    timer = Some(at);
                    deadline = at + Duration::from_secs(10);
                }
                Event::Join => {
                    if source.nickserv.is_some()
                        && let Some(h) = lock(&engine.irc_runtime)?.health.get_mut(&source.id)
                    {
                        h.nickserv_authenticated = true;
                    }
                    if source.invite.is_some() {
                        timer = None;
                        deadline = Instant::now() + Duration::from_secs(10);
                    }
                    health(engine, &source.id, "joining", None, 0);
                    send(
                        &mut stream,
                        &format!(
                            "JOIN {}{}",
                            source.channel,
                            key.as_ref().map_or(String::new(), |s| format!(" {s}"))
                        ),
                    )?;
                }
                Event::Joined => {
                    ready = true;
                    timer = None;
                    health(engine, &source.id, "connected", None, 0);
                }
                Event::Stranger(prefix) => {
                    if let Some(h) = lock(&engine.irc_runtime)?.health.get_mut(&source.id) {
                        h.unexpected_sender = Some(prefix);
                    }
                }
                Event::Announcement(body) if source.announcement_release.is_some() => {
                    let outcome = engine.irc_announce_release(source, &body)?;
                    if let Some(h) = lock(&engine.irc_runtime)?.health.get_mut(&source.id) {
                        h.count(outcome);
                    }
                }
                Event::Announcement(body) if source.announcement_lookup.is_some() => {
                    // Only an unverified candidate is kept; the lookup worker resolves it.
                    match source.lookup_candidate(&body) {
                        Ok(Some(candidate)) => {
                            let report = engine.irc_queue_candidate(source, candidate)?;
                            let mut runtime = lock(&engine.irc_runtime)?;
                            if let Some(h) = runtime.health.get_mut(&source.id) {
                                h.received = h.received.saturating_add(1);
                                h.last_received = crate::store::now();
                                if report.get("queued").and_then(Value::as_bool) != Some(true) {
                                    h.duplicates = h.duplicates.saturating_add(1);
                                }
                            }
                        }
                        _ => {
                            if let Some(h) = lock(&engine.irc_runtime)?.health.get_mut(&source.id) {
                                h.rejected = h.rejected.saturating_add(1);
                            }
                        }
                    }
                }
                Event::Announcement(body) => {
                    // Only a content error is recoverable: the sender is already
                    // authorized and the line framed. Storage and policy errors below
                    // still end the connection.
                    let Ok(announcement) = source.decode_payload(&body) else {
                        if let Some(h) = lock(&engine.irc_runtime)?.health.get_mut(&source.id) {
                            h.rejected = h.rejected.saturating_add(1);
                        }
                        continue;
                    };
                    let value = announcement.to_json();
                    let report =
                        engine.irc_receive(&source.id, &source.sender, &source.channel, &value)?;
                    let mut runtime = lock(&engine.irc_runtime)?;
                    if let Some(h) = runtime.health.get_mut(&source.id) {
                        h.received = h.received.saturating_add(1);
                        h.last_received = crate::store::now();
                        if report.get("duplicate").and_then(Value::as_bool) == Some(true) {
                            h.duplicates = h.duplicates.saturating_add(1);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
