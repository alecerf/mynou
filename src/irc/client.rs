//! One receiver per opt-in source; one shared shutdown monitor interrupts sockets.
use super::{
    Source,
    diagnosis::{Failure, Refusal, Seen},
    protocol::{Decoder, Event, Protocol},
};
use crate::{
    Result,
    config::Config,
    engine::{
        Engine, lock,
        schedule::{State as ScheduleState, Task},
    },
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
    /// The last refusal or error reply the server sent before the failure,
    /// sanitised, until the next failure or join.
    server_reply: Option<String>,
    retry_in_secs: u64,
    /// When a source that backs off connects again, in Unix seconds; 0
    /// while it does not back off.
    retry_at: u64,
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
            ("retry_at", self.retry_at),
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
            "server_reply",
            self.server_reply.clone().map_or(Value::Null, Value::from),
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
                            server_reply: None,
                            retry_in_secs: 0,
                            retry_at: 0,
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
        h.retry_at = if delay > 0 {
            crate::store::now().saturating_add(delay)
        } else {
            0
        };
        if matches!(phase, "connecting" | "backoff" | "stopped") {
            h.sasl_authenticated = false;
            h.nickserv_authenticated = false;
        }
        if matches!(phase, "connected" | "backoff" | "stopped") {
            h.reason = None;
            h.server_reply = None;
        }
    }
}
/// Why a source failed, when its configuration explains it.
fn explained(source: &Source, error: &str) -> Option<(&'static str, String)> {
    super::invite::failure(source, error).or_else(|| super::release::failure(source, error))
}
/// Server and bot replies one connection logs at most.
const NOTED: u32 = 8;
/// A connection that stayed this long in the channel starts the backoff over.
const SETTLED: Duration = Duration::from_secs(30);
/// The error of a command the server's closed connection could not take.
const SEND_CLOSED: &str = "IRC: the server closed the connection before a command was sent";
/// The shortest wait, in seconds, after an attempt that failed: servers
/// commonly refuse a connection that comes back from one address within
/// tens of seconds, and a VPN's address is shared. `reconnect_max_secs`
/// still bounds it.
const FLOOR: u64 = 30;
/// The shortest wait, in seconds, after a server asked the client to stay
/// away, even beyond `reconnect_max_secs`: coming back sooner would only
/// meet the same throttle or ban.
const STAY_AWAY: u64 = 300;
/// Sent once a joined connection has been quiet for half its idle timeout:
/// the server's PONG shows the link is alive before the timeout ends it.
const KEEPALIVE: &str = "PING :mynou";
/// How long the server has to answer JOIN: some delay it while services run.
const JOIN_WAIT: Duration = Duration::from_secs(30);
/// Why the next attempt waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pause {
    /// The connection stayed in the channel: start over from the shortest
    /// delay.
    Settled,
    /// The attempt failed: keep the doubling, from at least [`FLOOR`].
    Failed,
    /// The configuration explains the failure: asking again soon would only
    /// repeat it, so wait the longest delay.
    Explained,
    /// The server asked to stay away: wait at least [`STAY_AWAY`].
    StayAway,
}
/// The delay before the next attempt, within the source's `(min, max)`
/// reconnect bounds except after a server asked to stay away.
fn pace(delay: u64, (min, max): (u64, u64), pause: Pause) -> u64 {
    match pause {
        Pause::Settled => min,
        Pause::Failed => delay.max(FLOOR).clamp(min, max),
        Pause::Explained => max,
        Pause::StayAway => max.max(STAY_AWAY),
    }
}
/// One connection attempt: its protocol state, and how it ended.
struct Attempt {
    protocol: Protocol,
    /// The health code and reason of a failure the client saw itself.
    failure: Option<(&'static str, String)>,
    /// Server and bot replies logged so far.
    noted: u32,
    /// When the latest JOIN was written.
    join_sent: Option<Instant>,
}
/// How an attempt ended, for the log and the health.
struct Ending {
    code: &'static str,
    reason: String,
    server_reply: Option<String>,
    /// The reason, and the server's last reply when the reason lacks it.
    log: String,
    /// The configuration explains the failure.
    explained: bool,
    /// The server asked the client to stay away for a while.
    stay_away: bool,
}
impl Ending {
    /// Why the next attempt waits; `settled` when the connection stayed in
    /// the channel.
    fn pause(&self, settled: bool) -> Pause {
        if self.stay_away {
            Pause::StayAway
        } else if self.explained {
            Pause::Explained
        } else if settled {
            Pause::Settled
        } else {
            Pause::Failed
        }
    }
}
impl Attempt {
    fn new(source: &Source) -> Self {
        Self {
            protocol: Protocol::new(source.clone()),
            failure: None,
            noted: 0,
            join_sent: None,
        }
    }
    /// ` while waiting for registration`, whether JOIN was written when the
    /// join was awaited, or nothing once joined.
    fn during(&self) -> String {
        let Some(waiting) = self.protocol.waiting_for() else {
            return String::new();
        };
        match self.join_sent {
            Some(at) if self.protocol.awaiting_join() => format!(
                " while waiting for an answer to JOIN {}, sent {} s earlier",
                self.protocol.channel(),
                at.elapsed().as_secs()
            ),
            _ if self.protocol.awaiting_join() => {
                format!(" while waiting for {waiting}, before JOIN was sent")
            }
            _ => format!(" while waiting for {waiting}"),
        }
    }
    /// Keeps a failure the client saw, and gives its reason as the error.
    fn fail(&mut self, failure: (&'static str, String)) -> String {
        let reason = failure.1.clone();
        self.failure = Some(failure);
        reason
    }
    /// Logs a reply from the server or the invite bot, a bounded number of
    /// times per connection.
    fn note(&mut self, id: &str, text: &str) {
        if self.noted < NOTED {
            self.noted += 1;
            crate::info!("IRC {id}: {text}");
        }
    }
    fn ending(&self, source: &Source, result: &Result<()>) -> Ending {
        let protocol = &self.protocol;
        let refused = protocol.refused();
        let known = result.as_ref().err().and_then(|e| explained(source, e));
        let explained = known.is_some();
        let stay_away = refused.is_some_and(Refusal::stay_away);
        let closed = || format!("the server closed the connection{}", self.during());
        let (code, mut reason) = if let Some(known) = known {
            known
        } else if let Some(refusal) = refused {
            ("server_refused", refusal.reason())
        } else if let Some(failure) = &self.failure {
            failure.clone()
        } else {
            match result {
                Ok(()) => ("connection_closed", closed()),
                Err(error) if error == SEND_CLOSED => ("connection_closed", closed()),
                Err(error) => {
                    let error = error.strip_prefix("IRC: ").unwrap_or(error);
                    let reason = super::diagnosis::sanitize(error, &[]);
                    ("connection_or_protocol_failed", reason)
                }
            }
        };
        // Before the join, what the invite command achieved.
        if !explained
            && protocol.registered()
            && !protocol.joined()
            && let Some(summary) = protocol.invite_summary()
        {
            reason = format!("{reason} ({summary})");
        }
        let server_reply = protocol.reply().map(str::to_owned);
        // A refusal's reason already holds the server's words.
        let log = match &server_reply {
            Some(reply) if code != "server_refused" => format!("{reason}; the server said {reply}"),
            _ => reason.clone(),
        };
        Ending {
            code,
            reason,
            server_reply,
            log,
            explained,
            stay_away,
        }
    }
}
impl Engine {
    /// Each enabled IRC source for the schedule: always on while connected,
    /// running while it connects, and backing off until it tries again.
    pub(crate) fn irc_schedule(&self, config: &Config) -> Vec<Task> {
        let Ok(runtime) = lock(&self.irc_runtime) else {
            return Vec::new();
        };
        let mut tasks = Vec::new();
        for source in config.irc.sources.iter().filter(|s| s.enabled) {
            let task = Task::new(source.id.clone(), source.id.clone()).continuous();
            let Some(health) = runtime.health.get(&source.id) else {
                tasks.push(task.hold(ScheduleState::Waiting, "Not connected yet"));
                continue;
            };
            let task = match health.phase.as_str() {
                "connected" => task,
                "backoff" => {
                    let reason = health.reason.clone().or_else(|| health.last_error.clone());
                    let mut task = task.hold(
                        ScheduleState::Backoff,
                        reason.unwrap_or_else(|| "The connection ended".to_owned()),
                    );
                    task.next_run_at = (health.retry_at > 0).then_some(health.retry_at);
                    task
                }
                "stopped" => task.hold(ScheduleState::Off, "Stopped"),
                "disconnected" | "disabled" => {
                    task.hold(ScheduleState::Waiting, "Not connected yet")
                }
                _ => {
                    let mut task = task;
                    task.state = ScheduleState::Running;
                    task
                }
            };
            tasks.push(task);
        }
        tasks
    }
}

pub(crate) fn start(engine: &Arc<Engine>, handles: &mut Vec<JoinHandle<()>>) {
    let sources = if let Ok(mut runtime) = engine.irc_runtime.lock() {
        engine
            .config()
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
                let mut attempt = Attempt::new(&source);
                let result = connected(&engine, &source, &mut attempt);
                if let Ok(mut r) = engine.irc_runtime.lock() {
                    r.sockets.remove(&source.id);
                }
                if engine.stopped.load(Ordering::Acquire) {
                    break;
                }
                let ending = attempt.ending(&source, &result);
                let settled = attempt.protocol.joined() && started.elapsed() >= SETTLED;
                let bounds = (source.reconnect_min_secs, source.reconnect_max_secs);
                delay = pace(delay, bounds, ending.pause(settled));
                match &result {
                    Err(_) => crate::warn!("IRC {}: {}; again in {delay} s", source.id, ending.log),
                    Ok(()) => crate::info!(
                        "IRC {}: disconnected: {}; again in {delay} s",
                        source.id,
                        ending.log
                    ),
                }
                health(&engine, &source.id, "backoff", Some(ending.code), delay);
                if let Ok(mut r) = engine.irc_runtime.lock()
                    && let Some(h) = r.health.get_mut(&source.id)
                {
                    h.reason = Some(ending.reason);
                    h.server_reply = ending.server_reply;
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
    /// What the last read found, so that a failed read above, under TLS
    /// too, can tell a timeout from a closed or reset connection.
    seen: Seen,
}
impl Wire {
    fn new(stream: DeadlineStream) -> Self {
        Self(Arc::new(std::sync::Mutex::new(WireState {
            stream,
            ahead: Vec::new(),
            end: false,
            seen: Seen::Nothing,
        })))
    }
    fn state(&self) -> std::io::Result<std::sync::MutexGuard<'_, WireState>> {
        self.0.lock().map_err(|_| std::io::ErrorKind::Other.into())
    }
    /// Forgets what earlier reads found, before a read whose failure the
    /// client explains.
    fn forget(&self) {
        if let Ok(mut state) = self.state() {
            state.seen = Seen::Nothing;
        }
    }
    fn seen(&self) -> Seen {
        self.state().map_or(Seen::Nothing, |state| state.seen)
    }
    /// Waits until input arrives, keeping it for the next read, or `until`:
    /// false when nothing came by then.
    fn wait(&self, until: Instant) -> std::io::Result<bool> {
        let mut state = self.state()?;
        if !state.ahead.is_empty() || state.end {
            return Ok(true);
        }
        if until <= Instant::now() {
            return Ok(false);
        }
        state.stream.set_deadline(until);
        let mut bytes = [0; 4096];
        match state.stream.read(&mut bytes) {
            Ok(0) => {
                state.end = true;
                state.seen = Seen::End;
            }
            Ok(n) => {
                state.ahead.extend_from_slice(&bytes[..n]);
                state.seen = Seen::Data;
            }
            Err(e) if super::diagnosis::timeout(&e) => return Ok(false),
            Err(e) => {
                state.seen = Seen::Broken(e.kind());
                return Err(e);
            }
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
            state.seen = Seen::Data;
            return Ok(n);
        }
        if state.end {
            state.seen = Seen::End;
            return Ok(0);
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let result = state.stream.read(bytes);
        let seen = match &result {
            Ok(0) => Seen::End,
            Ok(_) => Seen::Data,
            Err(e) if super::diagnosis::timeout(e) => Seen::Silence,
            Err(e) => Seen::Broken(e.kind()),
        };
        state.end = seen == Seen::End;
        state.seen = seen;
        result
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
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, NotConnected};
    if line.len() > 510 || line.chars().any(char::is_control) {
        return Err("IRC: outgoing command exceeds bounds".into());
    }
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.write_all(b"\r\n"))
        .map_err(|e| match e.kind() {
            BrokenPipe | ConnectionAborted | ConnectionReset | NotConnected => SEND_CLOSED.into(),
            _ => "IRC: cannot send command".into(),
        })
}
fn connected(engine: &Arc<Engine>, source: &Source, attempt: &mut Attempt) -> Result<()> {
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
    let opened = Instant::now();
    let mut stream = if tls {
        // IRC has no ALPN name: an ALPN offer could route it to a web server.
        match crate::tls::TlsStream::connect_stream(stream, &url.host, None) {
            Ok(stream) => Stream::Tls(Box::new(stream)),
            Err(error) => {
                let failure = Failure {
                    seen: wire.seen(),
                    expired: Instant::now() >= deadline,
                    tls,
                    during: " during the TLS handshake",
                    quiet: opened.elapsed().as_secs(),
                };
                return Err(attempt.fail(failure.describe(&error)));
            }
        }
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
    let mut decoder = Decoder::default();
    let mut buffer = [0; 4096];
    let mut partial_started = None;
    let mut last_complete = Instant::now();
    let mut last_input = Instant::now();
    let mut ready = false;
    let mut window = Instant::now();
    let mut messages = 0_u32;
    // The wait for an invitation, or the delay before asking again. Each one
    // moves the registration deadline once, and their number is bounded.
    let mut timer: Option<Instant> = None;
    // Whether a PING asked the server to show the link is alive since the
    // last input: a quiet channel on a server that seldom pings is not a
    // dead link.
    let mut pinged = false;
    while !engine.stopped.load(Ordering::Acquire) {
        if let Some(at) = timer
            && !stream.buffered()
            && Instant::now() < at
        {
            match wire.wait(at.min(deadline)) {
                Ok(false) if Instant::now() < deadline => continue,
                Ok(_) => {}
                Err(error) => {
                    let failure = Failure {
                        seen: wire.seen(),
                        expired: false,
                        tls,
                        during: &attempt.during(),
                        quiet: last_input.elapsed().as_secs(),
                    };
                    return Err(attempt.fail(failure.describe(&error.to_string())));
                }
            }
        }
        let quiet = ready && !pinged && timer.is_none() && partial_started.is_none();
        if quiet && !stream.buffered() {
            let at = last_input + Duration::from_secs(source.idle_timeout_secs / 2);
            match wire.wait(at) {
                Ok(false) => {
                    // The last read's deadline may have passed: give the
                    // write time of its own.
                    stream.deadline(Instant::now() + Duration::from_secs(10));
                    send(&mut stream, KEEPALIVE)?;
                    pinged = true;
                    continue;
                }
                Ok(true) => {}
                Err(error) => {
                    let failure = Failure {
                        seen: wire.seen(),
                        expired: false,
                        tls,
                        during: &attempt.during(),
                        quiet: last_input.elapsed().as_secs(),
                    };
                    return Err(attempt.fail(failure.describe(&error.to_string())));
                }
            }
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
            wire.forget();
            let n = match stream.read(&mut buffer) {
                Ok(n) => n,
                Err(error) => {
                    let failure = Failure {
                        seen: wire.seen(),
                        expired: Instant::now() >= until || super::diagnosis::timeout(&error),
                        tls,
                        during: &attempt.during(),
                        quiet: last_input.elapsed().as_secs(),
                    };
                    return Err(attempt.fail(failure.describe(&error.to_string())));
                }
            };
            if n == 0 {
                return Ok(());
            }
            last_input = Instant::now();
            pinged = false;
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
                None => attempt.protocol.elapsed(),
                Some(message) => {
                    if window.elapsed() >= Duration::from_secs(1) {
                        window = Instant::now();
                        messages = 0;
                    }
                    messages += 1;
                    if messages > 256 {
                        return Err("IRC: message rate exceeds bounds".into());
                    }
                    attempt.protocol.receive(&message)?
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
                    // Never the command: it holds the secret.
                    crate::info!(
                        "IRC {}: invite request {} sent to {}; waiting up to {} s for an INVITE",
                        source.id,
                        attempt.protocol.invite_requests(),
                        wait.nick,
                        wait.timeout_secs
                    );
                    let at = Instant::now() + Duration::from_secs(wait.timeout_secs);
                    timer = Some(at);
                    deadline = at + Duration::from_secs(10);
                }
                Event::Retry(secs) => {
                    health(engine, &source.id, "inviting", None, secs);
                    if let Some(refusal) = attempt.protocol.refusal() {
                        crate::info!(
                            "IRC {}: {}; asking for an invitation again in {secs} s",
                            source.id,
                            refusal.reason()
                        );
                    }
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
                    timer = None;
                    let sent = Instant::now();
                    deadline = sent + JOIN_WAIT;
                    if let Some(invite) = &source.invite {
                        if attempt.protocol.invited() {
                            crate::info!(
                                "IRC {}: INVITE to {} received; joining",
                                source.id,
                                source.channel
                            );
                        } else {
                            crate::info!(
                                "IRC {}: no INVITE to {} from {} within {} s; joining anyway",
                                source.id,
                                source.channel,
                                invite.nick,
                                invite.timeout_secs
                            );
                        }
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
                    attempt.join_sent = Some(sent);
                    // Never the key.
                    crate::info!(
                        "IRC {}: JOIN {} sent; waiting up to {} s for the server",
                        source.id,
                        source.channel,
                        JOIN_WAIT.as_secs()
                    );
                }
                Event::Joined => {
                    ready = true;
                    timer = None;
                    health(engine, &source.id, "connected", None, 0);
                }
                Event::ServerReply(reply) => {
                    attempt.note(&source.id, &format!("the server replied {reply}"));
                }
                Event::BotReply(reply) => {
                    let nick = source.invite.as_ref().map_or("", |i| i.nick.as_str());
                    attempt.note(&source.id, &format!("{nick} replied: {reply}"));
                }
                Event::Heard(message) => {
                    let text = format!("while waiting for the join, received {message}");
                    attempt.note(&source.id, &text);
                }
                Event::Note(text) => crate::info!("IRC {}: {text}", source.id),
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
                                let flag = |key| report.get(key).and_then(Value::as_bool);
                                if flag("ignored") == Some(true) {
                                    h.ignored = h.ignored.saturating_add(1);
                                } else if flag("queued") != Some(true) {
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

#[cfg(test)]
mod tests {
    use super::{Pause, pace};

    #[test]
    fn a_failure_never_reconnects_within_seconds_and_a_throttle_waits_minutes() {
        // The default bounds: 1 s after a settled connection, at most 60 s.
        let bounds = (1, 60);
        assert_eq!(pace(1, bounds, Pause::Settled), 1);
        assert_eq!(pace(1, bounds, Pause::Failed), 30);
        assert_eq!(pace(60, bounds, Pause::Failed), 60);
        assert_eq!(pace(1, bounds, Pause::Explained), 60);
        assert_eq!(pace(1, bounds, Pause::StayAway), 300);
        // Repeated failures double from the floor up to the longest delay.
        let mut delay = 1;
        let mut waits = Vec::new();
        for _ in 0..7 {
            delay = pace(delay, (1, 900), Pause::Failed);
            waits.push(delay);
            delay = delay.saturating_mul(2).min(900);
        }
        assert_eq!(waits, [30, 60, 120, 240, 480, 900, 900]);
        assert_eq!(pace(1, (45, 900), Pause::Failed), 45);
        assert_eq!(pace(1, (1, 900), Pause::StayAway), 900);
        // A source bounded below the floor keeps its bound, except when the
        // server asks to stay away.
        assert_eq!(pace(1, (1, 5), Pause::Failed), 5);
        assert_eq!(pace(1, (1, 5), Pause::StayAway), 300);
    }
}
