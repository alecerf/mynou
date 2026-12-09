//! HTTP API with bounded requests and no framework. It answers this machine
//! without sign-in and, once `listen` is reachable from the network, other
//! machines with a session (see `access`), never a page of another site.
use crate::{
    Result,
    access::{self, Access, SignIn},
    engine::{Engine, Workers, lock, public_job},
    integrations,
    json::{self, Value},
    stopping::{self, Then},
    store::Request,
    ui, ws,
};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_BODY: usize = 1_048_576;
/// A torrent added over existing files: its .torrent, in Base64, may be as
/// large as a client takes one.
const MAX_ADD_BODY: usize = 12 * 1_048_576;
const MAX_HEADER: usize = 16_384;
/// Transfers one bulk control changes at most.
const MAX_CONTROLLED: usize = 500;
/// Total time one response may take to leave the socket, however slowly the
/// client reads. Each write is also bounded by `WRITE_STEP`.
const RESPONSE_DEADLINE: Duration = Duration::from_secs(10);
const WRITE_STEP: Duration = Duration::from_secs(5);
const WRITE_CHUNK: usize = 16_384;
pub struct Api {
    listener: TcpListener,
    engine: Arc<Engine>,
    access: Arc<Access>,
}
fn listen(address: &str) -> Result<TcpListener> {
    let listener = TcpListener::bind(address).map_err(|e| {
        let hint = match address.parse::<SocketAddr>() {
            Ok(a) if a.port() < 1024 && !a.ip().is_unspecified() => {
                "; macOS lets an account use a port below 1024 only on 0.0.0.0 or [::]"
            }
            _ => "",
        };
        format!("Cannot bind the API listener on {address}: {e}{hint}")
    })?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(listener)
}

/// The API listener bound before storage opens. Until then it answers health
/// checks and `GET /api/status`, and refuses every other route as unavailable.
pub struct Startup {
    listener: TcpListener,
    access: Arc<Access>,
    ready: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Startup {
    /// Refuses a listener reachable from the network until `access` has a
    /// password or the local network is open.
    pub fn bind(config: &crate::config::Config, access: Arc<Access>) -> Result<Self> {
        access::require(&config.listen, access.is_set(), config.local_network_open)?;
        let listener = listen(&config.listen)?;
        let ready = Arc::new(AtomicBool::new(false));
        let thread = {
            let listener = listener.try_clone().map_err(|e| e.to_string())?;
            let ready = ready.clone();
            let gate = Gate {
                access: access.clone(),
                listener: listener.local_addr().map_err(|e| e.to_string())?,
                allowed_hosts: config.allowed_hosts.clone(),
                local_network_open: config.local_network_open,
            };
            thread::spawn(move || interim(&listener, &gate, &ready, Interim::Starting))
        };
        Ok(Self {
            listener,
            access,
            ready,
            thread: Some(thread),
        })
    }

    pub fn address(&self) -> Result<SocketAddr> {
        self.listener.local_addr().map_err(|e| e.to_string())
    }

    /// Hands the listener to the full API once storage is open.
    pub fn serve(mut self, engine: Arc<Engine>) -> Result<Api> {
        self.stop();
        Ok(Api {
            listener: self.listener.try_clone().map_err(|e| e.to_string())?,
            engine,
            access: self.access.clone(),
        })
    }

    fn stop(&mut self) {
        self.ready.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What a request must satisfy before anything but health and the interface
/// is answered.
#[derive(Clone)]
struct Gate {
    access: Arc<Access>,
    listener: SocketAddr,
    allowed_hosts: Vec<String>,
    local_network_open: bool,
}

impl Gate {
    /// The `Host` names this listener and an `Origin`, when sent, is this one.
    fn addressed(&self, headers: &BTreeMap<String, String>) -> bool {
        let host = headers.get("host").map(String::as_str).unwrap_or("");
        access::allowed_host(host, self.listener, &self.allowed_hosts)
            && headers
                .get("origin")
                .is_none_or(|origin| ws::same_origin(origin, host))
    }

    /// Needs no sign-in: from this machine, or from the local network once
    /// the owner opened it.
    fn free(&self, stream: &TcpStream, local: bool) -> bool {
        local
            || self.local_network_open
                && stream
                    .peer_addr()
                    .is_ok_and(|peer| access::local_network(peer.ip()))
    }

    /// Needs no sign-in, or signed in.
    fn admitted(&self, free: bool, headers: &BTreeMap<String, String>) -> bool {
        free || self
            .access
            .signed_in(headers.get("cookie").map(String::as_str))
    }
}

/// Whether a connection comes from this machine (see `access::local_peer`).
fn local(stream: &TcpStream) -> bool {
    matches!((stream.peer_addr(), stream.local_addr()), (Ok(peer), Ok(local)) if access::local_peer(peer, local))
}

/// What the listener answers while the full API does not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Interim {
    /// Storage is being opened.
    Starting,
    /// Mynou stops, or reopens its engine for new settings.
    Stopping,
}

/// Answers health, status and refusals until `done`, for `phase`.
fn interim(listener: &TcpListener, gate: &Gate, done: &AtomicBool, phase: Interim) {
    let mut threads: Vec<JoinHandle<()>> = Vec::new();
    while !done.load(Ordering::Acquire) {
        threads.retain(|thread| !thread.is_finished());
        match listener.accept() {
            Ok((mut stream, _)) if threads.len() < 8 => {
                let gate = gate.clone();
                threads.push(thread::spawn(move || {
                    let _ = interim_connection(&mut stream, &gate, phase);
                }));
            }
            Ok((mut stream, _)) => {
                let _ = crate::net::blocking(&stream);
                let _ = respond_within(
                    &mut stream,
                    503,
                    error("API busy"),
                    Duration::from_millis(100),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    for thread in threads {
        let _ = thread.join();
    }
}

fn interim_connection(stream: &mut TcpStream, gate: &Gate, phase: Interim) -> Result<()> {
    let HttpRequest {
        method,
        target: path,
        headers,
        ..
    } = match read_request(stream) {
        Ok(v) => v,
        Err(e) => return respond(stream, 400, error(&e)),
    };
    let starting = phase == Interim::Starting;
    let mut status = Value::object();
    status.insert("status", if starting { "starting" } else { "stopping" });
    status.insert("version", env!("CARGO_PKG_VERSION"));
    if method == "GET" && (path == "/healthz" || path == "/readyz") {
        // Alive while storage opens; never ready, and stopping is not alive.
        let alive = starting && path == "/healthz";
        return respond(stream, if alive { 200 } else { 503 }, status);
    }
    if !gate.addressed(&headers) {
        return respond(stream, 403, error(FOREIGN));
    }
    // Signing in waits for storage; the interface keeps asking until then.
    let session = starting && path == "/api/session";
    if !session && !gate.admitted(gate.free(stream, local(stream)), &headers) {
        return respond(stream, 401, error(SIGN_IN));
    }
    if method == "GET" && path == "/api/status" {
        if !starting {
            status.insert("stopping", stopping::report());
            let blocked = crate::storage::report(crate::store::now());
            status.insert("storage_blocked", blocked);
        }
        return respond(stream, 200, status);
    }
    let refusal = if starting {
        "Mynou is starting: storage is being opened"
    } else {
        "Mynou is stopping"
    };
    respond(stream, 503, error(refusal))
}

/// Health and status, answered on their own while the full API does not:
/// as Mynou stops, or reopens its engine for new settings. A stop waiting
/// on calls that do not return still answers.
struct Holding {
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Holding {
    fn start(listener: &TcpListener, gate: Gate) -> Option<Self> {
        let listener = listener.try_clone().ok()?;
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let thread = thread::Builder::new()
            .spawn(move || interim(&listener, &gate, &stop, Interim::Stopping))
            .ok()?;
        Some(Self {
            done,
            thread: Some(thread),
        })
    }

    /// Keeps answering until the process exits or runs its update.
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits until `deadline` at most for the API requests in flight, then for
/// the workers. Returns the parts of Mynou that did not stop by then.
fn stop_by(
    threads: &mut Vec<JoinHandle<()>>,
    workers: Option<Workers>,
    deadline: Instant,
) -> Vec<&'static str> {
    stopping::waiting_for("API requests");
    let requests = threads.drain(..).map(|thread| ("API requests", thread));
    let mut unfinished = stopping::join_by(requests.collect(), deadline);
    if let Some(workers) = workers {
        stopping::waiting_for("workers");
        unfinished.extend(workers.stop_by(deadline));
    }
    unfinished
}

/// Drops `engine`, with its native transfers and storage, waiting until
/// `deadline` at most: the part that did not stop by then, if any.
fn release_by(engine: Arc<Engine>, deadline: Instant) -> Option<&'static str> {
    const PART: &str = "native transfers and storage";
    stopping::waiting_for(PART);
    stopping::run_by(PART, deadline, move || drop(engine)).err()
}

impl Api {
    pub fn bind(engine: Arc<Engine>) -> Result<Self> {
        let config = engine.config();
        let access = Arc::new(Access::new(lock(&engine.store)?.access()?));
        access::require(&config.listen, access.is_set(), config.local_network_open)?;
        Ok(Self {
            listener: listen(&config.listen)?,
            engine,
            access,
        })
    }
    pub fn address(&self) -> Result<SocketAddr> {
        self.listener.local_addr().map_err(|e| e.to_string())
    }
    /// Serve a caller-managed engine. VPN changes retire it; the caller must
    /// reopen it. The standalone service uses `run_supervised` instead.
    pub fn run(self) -> Result<()> {
        self.run_inner(false)
    }

    /// Own service workers and replace entire immutable engine generations.
    pub fn run_supervised(self) -> Result<()> {
        self.run_inner(true)
    }

    fn run_inner(mut self, supervised: bool) -> Result<()> {
        self.engine.supervised.store(supervised, Ordering::Release);
        let mut workers = supervised.then(|| self.engine.start());
        let mut threads: Vec<JoinHandle<()>> = Vec::new();
        let listener = self.listener.local_addr().map_err(|e| e.to_string())?;
        while !self.engine.stopped.load(Ordering::Acquire) {
            if supervised && (self.engine.vpn_needs_reload() || self.engine.settings_need_reload())
            {
                // Close admission, finish API work and worker shutdown, then
                // drop the old client/listener before constructing its successor.
                self.engine.retire_vpn_generation();
                self.engine.stopped.store(true, Ordering::Release);
                stopping::begin();
                let holding = Holding::start(&self.listener, self.gate(listener));
                let deadline = Instant::now() + stopping::STOP_WITHIN;
                let mut unfinished = stop_by(&mut threads, workers.take(), deadline);
                // The API requests stopped, so no change is applying while
                // Mynou runs, unless one did not stop: then nothing reopens.
                // It guards no data: a change that panicked holds nothing.
                let applying = match self.engine.settings_apply.try_lock() {
                    Ok(guard) => Some(guard),
                    Err(std::sync::TryLockError::Poisoned(held)) => Some(held.into_inner()),
                    Err(std::sync::TryLockError::WouldBlock) => None,
                };
                if applying.is_none() && !unfinished.contains(&"API requests") {
                    unfinished.push("API requests");
                }
                let previous = crate::config::Config::clone(&self.engine.config());
                let settings = self.engine.take_pending_settings().map(|mut config| {
                    // The listener stays bound until the next start.
                    crate::settings::keep_listen(&mut config, &previous);
                    config
                });
                drop(applying);
                let operator = self.engine.vpn.as_ref().filter(|v| !v.changed()).cloned();
                // Destroy the old Arc before reopening storage and its
                // exclusive process lock.
                unfinished.extend(release_by(self.engine, deadline));
                if !unfinished.is_empty() {
                    // What did not stop may still hold the storage.
                    stopping::note(&unfinished);
                    return Err("Settings were not applied: part of Mynou did not stop".into());
                }
                self.engine = match settings {
                    None => Engine::open_operator(previous, true, false, true, operator)?,
                    Some(config) => {
                        let document = config.document.clone();
                        let opened =
                            Engine::open_operator(config, true, false, true, operator.clone())
                                .and_then(|engine| {
                                    engine.save_settings(&document)?;
                                    Ok(engine)
                                });
                        match opened {
                            Ok(engine) => engine,
                            Err(reason) => {
                                // Keep serving the settings that worked; the
                                // failed document is not saved.
                                let engine =
                                    Engine::open_operator(previous, true, false, true, operator)?;
                                *lock(&engine.settings_error)? =
                                    Some(format!("Settings were not applied: {reason}"));
                                engine
                            }
                        }
                    }
                };
                self.engine.supervised.store(true, Ordering::Release);
                drop(holding);
                workers = Some(self.engine.start());
                continue;
            }
            let mut i = 0;
            while i < threads.len() {
                if threads[i].is_finished() {
                    let h = threads.swap_remove(i);
                    let _ = h.join();
                } else {
                    i += 1;
                }
            }
            match self.listener.accept() {
                Ok((mut stream, _)) if threads.len() < 32 => {
                    let engine = self.engine.clone();
                    let gate = self.gate(listener);
                    threads.push(thread::spawn(move || {
                        let local = local(&stream);
                        let _ = connection(&mut stream, &engine, &gate, local);
                    }));
                }
                Ok((mut stream, _)) => {
                    let _ = crate::net::blocking(&stream);
                    let _ = respond_within(
                        &mut stream,
                        503,
                        error("API busy"),
                        Duration::from_millis(100),
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(e) => return Err(format!("Cannot accept an API connection: {e}")),
            }
        }
        // Health and status keep answering while Mynou stops; a stop that
        // waits on calls that do not return gives up on them at its deadline.
        stopping::begin();
        let holding = Holding::start(&self.listener, self.gate(listener));
        if supervised {
            let then = if crate::update::restart_requested() {
                Then::Restart
            } else {
                Then::Exit(0)
            };
            stopping::guard(stopping::STOP_WITHIN, then);
        }
        let deadline = Instant::now() + stopping::STOP_WITHIN;
        let mut unfinished = stop_by(&mut threads, workers.take(), deadline);
        unfinished.extend(release_by(self.engine, deadline));
        stopping::note(&unfinished);
        if supervised && let Some(holding) = holding {
            holding.keep();
        }
        Ok(())
    }

    /// Who may ask what: allowed names follow the settings the engine runs
    /// with.
    fn gate(&self, listener: SocketAddr) -> Gate {
        Gate {
            access: self.access.clone(),
            listener,
            allowed_hosts: self.engine.config().allowed_hosts.clone(),
            local_network_open: self.engine.config().local_network_open,
        }
    }
}

fn error(message: &str) -> Value {
    let mut v = Value::object();
    v.insert("error", message);
    v
}
struct HttpRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}
fn read_request(stream: &mut TcpStream) -> Result<HttpRequest> {
    crate::net::blocking(stream)?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    // Read in blocks; what follows the blank line is the start of the body.
    let mut data = Vec::new();
    let mut chunk = [0; 4096];
    let end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        if data.len() >= MAX_HEADER || std::time::Instant::now() > deadline {
            return Err("Headers are too large or timed out".into());
        }
        let n = loop {
            match stream.read(&mut chunk) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                other => break other.map_err(|_| "Incomplete headers")?,
            }
        };
        if n == 0 {
            return Err("Incomplete headers".into());
        }
        data.extend_from_slice(&chunk[..n]);
    };
    if end > MAX_HEADER {
        return Err("Headers are too large or timed out".into());
    }
    let early = data.split_off(end);
    let text = std::str::from_utf8(&data).map_err(|_| "Headers are not valid UTF-8")?;
    let mut lines = text[..text.len() - 4].split("\r\n");
    let first = lines.next().ok_or("Missing request")?;
    let parts: Vec<_> = first.split(' ').collect();
    if parts.len() != 3
        || parts[2] != "HTTP/1.1"
        || !parts[1].starts_with('/')
        || parts[1].contains(['#', '\\'])
        || parts[1].len() > 4096
        || !parts[0].bytes().all(|b| b.is_ascii_uppercase())
    {
        return Err("Invalid HTTP request line".into());
    }
    let mut headers = BTreeMap::new();
    for line in lines {
        let (key, value) = line.split_once(':').ok_or("Invalid header")?;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.bytes().any(|b| b < 32 && b != 9 || b == 127)
        {
            return Err("Invalid header".into());
        }
        let key = key.to_ascii_lowercase();
        if headers.insert(key, value.trim().to_owned()).is_some() {
            return Err("Duplicate headers are not allowed".into());
        }
    }
    if !headers.contains_key("host")
        || headers.contains_key("transfer-encoding")
        || headers.contains_key("expect")
    {
        return Err("Host is required; Transfer-Encoding and Expect are not supported".into());
    }
    let length = match headers.get("content-length") {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
            v.parse::<usize>().map_err(|_| "Invalid content length")?
        }
        Some(_) => return Err("Invalid content length".into()),
        None => 0,
    };
    let limit = if parts[0] == "POST" && parts[1] == "/api/transfers" {
        MAX_ADD_BODY
    } else {
        MAX_BODY
    };
    if length > limit {
        return Err("Request body is too large".into());
    }
    if parts[0] == "GET" && length != 0 {
        return Err("GET requests must not have a body".into());
    }
    let mut body = vec![0; length];
    let mut offset = early.len().min(length);
    body[..offset].copy_from_slice(&early[..offset]);
    while offset < length {
        if std::time::Instant::now() > deadline {
            return Err("Request body timed out".into());
        }
        let n = stream
            .read(&mut body[offset..])
            .map_err(|_| "Incomplete request body")?;
        if n == 0 {
            return Err("Incomplete request body".into());
        }
        offset += n;
    }
    Ok(HttpRequest {
        method: parts[0].into(),
        target: parts[1].into(),
        headers,
        body,
    })
}
fn connection(
    stream: &mut TcpStream,
    engine: &Arc<Engine>,
    gate: &Gate,
    local: bool,
) -> Result<()> {
    let HttpRequest {
        method,
        target: path,
        headers,
        body,
    } = match read_request(stream) {
        Ok(v) => v,
        Err(e) => return respond(stream, 400, error(&e)),
    };
    if method == "GET" && (path == "/healthz" || path == "/readyz") {
        let stopped = engine.stopped.load(Ordering::Acquire);
        // Liveness stays healthy while startup validation runs; readiness
        // waits for it.
        let starting = path == "/readyz" && engine.starting.load(Ordering::Acquire);
        let mut v = Value::object();
        v.insert(
            "status",
            if stopped {
                "stopping"
            } else if starting {
                match engine.startup_state() {
                    Ok("failed") | Err(_) => "failed",
                    _ => "starting",
                }
            } else {
                "ok"
            },
        );
        v.insert("version", env!("CARGO_PKG_VERSION"));
        return respond(stream, if stopped || starting { 503 } else { 200 }, v);
    }
    if method == "GET"
        && let Some(asset) = ui::asset(&path)
    {
        return respond_asset(stream, asset);
    }
    if !gate.addressed(&headers) {
        return respond(stream, 403, error(FOREIGN));
    }
    if matches!(method.as_str(), "POST" | "DELETE")
        && !body.is_empty()
        && headers
            .get("content-type")
            .is_none_or(|v| v.split(';').next() != Some("application/json"))
    {
        return respond(
            stream,
            415,
            error("Content-Type application/json is required"),
        );
    }
    // A proxy on this Mac or on the local network would make every client it
    // serves look local: a forwarded request always needs a session.
    let proxied = access::proxied(&headers);
    let local = local && !proxied;
    let free = !proxied && gate.free(stream, local);
    if path == "/api/session" {
        return session(stream, engine, gate, free, &method, &headers, &body);
    }
    if !gate.admitted(free, &headers) {
        return respond(stream, 401, error(SIGN_IN));
    }
    if path == "/api/access" {
        let (status, value) = match network_access(engine, gate, local, &method, &body) {
            Ok(reply) => reply,
            Err(e) => (400, error(&e)),
        };
        return respond(stream, status, value);
    }
    if method == "GET" && path == "/ws" {
        return upgrade(stream, engine, &headers, &|| gate.admitted(free, &headers));
    }
    if method == "GET" && path == "/api/report" {
        return respond_report(stream, engine);
    }
    if method == "GET"
        && let Some(tail) = path.strip_prefix("/api/library/art/")
    {
        return respond_art(stream, engine, tail);
    }
    // An answer that could not be served for now, as one that gave up
    // waiting behind a disk that does not answer, is 503 with a code.
    match route(engine, &method, &path, &body) {
        Ok((status, value)) => respond(stream, status, value),
        Err(e) => {
            let status = crate::storage::status(&e);
            respond(stream, status, crate::storage::failure(&e))
        }
    }
}
const FOREIGN: &str = "Mynou answers only its own host names and pages; add this name to the allowed host names in Settings, Network";
const SIGN_IN: &str = "Sign in to use Mynou from this computer";

fn password(body: &[u8]) -> Result<Option<String>> {
    if body.len() > 4096 {
        return Err("The password is too long".into());
    }
    let value = control_body(body, &["password"], false)?;
    match value.get("password") {
        Some(Value::String(password)) => Ok(Some(password.clone())),
        Some(Value::Null) => Ok(None),
        _ => Err("password must be a string or null".into()),
    }
}

fn session_cookie(value: &str, max_age: u64) -> String {
    format!(
        "Set-Cookie: {}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict\r\n",
        access::COOKIE
    )
}

/// Records a refused sign-in without the password: the service journal takes
/// a fixed code, the terminal also the address.
fn note_refusal(engine: &Engine, stream: &TcpStream, code: &str) {
    let _ = crate::service::log(&engine.config().data_dir, code);
    if let Ok(peer) = stream.peer_addr() {
        crate::warn!("{} from {}", code.replace('_', " "), peer.ip());
    }
}

/// The debug report, one tar file to save, sent as it is read.
fn respond_report(stream: &mut TcpStream, engine: &Arc<Engine>) -> Result<()> {
    let members = crate::report::members(engine);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-tar\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"{}.tar\"\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\n\r\n",
        crate::report::length(&members),
        crate::report::name()
    );
    // Up to the archive's bound and more: far more time than a JSON answer.
    let deadline = Instant::now() + RESPONSE_DEADLINE * 30;
    write_within(stream, head.as_bytes(), deadline)
        .and_then(|()| {
            crate::report::write(members, &mut |chunk| write_within(stream, chunk, deadline))
        })
        .map_err(|e| format!("Cannot write the response: {e}"))
}

/// A title's catalog poster or backdrop, `KIND/TMDB_ID/poster|backdrop`, as
/// an image the page loads by address and the browser keeps for a day.
fn respond_art(stream: &mut TcpStream, engine: &Engine, tail: &str) -> Result<()> {
    let parts: Vec<&str> = tail.split('/').collect();
    let [kind, id, size] = parts.as_slice() else {
        return respond(stream, 404, error("Unknown library image"));
    };
    let numeric = !id.is_empty() && id.len() <= 16 && id.bytes().all(|b| b.is_ascii_digit());
    let tmdb_id = id.parse::<u64>().ok().filter(|_| numeric);
    let (Some(tmdb_id), "movie" | "series", "poster" | "backdrop") = (tmdb_id, *kind, *size) else {
        return respond(stream, 404, error("Unknown library image"));
    };
    let wide = *size == "backdrop";
    let image = integrations::catalog_art(&engine.config(), kind, tmdb_id, wide);
    let (content_type, body) = match image {
        Ok(image) => image,
        Err(e) => return respond(stream, 404, error(&e)),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: private, max-age=86400\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\n\r\n",
        body.len()
    );
    let deadline = Instant::now() + RESPONSE_DEADLINE;
    write_within(stream, head.as_bytes(), deadline)
        .and_then(|()| write_within(stream, &body, deadline))
        .map_err(|e| format!("Cannot write the response: {e}"))
}

/// `GET` tells whether this client must and did sign in, `POST` signs in
/// with the password and `DELETE` signs out.
fn session(
    stream: &mut TcpStream,
    engine: &Engine,
    gate: &Gate,
    free: bool,
    method: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Result<()> {
    let mut value = Value::object();
    match method {
        "GET" => {
            value.insert("required", !free);
            value.insert("signed_in", gate.admitted(free, headers));
            value.insert("password_set", gate.access.is_set());
            respond(stream, 200, value)
        }
        "POST" => {
            let password = match password(body) {
                Ok(Some(password)) => password,
                Ok(None) => return respond(stream, 400, error("password is required")),
                Err(e) => return respond(stream, 400, error(&e)),
            };
            let peer = stream.peer_addr().map_err(|e| e.to_string())?.ip();
            match gate.access.sign_in(peer, &password)? {
                SignIn::Session(cookie) => {
                    value.insert("signed_in", true);
                    respond_with(
                        stream,
                        200,
                        value,
                        &session_cookie(&cookie, access::SESSION_SECS),
                    )
                }
                SignIn::Wrong => {
                    note_refusal(engine, stream, "sign_in_refused");
                    respond(stream, 401, error("Wrong password"))
                }
                SignIn::Throttled(wait) => {
                    note_refusal(engine, stream, "sign_in_throttled");
                    let minutes = wait.as_secs().div_ceil(60);
                    respond(
                        stream,
                        429,
                        error(&format!(
                            "Too many failed sign-ins: try again in {minutes} min"
                        )),
                    )
                }
                SignIn::Unset => respond(
                    stream,
                    403,
                    error(
                        "Network access has no password yet: set one in Settings, Network, on the Mac running Mynou",
                    ),
                ),
            }
        }
        "DELETE" => {
            // The session ends on the server too, so a copied cookie stops
            // working. Credentials change only under the store lock.
            let mut store = lock(&engine.store)?;
            if let Some(next) = gate
                .access
                .sign_out(headers.get("cookie").map(String::as_str))?
            {
                store.save_access(Some(&next))?;
                gate.access.replace(Some(next));
            }
            drop(store);
            value.insert("signed_in", false);
            respond_with(stream, 200, value, &session_cookie("", 0))
        }
        _ => respond(stream, 404, error("Not found")),
    }
}

/// Network access as the Settings page shows it (`GET`), and the password,
/// which only this machine may set or remove (`POST {"password"}`, null to
/// remove). A new password signs every other client out, and so does
/// `POST {"sign_out_everywhere": true}`, which keeps the password.
fn network_access(
    engine: &Engine,
    gate: &Gate,
    local: bool,
    method: &str,
    body: &[u8],
) -> Result<(u16, Value)> {
    let config = engine.config();
    let report = || {
        let mut value = Value::object();
        value.insert("password_set", gate.access.is_set());
        value.insert("from_this_mac", local);
        value.insert("listen", config.listen.as_str());
        value.insert("listen_from_start", config.listen_override.is_some());
        value.insert(
            "local_network_open_from_start",
            engine
                .config()
                .listen_override
                .is_some_and(|value| value.opens_local_network),
        );
        value.insert(
            "local_name",
            access::local_name().map_or(Value::Null, |name| Value::String(format!("{name}.local"))),
        );
        value.insert(
            "address",
            access::network_address().map_or(Value::Null, |ip| Value::String(ip.to_string())),
        );
        value
    };
    match method {
        "GET" => Ok((200, report())),
        "POST" => {
            if !local {
                return Ok((
                    403,
                    error("Change the network access password on the Mac running Mynou"),
                ));
            }
            if body.len() <= 4096
                && control_body(body, &["sign_out_everywhere"], false)
                    .is_ok_and(|v| v.get("sign_out_everywhere") == Some(&Value::Bool(true)))
            {
                // Credentials change only under the store lock, so a password
                // saved meanwhile is never overwritten by an older copy.
                let mut store = lock(&engine.store)?;
                let Some(current) = gate.access.current() else {
                    return Ok((
                        409,
                        error("Network access has no password: nobody is signed in"),
                    ));
                };
                let renewed = current.renewed()?;
                store.save_access(Some(&renewed))?;
                gate.access.replace(Some(renewed));
                drop(store);
                return Ok((200, report()));
            }
            let credentials = match password(body)? {
                Some(password) => Some(access::Credentials::new(&password)?),
                None => {
                    // Without a password, the network needs the local network open.
                    let saved = lock(&engine.saved_settings)?.as_ref().map(|document| {
                        let listen = document.get("listen").and_then(Value::as_str);
                        let open = document
                            .get("access")
                            .and_then(|a| a.get("local_network_open"))
                            .and_then(Value::as_bool)
                            == Some(true);
                        listen.is_none_or(access::loopback) || open
                    });
                    if !(access::loopback(&config.listen) || config.local_network_open)
                        || saved == Some(false)
                    {
                        return Ok((
                            409,
                            error("Turn off network access before removing its password"),
                        ));
                    }
                    None
                }
            };
            let mut store = lock(&engine.store)?;
            store.save_access(credentials.as_ref())?;
            gate.access.replace(credentials);
            drop(store);
            Ok((200, report()))
        }
        _ => Ok((404, error("Not found"))),
    }
}
pub(crate) fn route(
    engine: &Arc<Engine>,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, Value)> {
    // Until every startup stage passed, only reads and shutdown are served.
    if method != "GET"
        && !matches!(
            (method, path),
            (
                "POST",
                "/api/shutdown"
                    | "/api/vpn/control"
                    | "/api/settings"
                    | "/api/secrets"
                    | "/api/plex/pin"
                    | "/api/plex/server"
                    | "/api/plex/disconnect"
            )
        )
        && engine.starting.load(Ordering::Acquire)
    {
        return Ok((
            503,
            error("Mynou is still validating storage; see startup in status"),
        ));
    }
    match (method, path) {
        ("GET", "/api/status") => Ok((200, engine.status()?)),
        ("GET", "/api/schedule") => Ok((200, engine.schedule()?)),
        ("GET", "/api/stats") => Ok((200, engine.stats()?)),
        ("GET", "/api/vpn") => Ok((200, engine.vpn_status())),
        ("GET", "/api/update") => Ok((200, crate::update::report())),
        ("POST", "/api/update") => Ok((200, crate::update::check_now())),
        ("POST", "/api/update/install") => {
            if crate::update::staged().is_none() {
                return Ok((409, error("No update is ready to install")));
            }
            // A stop would wait on calls that do not return: 503.
            crate::storage::answering(crate::update::WAITS_FOR_STORAGE)?;
            // Mynou stops cleanly, backs up its state and restarts updated.
            crate::update::request_restart();
            engine.stopped.store(true, Ordering::Release);
            let mut v = Value::object();
            v.insert("status", "installing");
            Ok((202, v))
        }
        ("GET", path) if path == "/api/logs" || path.starts_with("/api/logs?") => {
            let query = crate::logs::query(path.split_once('?').map_or("", |(_, query)| query))?;
            crate::logs::fold_output();
            let logs = crate::logs::directory(&engine.config().data_dir);
            Ok((200, crate::logs::tail(&logs, &query)?))
        }
        ("GET", "/api/settings") => Ok((200, engine.settings()?)),
        ("POST", "/api/settings") => {
            let text = std::str::from_utf8(body).map_err(|_| "Invalid settings encoding")?;
            let value = json::parse(text)?;
            let reply = engine.update_settings(&value)?;
            // Accepted: a new engine applies it.
            let applying = reply.get("state").and_then(Value::as_str) == Some("applying");
            Ok((if applying { 202 } else { 200 }, reply))
        }
        ("POST", "/api/plex/pin") => Ok((200, engine.plex_pin()?)),
        ("GET", path) if path.starts_with("/api/plex/pin/") => {
            let id = path["/api/plex/pin/".len()..]
                .parse()
                .map_err(|_| "Invalid PIN")?;
            Ok((200, engine.plex_pin_state(id)?))
        }
        ("GET", "/api/plex/servers") => Ok((200, engine.plex_servers()?)),
        ("POST", "/api/plex/server") => Ok((
            200,
            engine.plex_choose(&control_body(body, &["id"], false)?)?,
        )),
        ("GET", "/api/plex/sections") => Ok((200, engine.plex_sections()?)),
        ("POST", "/api/plex/disconnect") => Ok((200, engine.plex_disconnect()?)),
        // The owner's Plex friends: read the list again, or turn one on or off.
        ("POST", "/api/plex/friends") => {
            control_body(body, &[], true)?;
            Ok((200, engine.refresh_plex_friends()?))
        }
        ("POST", path) if path.starts_with("/api/plex/friends/") => {
            let id = &path["/api/plex/friends/".len()..];
            if crate::requesters::plex_user(id).is_none() {
                return Ok((404, error("Unknown Plex friend")));
            }
            let value = control_body(body, &["enabled"], false)?;
            let enabled = value
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("enabled must be true or false")?;
            Ok((200, engine.plex_friend(id, enabled)?))
        }
        ("GET", "/api/secrets") => Ok((200, engine.secrets()?)),
        ("POST", "/api/secrets") => {
            if body.len() > 16_384 {
                return Err("Secret update exceeds size limit".into());
            }
            let text = std::str::from_utf8(body).map_err(|_| "Invalid secret encoding")?;
            Ok((200, engine.update_secret(&json::parse(text)?)?))
        }
        ("POST", "/api/vpn/control") => {
            if body.len() > 32_768 {
                return Err("VPN control exceeds size limit".into());
            }
            let text = std::str::from_utf8(body).map_err(|_| "Invalid VPN control encoding")?;
            let value = json::parse(text).map_err(|_| "Invalid VPN control JSON")?;
            Ok((202, engine.vpn_control(&value)?))
        }
        ("GET", "/api/indexers") => Ok((200, engine.indexers()?)),
        ("GET", "/api/feeds") => Ok((200, engine.feeds()?)),
        ("GET", "/api/feeds/retained") => Ok((200, engine.feeds_retained("")?)),
        ("GET", "/api/cross-seed/discovery") => Ok((200, engine.cross_seed_status()?)),
        ("POST", "/api/cross-seed/discovery/run") => {
            let value = control_body(body, &["dry_run", "force", "indexer", "transfer"], true)?;
            let run = crate::indexers::cross_seed::Run::from_json(&value)?;
            Ok((200, engine.cross_seed_discover(&run)?))
        }
        ("GET", "/api/requesters") => Ok((200, engine.requesters()?)),
        ("GET", "/api/irc") => Ok((200, engine.irc_sources()?)),
        ("POST", "/api/requesters/sync") => {
            control_body(body, &[], true)?;
            Ok((200, engine.sync_requesters()?))
        }
        ("POST", "/api/series") => {
            let value = control_body(
                body,
                &[
                    "request",
                    "include_specials",
                    "future_only",
                    "enabled",
                    "profile",
                ],
                false,
            )?;
            let request = Request::from_json(value.get("request").ok_or("request is required")?)?;
            let include_specials = optional_boolean(&value, "include_specials")?.unwrap_or(false);
            let future_only = optional_boolean(&value, "future_only")?.unwrap_or(false);
            let enabled = optional_boolean(&value, "enabled")?.unwrap_or(true);
            // The quality profile chosen when following, kept before any search.
            if let Some(profile) = chosen_profile(&value)? {
                engine.bind_title_profile(&request, profile)?;
            }
            Ok((
                201,
                engine.track_series_with_policy(
                    &request,
                    include_specials,
                    future_only,
                    enabled,
                )?,
            ))
        }
        ("POST", "/api/upgrades") => {
            let value = control_body(body, &["apply"], true)?;
            let apply = match value.get("apply") {
                None => false,
                Some(value) => value.as_bool().ok_or("apply must be a boolean")?,
            };
            Ok((200, engine.check_upgrades(apply)?))
        }
        ("POST", "/api/library/adopt") => {
            let value = control_body(body, &["entries", "apply"], false)?;
            let apply = optional_boolean(&value, "apply")?.unwrap_or(false);
            let entries = crate::library::Adoption::list(value.get("entries"))?;
            Ok((200, engine.adopt(&entries, apply)?))
        }
        ("GET", path)
            if path == "/api/library/check" || path.starts_with("/api/library/check?") =>
        {
            let query = path.split_once('?').map_or("", |(_, query)| query);
            Ok((200, engine.library_check(query)?))
        }
        ("POST", "/api/library/check/control") => {
            let value = control_body(
                body,
                &[
                    "action", "kind", "tmdb_id", "season", "title", "year", "titles",
                ],
                false,
            )?;
            Ok((200, engine.library_check_control(&value)?))
        }
        ("GET", path)
            if path == "/api/library/titles" || path.starts_with("/api/library/titles?") =>
        {
            let query = path.split_once('?').map_or("", |(_, query)| query);
            let query = crate::library::TitleQuery::parse(query)?;
            Ok((200, engine.library_titles(&query)?))
        }
        ("GET", path) if path.starts_with("/api/library/titles/") => {
            let (route, query) = path.split_once('?').unwrap_or((path, ""));
            let title = &route["/api/library/titles/".len()..];
            let found = match title.split_once('/') {
                Some((kind, id)) => engine.library_title(kind, id, query)?,
                None => None,
            };
            Ok(match found {
                Some(value) => (200, value),
                None => (404, error("Unknown library title")),
            })
        }
        ("GET", path)
            if path == "/api/library/replace" || path.starts_with("/api/library/replace?") =>
        {
            let query = path.split_once('?').map_or("", |(_, query)| query);
            Ok((200, engine.replacements(query)?))
        }
        ("POST", "/api/library/replace/control") => {
            let value = control_body(body, &["action", "items", "ids"], false)?;
            Ok((200, engine.replacement_control(&value)?))
        }
        ("POST", path) if path == "/api/search" || path.starts_with("/api/search?") => {
            let page = integrations::SearchPage::parse(
                path.split_once('?').map_or("", |(_, query)| query),
            )?;
            let mut value = json::parse(
                std::str::from_utf8(body).map_err(|_| "Request body is not valid UTF-8")?,
            )?;
            // A profile being edited can be tried on real results before it is saved.
            let draft = match take(&mut value, "profile") {
                None | Some(Value::Null) => None,
                Some(profile) => Some(crate::selection::Profile::from_json(&profile)?),
            };
            let request = Request::from_json(&value)?;
            Ok((
                200,
                engine.search_preview_with(&request, &page, draft.as_ref())?,
            ))
        }
        ("GET", path) if path.starts_with("/api/catalog/poster?") => {
            let query = path.split_once('?').map_or("", |(_, query)| query);
            let poster = query
                .strip_prefix("path=")
                .filter(|value| !value.contains('&'))
                .ok_or("Catalog: the poster query is path=/NAME.jpg")?;
            let poster =
                crate::torrent::url_decode(poster).map_err(|_| "Catalog: invalid poster path")?;
            Ok((
                200,
                integrations::catalog_poster(&engine.config(), &poster)?,
            ))
        }
        ("GET", path) if path == "/api/catalog" || path.starts_with("/api/catalog?") => {
            let catalog = CatalogQuery::parse(path.split_once('?').map_or("", |(_, query)| query))?;
            let found = match catalog.tmdb_id {
                Some(id) => integrations::catalog_title(&engine.config(), &catalog.kind, id)?,
                None => integrations::catalog_search(
                    &engine.config(),
                    &catalog.kind,
                    &catalog.text,
                    catalog.year,
                )?,
            };
            Ok((200, found))
        }
        ("POST", "/api/grab") => {
            let value = control_body(body, &["request", "candidate_id"], false)?;
            let request = Request::from_json(value.get("request").ok_or("request is required")?)?;
            let candidate = value
                .get("candidate_id")
                .and_then(Value::as_str)
                .ok_or("candidate_id must be a string")?;
            Ok((201, public_job(&engine.grab(&request, candidate)?)))
        }
        ("POST", "/api/torrents") => {
            let value = control_body(body, &["source", "torrent"], false)?;
            let torrent = crate::manual::ManualTorrent::from_json(&value)?;
            Ok((201, engine.add_torrent(&torrent)?))
        }
        ("GET", "/api/profiles") => Ok((200, engine.config().selection.to_json())),
        ("GET", path)
            if path == "/api/title-profiles" || path.starts_with("/api/title-profiles?") =>
        {
            let (after, limit) =
                crate::profiles::page(path.split_once('?').map_or("", |(_, query)| query))?;
            Ok((200, engine.title_profiles(after.as_ref(), limit)?))
        }
        ("POST", "/api/title-profiles/control") => {
            let v = control_body(
                body,
                &[
                    "action", "kind", "tmdb_id", "titles", "profile", "import", "apply", "plan_id",
                ],
                false,
            )?;
            Ok((
                200,
                engine.title_profile_control(&crate::profiles::ControlRequest::from_json(&v)?)?,
            ))
        }
        ("GET", path) if path == "/api/exclusions" || path.starts_with("/api/exclusions?") => {
            let query = path.split_once('?').map_or("", |(_, query)| query);
            let query = crate::exclusions::PageQuery::parse(query)?;
            Ok((200, engine.exclusions(&query)?))
        }
        ("POST", "/api/exclusions/control") => {
            let v = control_body(body, &["action", "items"], false)?;
            let control = crate::exclusions::ControlRequest::from_json(&v)?;
            Ok((200, engine.exclusion_control(&control)?))
        }
        ("POST", "/api/jobs") => {
            let mut v = json::parse(
                std::str::from_utf8(body).map_err(|_| "Request body is not valid UTF-8")?,
            )?;
            let profile = take(&mut v, "profile");
            let request = Request::from_json(&v)?;
            // An excluded title is refused before anything is kept for it.
            engine.refuse_excluded(&request)?;
            // The quality profile chosen when adding, kept before the first search.
            if let Some(profile) = profile {
                let profile = profile.as_str().ok_or("profile must be a profile name")?;
                engine.bind_title_profile(&request, profile)?;
            }
            Ok((
                201,
                Value::Array(engine.submit(request)?.iter().map(public_job).collect()),
            ))
        }
        ("POST", "/api/sync") => {
            let mut v = Value::object();
            v.insert("submitted", Value::Number(engine.sync()? as f64));
            Ok((200, v))
        }
        ("POST", "/api/shutdown") => {
            if !body.is_empty() {
                let expected = json::parse(
                    std::str::from_utf8(body).map_err(|_| "Invalid shutdown request")?,
                )?;
                if expected.get("expected_pid").is_some()
                    && expected.get("expected_pid").and_then(Value::as_u64)
                        != Some(u64::from(std::process::id()))
                {
                    return Err("Shutdown refused: process identity changed".into());
                }
            }
            engine.stopped.store(true, Ordering::Release);
            let mut v = Value::object();
            v.insert("status", "stopping");
            Ok((200, v))
        }
        _ => {
            if let Some(tail) = path.strip_prefix("/api/irc/") {
                let (tail, query) = tail.split_once('?').unwrap_or((tail, ""));
                if method == "GET" && tail == "announcements" {
                    let (after, limit) = crate::irc::cursor_page(query)?;
                    return Ok((200, engine.irc_announcements(after.as_deref(), limit)?));
                }
                if method == "POST" && tail == "preview" && query.is_empty() {
                    if body.len() > 8192 {
                        return Err("IRC: preview body exceeds 8 KiB".into());
                    }
                    let value = control_body(body, &["source_id", "announcement", "text"], false)?;
                    let source = value
                        .get("source_id")
                        .and_then(Value::as_str)
                        .ok_or("IRC: source ID is required")?;
                    let report = match (value.get("announcement"), value.get("text")) {
                        (Some(a), None) => engine.irc_preview(source, a)?,
                        (None, Some(t)) => engine.irc_preview_text(
                            source,
                            t.as_str().ok_or("IRC: text must be a string")?,
                        )?,
                        _ => return Err("IRC: specify exactly one announcement or text".into()),
                    };
                    return Ok((200, report));
                }
                if let Some(tail) = tail.strip_prefix("announcements/") {
                    let parts: Vec<_> = tail.split('/').collect();
                    if !crate::irc::valid_announcement_id(parts[0]) {
                        return Ok((404, error("Unknown IRC announcement")));
                    }
                    if method == "GET" && parts.len() == 1 && query.is_empty() {
                        return Ok((200, engine.irc_announcement(parts[0])?));
                    }
                    if method == "POST"
                        && parts.len() == 2
                        && parts[1] == "control"
                        && query.is_empty()
                    {
                        let value = control_body(body, &["action", "apply", "plan_id"], false)?;
                        return Ok((
                            200,
                            engine.irc_control(
                                parts[0],
                                &crate::irc::ControlRequest::from_json(&value)?,
                            )?,
                        ));
                    }
                }
                return Ok((404, error("Unknown IRC route")));
            }
            if let Some(tail) = path.strip_prefix("/api/indexers/") {
                if let Some(id) = tail.strip_suffix("/control")
                    && crate::requesters::valid_id(id)
                    && method == "POST"
                {
                    let v = control_body(body, &["action", "apply", "plan_id"], false)?;
                    return Ok((
                        200,
                        engine.indexer_control(
                            id,
                            &crate::indexers::ControlRequest::from_json(&v)?,
                        )?,
                    ));
                }
                return Ok((404, error("Unknown indexer route")));
            }
            if let Some(tail) = path.strip_prefix("/api/requesters/") {
                let (tail, query) = tail.split_once('?').unwrap_or((tail, ""));
                let parts: Vec<_> = tail.split('/').collect();
                if !crate::requesters::valid_id(parts[0]) {
                    return Ok((404, error("Unknown requester account")));
                }
                if method == "GET" && parts.len() == 1 {
                    let (after, limit) = crate::requesters::cursor_page(query)?;
                    return Ok((200, engine.requester(parts[0], after.as_deref(), limit)?));
                }
                if method == "POST" && parts.len() == 2 && parts[1] == "control" && query.is_empty()
                {
                    let v = control_body(
                        body,
                        &["action", "policy", "demand_id", "apply", "plan_id"],
                        false,
                    )?;
                    return Ok((
                        200,
                        engine.requester_control(
                            parts[0],
                            &crate::requesters::ControlRequest::from_json(&v)?,
                        )?,
                    ));
                }
                return Ok((404, error("Unknown requester route")));
            }
            if method == "GET" && path.starts_with("/api/feeds/retained?") {
                return Ok((
                    200,
                    engine.feeds_retained(path.split_once('?').map_or("", |(_, query)| query))?,
                ));
            }
            if method == "GET" && (path == "/api/activity" || path.starts_with("/api/activity?")) {
                let query = path.split_once('?').map_or("", |(_, query)| query);
                let query = crate::activity::Query::parse(query)?;
                return Ok((200, engine.activity(&query)?));
            }
            if method == "GET" && (path == "/api/upcoming" || path.starts_with("/api/upcoming?")) {
                let query = path.split_once('?').map_or("", |(_, query)| query);
                let window = crate::activity::Upcoming::parse(query)?;
                return Ok((200, engine.upcoming(&window)?));
            }
            if method == "GET" && path.starts_with("/api/activity/timeline?") {
                let query = path.split_once('?').map_or("", |(_, query)| query);
                let subject = crate::activity::Subject::parse(query)?;
                return Ok((200, engine.activity_timeline(&subject)?));
            }
            for (route, library) in [("/api/jobs", false), ("/api/library", true)] {
                if method == "GET" && (path == route || path.starts_with(&format!("{route}?"))) {
                    let query = crate::store::JobQuery::parse(
                        path.split_once('?').map_or("", |(_, query)| query),
                    )?;
                    return Ok((
                        200,
                        if library {
                            engine.library_query(&query)?
                        } else {
                            engine.jobs_query(&query)?
                        },
                    ));
                }
            }
            if method == "GET" && (path == "/api/transfers" || path.starts_with("/api/transfers?"))
            {
                let query = crate::engine::TransferPageQuery::parse(
                    path.split_once('?').map_or("", |(_, query)| query),
                )?;
                return Ok((
                    200,
                    engine.transfers_page(query.after.as_deref(), query.limit)?,
                ));
            }
            if method == "GET" && (path == "/api/series" || path.starts_with("/api/series?")) {
                let query = crate::series::SeriesPageQuery::parse(
                    path.split_once('?').map_or("", |(_, query)| query),
                )?;
                return Ok((
                    200,
                    engine.series_page(query.after.as_deref(), query.limit)?,
                ));
            }
            if method == "GET" && (path == "/api/calendar" || path.starts_with("/api/calendar?")) {
                let query = crate::series::CalendarQuery::parse(
                    path.split_once('?').map_or("", |(_, query)| query),
                )?;
                return Ok((200, engine.episode_calendar(&query)?));
            }
            if method == "GET"
                && (path == "/api/calendar/days" || path.starts_with("/api/calendar/days?"))
            {
                let query = path.split_once('?').map_or("", |(_, query)| query);
                let window = crate::calendar::Window::parse(query)?;
                return Ok((200, engine.release_calendar(&window)?));
            }
            if let Some(tail) = path.strip_prefix("/api/series/") {
                let parts: Vec<_> = tail.split('/').collect();
                if parts[0].len() != 32 || !parts[0].bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Ok((404, error("Unknown monitored series")));
                }
                let id = parts[0].to_ascii_lowercase();
                if parts.len() == 1 && method == "GET" {
                    return Ok((200, engine.series_record(&id)?));
                }
                if parts.len() != 2 || method != "POST" {
                    return Ok((404, error("Unknown series route")));
                }
                let result = match parts[1] {
                    "numbering" => {
                        let value = control_body(body, &["changes", "apply", "plan_id"], false)?;
                        let query = crate::series::NumberingRequest::from_json(&value)?;
                        engine.series_numbering(&id, &query)?
                    }
                    "pack-search" => {
                        let value = control_body(
                            body,
                            &["season", "apply", "scope_id", "candidate_id"],
                            false,
                        )?;
                        let query = crate::pack::AutoPackRequest::from_json(&value)?;
                        engine.search_packs(&id, &query)?
                    }
                    "pack-upgrade" => {
                        let value = control_body(body, &["season", "apply"], false)?;
                        let season = value
                            .get("season")
                            .and_then(Value::as_u64)
                            .and_then(|number| u32::try_from(number).ok())
                            .ok_or("season must be a nonnegative integer")?;
                        let apply = optional_boolean(&value, "apply")?.unwrap_or(false);
                        engine.season_pack_upgrade(&id, season, apply)?
                    }
                    "packs" => {
                        let value = control_body(body, &["source_url", "episodes"], false)?;
                        let pack = crate::pack::PackSubmission::from_json(&value)?;
                        engine.submit_pack(&id, &pack)?
                    }
                    "shared-file" => {
                        let value = control_body(
                            body,
                            &[
                                "source_url",
                                "file_path",
                                "season",
                                "episodes",
                                "apply",
                                "plan_id",
                            ],
                            false,
                        )?;
                        let query = crate::pack::SharedFileRequest::from_json(&value)?;
                        engine.shared_file(&id, &query)?
                    }
                    "refresh" => {
                        control_body(body, &[], true)?;
                        engine.refresh_series(&id)?
                    }
                    "search" | "grab" => {
                        let value = control_body(
                            body,
                            &["season", "episode", "candidate_id", "after", "limit"],
                            false,
                        )?;
                        let number = |key| {
                            value
                                .get(key)
                                .and_then(Value::as_u64)
                                .and_then(|number| u32::try_from(number).ok())
                                .ok_or_else(|| format!("{key} must be a nonnegative integer"))
                        };
                        let request = engine.series_episode_request(
                            &id,
                            number("season")?,
                            number("episode")?,
                        )?;
                        if parts[1] == "grab" {
                            let candidate = value
                                .get("candidate_id")
                                .and_then(Value::as_str)
                                .ok_or("candidate_id must be a string")?;
                            public_job(&engine.grab(&request, candidate)?)
                        } else {
                            let mut page = Vec::new();
                            if let Some(after) = value.get("after") {
                                page.push(format!(
                                    "after={}",
                                    after.as_str().ok_or("after must be a string")?
                                ));
                            }
                            if let Some(limit) = value.get("limit") {
                                page.push(format!(
                                    "limit={}",
                                    limit.as_u64().ok_or("limit must be an integer")?
                                ));
                            }
                            let page = integrations::SearchPage::parse(&page.join("&"))?;
                            let mut report = engine.search_preview(&request, &page)?;
                            report.insert("request", request.to_json());
                            report
                        }
                    }
                    "monitor" => {
                        let value = control_body(
                            body,
                            &["enabled", "include_specials", "start_date"],
                            false,
                        )?;
                        if value.as_object().is_none_or(|fields| fields.is_empty()) {
                            return Err("Specify at least one series setting".into());
                        }
                        let monitored = optional_boolean(&value, "enabled")?;
                        let specials = optional_boolean(&value, "include_specials")?;
                        let start = match value.get("start_date") {
                            None => None,
                            Some(Value::Null) => Some(None),
                            Some(Value::String(text)) => Some(Some(text.clone())),
                            _ => return Err("start_date must be a date or null".into()),
                        };
                        engine.configure_series(&id, monitored, specials, start)?
                    }
                    "episodes" => {
                        let value = control_body(body, &["season", "episode", "enabled"], false)?;
                        let number = |key| {
                            value
                                .get(key)
                                .and_then(Value::as_u64)
                                .and_then(|number| u32::try_from(number).ok())
                                .ok_or_else(|| format!("{key} must be a nonnegative integer"))
                        };
                        let enabled =
                            optional_boolean(&value, "enabled")?.ok_or("enabled is required")?;
                        engine.monitor_series_episode(
                            &id,
                            number("season")?,
                            number("episode")?,
                            enabled,
                        )?
                    }
                    _ => return Ok((404, error("Unknown series operation"))),
                };
                return Ok((200, result));
            }
            if method == "POST" && path == "/api/transfers" {
                let value = control_body(body, &["torrent", "folder", "paused"], false)?;
                let torrent = value
                    .get("torrent")
                    .and_then(Value::as_str)
                    .ok_or("torrent must be a Base64 .torrent file")?;
                let metadata = crate::manual::decode_torrent(
                    torrent,
                    crate::torrent::MAX_TORRENT_BYTES,
                    "The .torrent file is empty or larger than 8 MiB",
                )?;
                let folder = match value.get("folder") {
                    None => "",
                    Some(folder) => folder.as_str().ok_or("folder must be a string")?,
                };
                let paused = optional_boolean(&value, "paused")?.unwrap_or(false);
                return Ok((200, engine.add_transfer(&metadata, folder, paused)?));
            }
            if method == "GET"
                && (path == "/api/transfers/rows" || path.starts_with("/api/transfers/rows?"))
            {
                let query = crate::torrent::rows::RowQuery::parse(
                    path.split_once('?').map_or("", |(_, query)| query),
                )?;
                return Ok((200, engine.transfer_rows(&query)?));
            }
            if method == "POST" && path == "/api/transfers/control" {
                let value = control_body(body, &["action", "ids", "delete_files"], false)?;
                let action = value
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or("action must be pause, resume, recheck or remove")?;
                let delete_files = optional_boolean(&value, "delete_files")?.unwrap_or(false);
                let ids = value
                    .get("ids")
                    .and_then(Value::as_array)
                    .ok_or("ids must be a list of transfer identities")?;
                if ids.len() > MAX_CONTROLLED {
                    return Err(format!("ids holds at most {MAX_CONTROLLED} transfers"));
                }
                let ids = ids
                    .iter()
                    .map(|id| {
                        id.as_str()
                            .filter(|id| {
                                [40, 64].contains(&id.len())
                                    && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                            })
                            .map(str::to_ascii_lowercase)
                            .ok_or("ids must be a list of transfer identities")
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                return Ok((200, engine.control_transfers(action, &ids, delete_files)?));
            }
            if let Some(tail) = path.strip_prefix("/api/transfers/") {
                let (tail, query) = tail.split_once('?').unwrap_or((tail, ""));
                let parts: Vec<_> = tail.split('/').collect();
                let id = parts[0];
                if ![40, 64].contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Ok((404, error("Unknown native transfer")));
                }
                let id = id.to_ascii_lowercase();
                if parts.len() == 1 && method == "GET" {
                    let query = crate::store::PageQuery::parse(query)?;
                    return Ok((
                        200,
                        engine.transfer_page(&id, query.after.as_deref(), query.limit)?,
                    ));
                }
                if parts.len() != 2 || method != "POST" || !query.is_empty() {
                    return Ok((404, error("Unknown transfer route")));
                }
                let snapshot = match parts[1] {
                    "remove" => {
                        let value = control_body(body, &["delete_files"], true)?;
                        let delete_files =
                            optional_boolean(&value, "delete_files")?.unwrap_or(false);
                        engine.remove_transfer(&id, delete_files)?
                    }
                    "cross-seed" => {
                        let value = control_body(body, &["metadata_hex", "mapping"], false)?;
                        engine.cross_seed(
                            &id,
                            &crate::torrent::CrossSeedRequest::from_json(&value)?,
                        )?
                    }
                    "pause" | "resume" => {
                        control_body(body, &[], true)?;
                        if parts[1] == "pause" {
                            engine.pause_transfer(&id)?
                        } else {
                            engine.resume_transfer(&id)?
                        }
                    }
                    "recheck" => {
                        control_body(body, &[], true)?;
                        engine.recheck_transfer(&id)?
                    }
                    "priority" => {
                        let value = control_body(body, &["priority"], false)?;
                        let priority = value
                            .get("priority")
                            .and_then(Value::as_i64)
                            .and_then(|number| i32::try_from(number).ok())
                            .ok_or("priority must be an integer between -1000 and 1000")?;
                        engine.set_transfer_priority(&id, priority)?
                    }
                    "files" => {
                        let value = control_body(body, &["index", "priority"], false)?;
                        let index = value
                            .get("index")
                            .and_then(Value::as_u64)
                            .and_then(|number| usize::try_from(number).ok())
                            .ok_or("index must be a nonnegative file index")?;
                        let priority = match value.get("priority").and_then(Value::as_str) {
                            Some("low") => crate::torrent::FilePriority::Low,
                            Some("normal") => crate::torrent::FilePriority::Normal,
                            Some("high") => crate::torrent::FilePriority::High,
                            _ => return Err("File priority must be low, normal or high".into()),
                        };
                        engine.set_file_priority(&id, index, priority)?
                    }
                    "selection" => {
                        let value = control_body(body, &["all", "indices"], false)?;
                        let update = crate::torrent::SelectionUpdate::from_json(&value)?;
                        engine.select_transfer_files(&id, &update)?
                    }
                    "policy" => {
                        let value = control_body(body, &["policy"], false)?;
                        let policy = match value.get("policy").ok_or("policy is required")? {
                            Value::Null => None,
                            policy => Some(crate::torrent::TransferPolicy::from_json(policy)?),
                        };
                        engine.set_transfer_policy(&id, policy)?
                    }
                    _ => return Ok((404, error("Unknown transfer route"))),
                };
                return Ok((200, snapshot));
            }
            if method == "GET" && path == "/api/library/earlier" {
                return Ok((200, engine.earlier_versions()?));
            }
            if let Some(tail) = path.strip_prefix("/api/library/") {
                let parts: Vec<_> = tail.split('/').collect();
                if parts.len() != 2
                    || parts[0].len() != 32
                    || !parts[0].bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Ok((404, error("Unknown library route")));
                }
                if method == "GET" && parts[1] == "media" {
                    return Ok((200, engine.library_media(parts[0])?));
                }
                if method != "POST" {
                    return Ok((404, error("Unknown library route")));
                }
                if parts[1] == "upgrade" {
                    let value = control_body(body, &["candidate_id"], false)?;
                    let candidate = value
                        .get("candidate_id")
                        .and_then(Value::as_str)
                        .ok_or("candidate_id must be a string")?;
                    return Ok((201, public_job(&engine.upgrade_to(parts[0], candidate)?)));
                }
                if parts[1] == "delete-earlier" {
                    control_body(body, &[], true)?;
                    return Ok((200, engine.delete_earlier_version(parts[0])?));
                }
                if parts[1] == "group" {
                    let value = control_body(
                        body,
                        &[
                            "action",
                            "release_title",
                            "source_url",
                            "file_path",
                            "apply",
                            "plan_id",
                        ],
                        false,
                    )?;
                    let query = crate::library::GroupRequest::from_json(&value)?;
                    return Ok((200, engine.library_group(parts[0], &query)?));
                }
                let job = match parts[1] {
                    "monitor" => {
                        let value = control_body(body, &["enabled"], false)?;
                        let enabled = value
                            .get("enabled")
                            .and_then(Value::as_bool)
                            .ok_or("enabled must be a boolean")?;
                        engine.set_monitored(parts[0], enabled)?
                    }
                    "baseline" => {
                        let value = control_body(body, &["release_title"], false)?;
                        let title = value
                            .get("release_title")
                            .and_then(Value::as_str)
                            .ok_or("release_title must be a string")?;
                        engine.set_baseline(parts[0], title)?
                    }
                    _ => return Ok((404, error("Unknown library route"))),
                };
                return Ok((200, public_job(&job)));
            }
            if let Some(tail) = path.strip_prefix("/api/jobs/") {
                let parts: Vec<_> = tail.split('/').collect();
                let id = parts[0];
                if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Ok((404, error("Unknown job")));
                }
                if parts.len() == 1 && method == "GET" {
                    return Ok(match lock(&engine.store)?.get(id)? {
                        Some(job) => (200, public_job(&job)),
                        None => (404, error("Unknown job")),
                    });
                }
                if parts.len() == 2 {
                    match (method, parts[1]) {
                        ("GET", "events") => {
                            return Ok((
                                200,
                                Value::Array(
                                    lock(&engine.store)?
                                        .events(id)?
                                        .iter()
                                        .map(|e| e.to_json())
                                        .collect(),
                                ),
                            ));
                        }
                        ("POST", "pack-mapping") => {
                            let value = control_body(body, &["file_path"], false)?;
                            let path = value
                                .get("file_path")
                                .and_then(Value::as_str)
                                .ok_or("file_path must be a string")?;
                            return Ok((200, engine.remap_pack(id, path.into())?));
                        }
                        ("POST", "cancel") => return Ok((200, public_job(&engine.cancel(id)?))),
                        ("POST", "retry") => return Ok((200, public_job(&engine.retry(id)?))),
                        _ => {}
                    }
                }
            }
            Ok((404, error("Unknown route")))
        }
    }
}

/// `kind=movie|series&query=TEXT&year=N` of a catalog search.
/// A catalog search (`query`, optional `year`) or one title (`tmdb_id`).
struct CatalogQuery {
    kind: String,
    text: String,
    year: u32,
    tmdb_id: Option<u64>,
}

impl CatalogQuery {
    fn parse(text: &str) -> Result<Self> {
        if text.len() > 2048 {
            return Err("Catalog query is too large".into());
        }
        let mut query = Self {
            kind: String::new(),
            text: String::new(),
            year: 0,
            tmdb_id: None,
        };
        let mut seen = std::collections::BTreeSet::new();
        for pair in text.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').ok_or("Invalid catalog query")?;
            if !seen.insert(name) {
                return Err("Duplicate catalog query field".into());
            }
            match name {
                "kind" => query.kind = value.to_owned(),
                "query" => {
                    query.text = crate::torrent::url_decode(value)
                        .map_err(|_| "Search text must be percent-encoded UTF-8")?;
                }
                "year" => {
                    query.year = value
                        .parse()
                        .ok()
                        .filter(|year| (1888..=2100).contains(year))
                        .ok_or("year must be between 1888 and 2100")?;
                }
                "tmdb_id" => {
                    query.tmdb_id = Some(
                        value
                            .parse()
                            .ok()
                            .filter(|id| (1..=9_007_199_254_740_991).contains(id))
                            .ok_or("tmdb_id must be a positive TMDB identity")?,
                    );
                }
                _ => return Err("Unknown catalog query field".into()),
            }
        }
        if query.tmdb_id.is_some() && (seen.contains("query") || seen.contains("year")) {
            return Err("Catalog: ask for a tmdb_id or a search, not both".into());
        }
        Ok(query)
    }
}

/// Takes one field out of a JSON object, so the rest can be read strictly.
fn take(value: &mut Value, key: &str) -> Option<Value> {
    match value {
        Value::Object(map) => map.remove(key),
        _ => None,
    }
}
/// The quality profile named when a title is added, if any.
fn chosen_profile(value: &Value) -> Result<Option<&str>> {
    match value.get("profile") {
        None | Some(Value::Null) => Ok(None),
        Some(profile) => profile
            .as_str()
            .map(Some)
            .ok_or_else(|| "profile must be a profile name".into()),
    }
}
fn optional_boolean(value: &Value, key: &str) -> Result<Option<bool>> {
    value
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| format!("{key} must be a boolean"))
        })
        .transpose()
}

fn control_body(body: &[u8], allowed: &[&str], allow_empty: bool) -> Result<Value> {
    let value = if allow_empty && body.is_empty() {
        Value::object()
    } else {
        json::parse(std::str::from_utf8(body).map_err(|_| "Request body is not valid UTF-8")?)?
    };
    let fields = value
        .as_object()
        .ok_or("Request body must be a JSON object")?;
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("Unexpected request field".into());
    }
    Ok(value)
}
fn respond_asset(stream: &mut TcpStream, asset: ui::Asset) -> Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: {}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {}\r\n\r\n",
        asset.content_type,
        asset.body.len(),
        asset.cache_control,
        ui::CSP
    );
    let deadline = Instant::now() + RESPONSE_DEADLINE;
    write_within(stream, head.as_bytes(), deadline)
        .and_then(|()| write_within(stream, asset.body, deadline))
        .map_err(|e| format!("Cannot write the response: {e}"))
}
/// Verifies the WebSocket handshake (same origin, subprotocol, slot) and
/// serves the socket until it closes.
fn upgrade(
    stream: &mut TcpStream,
    engine: &Arc<Engine>,
    headers: &BTreeMap<String, String>,
    admitted: &dyn Fn() -> bool,
) -> Result<()> {
    let header = |name: &str| headers.get(name).map(String::as_str).unwrap_or("");
    let is_upgrade = header("upgrade").eq_ignore_ascii_case("websocket")
        && header("connection")
            .split(',')
            .any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
        && header("sec-websocket-version") == "13"
        && ws::valid_key(header("sec-websocket-key"));
    if !is_upgrade {
        return respond(stream, 400, error("A WebSocket upgrade is required"));
    }
    if !ws::same_origin(header("origin"), header("host")) {
        return respond(stream, 403, error("Cross-origin sockets are refused"));
    }
    if !ws::offers_subprotocol(header("sec-websocket-protocol")) {
        return respond(stream, 400, error("The mynou.v1 subprotocol is required"));
    }
    let Some(_slot) = ws::Slot::take() else {
        return respond(stream, 503, error("Too many open sockets"));
    };
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: {}\r\nCache-Control: no-store\r\n\r\n",
        ws::accept_key(header("sec-websocket-key")),
        ws::SUBPROTOCOL
    );
    write_within(stream, head.as_bytes(), Instant::now() + RESPONSE_DEADLINE)?;
    ws::serve(stream, engine, route, admitted)
}
fn respond(stream: &mut TcpStream, status: u16, value: Value) -> Result<()> {
    respond_within(stream, status, value, RESPONSE_DEADLINE)
}
fn respond_with(stream: &mut TcpStream, status: u16, value: Value, extra: &str) -> Result<()> {
    write_response(
        stream,
        status,
        &json::stringify(&value),
        extra,
        RESPONSE_DEADLINE,
    )
}
fn respond_within(
    stream: &mut TcpStream,
    status: u16,
    value: Value,
    limit: Duration,
) -> Result<()> {
    let body = json::stringify(&value);
    respond_body_within(stream, status, &body, limit)
}
fn respond_body_within(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    limit: Duration,
) -> Result<()> {
    write_response(stream, status, body, "", limit)
}
fn write_response(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    extra: &str,
    limit: Duration,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'none'\r\n{extra}\r\n",
        body.len()
    );
    let deadline = Instant::now() + limit;
    write_within(stream, head.as_bytes(), deadline)
        .and_then(|()| write_within(stream, body.as_bytes(), deadline))
        .map_err(|e| format!("Cannot write the response: {e}"))
}
/// Writes `data` in bounded steps and fails once `deadline` passes, so a client
/// that reads slowly or not at all cannot hold the connection past it.
pub(crate) fn write_within(stream: &mut TcpStream, data: &[u8], deadline: Instant) -> Result<()> {
    let mut offset = 0;
    while offset < data.len() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or("the response write deadline passed")?;
        stream
            .set_write_timeout(Some(remaining.min(WRITE_STEP)))
            .map_err(|e| e.to_string())?;
        let end = data.len().min(offset + WRITE_CHUNK);
        match stream.write(&data[offset..end]) {
            Ok(0) => return Err("the connection stopped accepting data".into()),
            Ok(n) => offset += n,
            Err(e) => match e.kind() {
                std::io::ErrorKind::Interrupted => {}
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                    if Instant::now() >= deadline {
                        return Err("the response write deadline passed".into());
                    }
                }
                _ => return Err(e.to_string()),
            },
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn catalog_queries_decode_text_and_bound_every_field() {
        let query =
            CatalogQuery::parse("kind=series&query=La%20Casa+de%20Papel&year=2017").unwrap();
        assert_eq!(
            (query.kind.as_str(), query.text.as_str(), query.year),
            ("series", "La Casa de Papel", 2017)
        );
        assert_eq!(CatalogQuery::parse("kind=movie&query=Up").unwrap().year, 0);
        assert_eq!(
            CatalogQuery::parse("kind=movie&tmdb_id=603")
                .unwrap()
                .tmdb_id,
            Some(603)
        );
        for bad in [
            "kind=movie&tmdb_id=0",
            "kind=movie&tmdb_id=9007199254740992",
            "kind=movie&tmdb_id=603&query=Matrix",
            "kind=movie&tmdb_id=603&year=1999",
            "kind=movie&kind=series",
            "kind=movie&query=%E2",
            "kind=movie&year=1700",
            "kind=movie&year=x",
            "kind=movie&page=2",
            "kind",
        ] {
            assert!(CatalogQuery::parse(bad).is_err(), "{bad}");
        }
        assert!(CatalogQuery::parse(&"a".repeat(2049)).is_err());
    }
    fn parse(raw: &[u8]) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bytes = raw.to_vec();
        let writer = thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            c.write_all(&bytes).unwrap();
        });
        let (mut c, _) = listener.accept().unwrap();
        let result = read_request(&mut c).map(|_| ());
        writer.join().unwrap();
        result
    }
    #[test]
    fn reject_smuggling() {
        for raw in [
            b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nContent-Length: 1\r\n\r\n"
                .as_slice(),
            b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\n\r\nx",
        ] {
            assert!(parse(raw).is_err());
        }
        assert!(parse(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").is_ok());
    }
    #[test]
    fn fragmented_request_on_an_inherited_nonblocking_stream_is_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let writer = thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            for part in [
                "POST / HTTP/1.1\r\nHost: x\r\n",
                "Content-Length: 2\r\n\r\n",
                "{}",
            ] {
                thread::sleep(Duration::from_millis(50));
                c.write_all(part.as_bytes()).unwrap();
            }
        });
        let (mut c, _) = listener.accept().unwrap();
        // Reproduce macOS: the accepted socket keeps the listener's O_NONBLOCK.
        c.set_nonblocking(true).unwrap();
        let request = read_request(&mut c).unwrap();
        writer.join().unwrap();
        assert_eq!(request.body, b"{}");
    }
    fn loopback() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        crate::net::blocking(&server).unwrap();
        (server, client)
    }
    fn large_value() -> Value {
        let mut value = Value::object();
        value.insert("data", "a".repeat(32 * 1024 * 1024));
        value
    }
    #[test]
    fn a_client_that_stops_reading_a_large_response_is_dropped_at_the_deadline() {
        let (mut server, client) = loopback();
        // The limit starts after JSON encoding in production too. Measure
        // socket writes, independently of encoding CPU contention on CI.
        let body = json::stringify(&large_value());
        let started = Instant::now();
        let result = respond_body_within(&mut server, 200, &body, Duration::from_millis(400));
        let elapsed = started.elapsed();
        drop(client);
        assert!(result.is_err());
        assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    }
    #[test]
    fn a_client_that_reads_a_few_bytes_at_a_time_is_dropped_at_the_deadline() {
        let (mut server, mut client) = loopback();
        let body = json::stringify(&large_value());
        let done = Arc::new(AtomicBool::new(false));
        let reading = done.clone();
        let reader = thread::spawn(move || {
            let mut byte = [0; 1];
            while !reading.load(Ordering::Acquire) && client.read(&mut byte).is_ok_and(|n| n > 0) {
                thread::sleep(Duration::from_millis(50));
            }
        });
        let started = Instant::now();
        let result = respond_body_within(&mut server, 200, &body, Duration::from_millis(400));
        let elapsed = started.elapsed();
        done.store(true, Ordering::Release);
        drop(server);
        reader.join().unwrap();
        assert!(result.is_err());
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    }
    #[test]
    fn a_normal_client_receives_a_complete_large_response() {
        let (mut server, mut client) = loopback();
        let reader = thread::spawn(move || {
            let mut received = Vec::new();
            client.read_to_end(&mut received).unwrap();
            received
        });
        respond(&mut server, 200, large_value()).unwrap();
        drop(server);
        let received = reader.join().unwrap();
        let text = String::from_utf8(received).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK"));
        assert!(head.contains(&format!("Content-Length: {}", body.len())));
        assert!(body.starts_with("{\"data\":\"aaaa"));
        assert!(body.ends_with("\"}"));
    }
    fn headers(host: &str, origin: Option<&str>) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::from([("host".to_owned(), host.to_owned())]);
        if let Some(origin) = origin {
            headers.insert("origin".to_owned(), origin.to_owned());
        }
        headers
    }
    fn gate(listener: &str, allowed: &[&str]) -> Gate {
        Gate {
            access: Arc::new(Access::default()),
            listener: listener.parse().unwrap(),
            allowed_hosts: allowed.iter().map(|name| name.to_string()).collect(),
            local_network_open: false,
        }
    }
    #[test]
    fn only_requests_addressed_to_this_listener_are_answered() {
        let loopback = gate("127.0.0.1:8787", &[]);
        let lan = gate("192.0.2.10:80", &["mynou.example"]);
        for (host, origin) in [
            ("127.0.0.1:8787", None),
            ("localhost:8787", Some("http://localhost:8787")),
            ("LOCALHOST", None),
            ("[::1]:8787", Some("http://[::1]:8787")),
        ] {
            assert!(loopback.addressed(&headers(host, origin)), "{host}");
            assert!(lan.addressed(&headers(host, origin)), "{host}");
        }
        for (host, origin) in [
            ("192.0.2.10", Some("http://192.0.2.10")),
            ("mynou.example", None),
        ] {
            assert!(!loopback.addressed(&headers(host, origin)), "{host}");
            assert!(lan.addressed(&headers(host, origin)), "{host}");
        }
        // A rebound name, another machine's address or a page of another site.
        for (host, origin) in [
            ("", None),
            ("evil.example:8787", None),
            ("127.0.0.1.evil.example", None),
            ("[::1]x", None),
            ("192.168.1.2:8787", None),
            ("127.0.0.1:8787", Some("http://evil.example")),
            ("127.0.0.1:8787", Some("null")),
            ("mynou.example", Some("http://evil.example")),
            ("192.0.2.10", Some("http://192.0.2.10:8080")),
        ] {
            assert!(
                !loopback.addressed(&headers(host, origin)),
                "{host} {origin:?}"
            );
            assert!(!lan.addressed(&headers(host, origin)), "{host} {origin:?}");
        }
    }
    /// One request to `connection`, as from this machine or another one.
    fn exchange(
        engine: &Arc<Engine>,
        gate: &Gate,
        local: bool,
        request: &str,
    ) -> (u16, String, Value) {
        let (mut server, mut client) = loopback();
        client.write_all(request.as_bytes()).unwrap();
        connection(&mut server, engine, gate, local).unwrap();
        drop(server);
        let mut text = String::new();
        client.read_to_string(&mut text).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (
            head[9..12].parse().unwrap(),
            head.to_owned(),
            json::parse(body).unwrap(),
        )
    }
    #[test]
    fn other_machines_sign_in_and_this_one_needs_not() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("mynou-access-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut value = crate::config::default_json();
        value.insert("listen", "127.0.0.1:0");
        let mut config = crate::config::from_json(&value, &root).unwrap();
        config.downloads_enabled = false;
        let engine = Engine::open(config).unwrap();
        // Listening on the network without a password is refused.
        value.insert("listen", "0.0.0.0:80");
        let mut body = Value::object();
        body.insert("settings", value.clone());
        let error = engine.update_settings(&body).err().unwrap();
        assert!(error.contains("without a password"), "{error}");

        let credentials = access::Credentials::with_iterations("correct horse battery", 2).unwrap();
        lock(&engine.store)
            .unwrap()
            .save_access(Some(&credentials))
            .unwrap();
        assert!(engine.update_settings(&body).is_ok());
        let mut gate = gate("192.0.2.10:80", &["mynou.example"]);
        gate.access = Arc::new(Access::new(Some(credentials)));
        let get = |path: &str, extra: &str, local: bool| {
            exchange(
                &engine,
                &gate,
                local,
                &format!("GET {path} HTTP/1.1\r\nHost: mynou.example\r\n{extra}\r\n"),
            )
        };
        let post = |path: &str, body: &str, extra: &str, local: bool| {
            exchange(
                &engine,
                &gate,
                local,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: mynou.example\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n{body}",
                    body.len()
                ),
            )
        };
        assert_eq!(get("/healthz", "", false).0, 200);
        assert_eq!(get("/api/status", "", false).0, 401);
        assert_eq!(get("/ws", "Upgrade: websocket\r\n", false).0, 401);
        assert_eq!(get("/api/status", "", true).0, 200);
        let (status, _, report) = get("/api/session", "", false);
        assert_eq!(status, 200);
        assert_eq!(
            json::stringify(&report),
            r#"{"password_set":true,"required":true,"signed_in":false}"#
        );

        assert_eq!(
            post(
                "/api/session",
                r#"{"password":"wrong password"}"#,
                "",
                false
            )
            .0,
            401
        );
        let (status, head, _) = post(
            "/api/session",
            r#"{"password":"correct horse battery"}"#,
            "",
            false,
        );
        assert_eq!(status, 200);
        let cookie = head
            .lines()
            .find_map(|line| line.strip_prefix("Set-Cookie: "))
            .unwrap();
        assert!(
            cookie.ends_with("; Path=/; Max-Age=2592000; HttpOnly; SameSite=Strict"),
            "{cookie}"
        );
        let session = format!("Cookie: {}\r\n", cookie.split(';').next().unwrap());
        assert_eq!(get("/api/status", &session, false).0, 200);
        // A rebound name or a page of another site, even with a session.
        let (status, _, _) = exchange(
            &engine,
            &gate,
            false,
            &format!("GET /api/status HTTP/1.1\r\nHost: evil.example\r\n{session}\r\n"),
        );
        assert_eq!(status, 403);
        // Opened to the local network, a computer there needs no sign-in
        // (these test connections come from 127.0.0.1).
        let open = Gate {
            local_network_open: true,
            ..gate.clone()
        };
        let request = "GET /api/status HTTP/1.1\r\nHost: mynou.example\r\n\r\n";
        assert_eq!(exchange(&engine, &open, false, request).0, 200);
        assert_eq!(
            exchange(
                &engine,
                &open,
                false,
                "GET /api/session HTTP/1.1\r\nHost: mynou.example\r\n\r\n"
            )
            .2
            .get("required"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            post(
                "/api/sync",
                "{}",
                &format!("{session}Origin: http://evil.example\r\n"),
                false
            )
            .0,
            403
        );
        // A forwarded request is neither this Mac nor the local network.
        let forwarded = "GET /api/status HTTP/1.1\r\nHost: mynou.example\r\nX-Forwarded-For: 203.0.113.9\r\n\r\n";
        assert_eq!(exchange(&engine, &open, true, forwarded).0, 401);
        assert_eq!(
            post(
                "/api/access",
                r#"{"password":null}"#,
                "Forwarded: for=203.0.113.9\r\n",
                true
            )
            .0,
            401
        );

        // Only this machine changes the password; reports never show it.
        let (status, _, report) = get("/api/access", &session, false);
        assert_eq!(status, 200);
        assert!(!json::stringify(&report).contains("pbkdf2"));
        assert_eq!(report.get("from_this_mac"), Some(&Value::Bool(false)));
        assert_eq!(
            post("/api/access", r#"{"password":null}"#, &session, false).0,
            403
        );
        // The saved settings listen on the network: the password stays.
        assert_eq!(post("/api/access", r#"{"password":null}"#, "", true).0, 409);
        value.insert("listen", "127.0.0.1:0");
        body.insert("settings", value);
        engine.update_settings(&body).unwrap();
        assert_eq!(post("/api/access", r#"{"password":null}"#, "", true).0, 200);
        assert!(lock(&engine.store).unwrap().access().unwrap().is_none());
        assert_eq!(get("/api/status", &session, false).0, 401);
        // Signing out ends the session on the server, not only the cookie.
        let credentials = access::Credentials::with_iterations("correct horse battery", 2).unwrap();
        gate.access.replace(Some(credentials));
        let (_, head, _) = post(
            "/api/session",
            r#"{"password":"correct horse battery"}"#,
            "",
            false,
        );
        let cookie = head
            .lines()
            .find_map(|line| line.strip_prefix("Set-Cookie: "))
            .unwrap();
        let session = format!("Cookie: {}\r\n", cookie.split(';').next().unwrap());
        assert_eq!(get("/api/status", &session, false).0, 200);
        let signed_out = exchange(
            &engine,
            &gate,
            false,
            &format!("DELETE /api/session HTTP/1.1\r\nHost: mynou.example\r\n{session}\r\n"),
        );
        assert_eq!(signed_out.0, 200);
        assert_eq!(get("/api/status", &session, false).0, 401);
        assert!(lock(&engine.store).unwrap().access().unwrap().is_some());
        engine.stopped.store(true, Ordering::Release);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn the_startup_listener_answers_health_and_refuses_other_routes() {
        let root = std::env::temp_dir().join(format!("mynou-startup-{}", std::process::id()));
        let mut value = crate::config::default_json();
        value.insert("listen", "127.0.0.1:0");
        let mut config = crate::config::from_json(&value, &root).unwrap();
        config.store_dir = root.join("store");
        let startup = Startup::bind(&config, Arc::new(Access::default())).unwrap();
        let address = startup.address().unwrap();
        let get = |path: &str, host: &str| {
            let mut stream = TcpStream::connect(address).unwrap();
            write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            let status: u16 = head[9..12].parse().unwrap();
            (status, json::parse(body).unwrap())
        };
        let (status, body) = get("/healthz", "localhost");
        assert_eq!(
            (status, body.get("status").and_then(Value::as_str)),
            (200, Some("starting"))
        );
        assert_eq!(get("/readyz", "localhost").0, 503);
        assert_eq!(get("/api/status", "evil.example").0, 403);
        let (status, body) = get("/api/status", "localhost");
        assert_eq!(
            (status, body.get("status").and_then(Value::as_str)),
            (200, Some("starting"))
        );
        let (status, body) = get("/api/jobs", "localhost");
        assert_eq!(status, 503);
        assert!(
            body.get("error")
                .and_then(Value::as_str)
                .unwrap()
                .contains("starting")
        );
        drop(startup);
        // Once stopped, the startup listener no longer answers.
        assert!(
            TcpStream::connect_timeout(&address, Duration::from_millis(200))
                .and_then(|mut stream| {
                    stream.set_read_timeout(Some(Duration::from_millis(300)))?;
                    write!(stream, "GET /healthz HTTP/1.1\r\n\r\n")?;
                    let mut byte = [0];
                    stream.read_exact(&mut byte)
                })
                .is_err()
        );
    }

    #[test]
    fn health_and_status_answer_while_mynou_stops() {
        let listener = listen("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let gate = Gate {
            access: Arc::new(Access::default()),
            listener: address,
            allowed_hosts: Vec::new(),
            local_network_open: false,
        };
        let holding = Holding::start(&listener, gate).unwrap();
        let get = |path: &str, host: &str| {
            let mut stream = TcpStream::connect(address).unwrap();
            write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            let status: u16 = head[9..12].parse().unwrap();
            (status, json::parse(body).unwrap())
        };
        let (status, body) = get("/healthz", "localhost");
        assert_eq!(
            (status, body.get("status").and_then(Value::as_str)),
            (503, Some("stopping"))
        );
        assert_eq!(get("/api/status", "evil.example").0, 403);
        let (status, body) = get("/api/status", "localhost");
        assert_eq!(
            (status, body.get("status").and_then(Value::as_str)),
            (200, Some("stopping"))
        );
        let report = body.get("stopping").unwrap();
        assert!(report.get("unfinished").is_some());
        assert!(body.get("storage_blocked").is_some());
        let (status, body) = get("/api/jobs", "localhost");
        assert_eq!(status, 503);
        let refusal = body.get("error").and_then(Value::as_str);
        assert_eq!(refusal, Some("Mynou is stopping"));
        // Closed, it stops answering; the full API takes the listener back.
        drop(holding);
        drop(listener);
        let refused = TcpStream::connect_timeout(&address, Duration::from_millis(200));
        assert!(refused.is_err());
    }
}
