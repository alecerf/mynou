//! HTTP/1.1 client with bounded parsing, explicit timeouts and authenticated TLS.
use crate::Result;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_HEADER: usize = 65_536;
const MAX_LINE: usize = 8_192;
/// The parts of a response a read failure names.
const HEAD: &str = "response head";
const CHUNKS: &str = "chunked body";
const PROXY: &str = "proxy response";
/// The most characters of an I/O error's own text a failure keeps: enough
/// for the TLS client's longest explanation.
const CAUSE_TEXT: usize = 200;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Url {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Url {
    pub fn origin(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{}://{}:{}", self.scheme, host, self.port)
    }

    pub fn as_string(&self) -> String {
        format!("{}{}", self.origin(), self.path)
    }
}

/// Puts a stream accepted from a non-blocking listener back into blocking mode.
///
/// On macOS an accepted socket keeps the listener's `O_NONBLOCK` flag. Reads
/// and writes rely on timeouts and deadlines, so they must block: otherwise they
/// fail with `WouldBlock`, or spin, before the peer's bytes arrive.
pub(crate) fn blocking(stream: &TcpStream) -> Result<()> {
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("Cannot configure an accepted connection: {e}"))
}

pub fn parse_url(input: &str) -> Result<Url> {
    if input.len() > MAX_LINE || input.chars().any(|c| c.is_control()) {
        return Err("URL is too long or contains control characters".into());
    }
    let (scheme, rest) = input
        .split_once("://")
        .ok_or("An absolute HTTP or HTTPS URL is required")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return Err("Unsupported URL scheme".into()),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err("Invalid URL authority; embedded credentials are forbidden".into());
    }
    let (host, port_text) = if let Some(ip) = authority.strip_prefix('[') {
        let close = ip.find(']').ok_or("Invalid IPv6 URL address")?;
        let host = &ip[..close];
        if !matches!(host.parse::<IpAddr>(), Ok(IpAddr::V6(_))) {
            return Err("Invalid IPv6 URL address".into());
        }
        let tail = &ip[close + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':').ok_or("Invalid URL port")?)
        };
        (host.to_owned(), port)
    } else {
        if authority.matches(':').count() > 1 {
            return Err("IPv6 URL addresses must be enclosed in brackets".into());
        }
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (authority.to_owned(), None),
        }
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || (host.parse::<IpAddr>().is_err()
            && !host.split('.').all(|part| {
                !part.is_empty()
                    && part.len() <= 63
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }))
    {
        return Err("Invalid URL hostname; ASCII or Punycode is required".into());
    }
    let port = match port_text {
        Some(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
            text.parse::<u16>().map_err(|_| "Invalid URL port")?
        }
        Some(_) => return Err("Invalid URL port".into()),
        None => default_port,
    };
    if port == 0 {
        return Err("URL port zero is forbidden".into());
    }
    let suffix = rest[end..].split('#').next().unwrap_or_default();
    let suffix = if suffix.is_empty() {
        "/".to_owned()
    } else if suffix.starts_with('?') {
        format!("/{suffix}")
    } else {
        suffix.to_owned()
    };
    let mut path = String::with_capacity(suffix.len());
    let bytes = suffix.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err("Invalid URL escape".into());
            }
            path.push('%');
            path.push(bytes[i + 1] as char);
            path.push(bytes[i + 2] as char);
            i += 3;
        } else if b == b'\\' {
            return Err("Backslashes are forbidden in URLs".into());
        } else if b.is_ascii() && b != b' ' {
            path.push(b as char);
            i += 1;
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            path.push('%');
            path.push(HEX[(b >> 4) as usize] as char);
            path.push(HEX[(b & 15) as usize] as char);
            i += 1;
        }
    }
    Ok(Url {
        scheme,
        host,
        port,
        path,
    })
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// A byte stream whose I/O obeys the configured timeouts. Implementations must
/// also reject I/O after their owning transport is revoked; HTTP cannot enforce
/// transport admission or cancel an implementation that ignores its timeouts.
pub trait NetworkStream: Read + Write + Send {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
}

impl<S: NetworkStream + ?Sized> NetworkStream for Box<S> {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        (**self).set_read_timeout(timeout)
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        (**self).set_write_timeout(timeout)
    }
}

impl NetworkStream for TcpStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_write_timeout(self, timeout)
    }
}

/// A datagram socket whose I/O obeys the configured timeouts. Like
/// `NetworkStream`, implementations must reject I/O after their owning
/// transport is revoked; callers check the source of every received datagram.
pub trait NetworkDatagram: Send {
    fn send_to(&self, packet: &[u8], target: SocketAddr) -> std::io::Result<usize>;
    fn recv_from(&self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)>;
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
}

impl NetworkDatagram for UdpSocket {
    fn send_to(&self, packet: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        UdpSocket::send_to(self, packet, target)
    }

    fn recv_from(&self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
        UdpSocket::recv_from(self, buf)
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        UdpSocket::set_read_timeout(self, timeout)
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        UdpSocket::set_write_timeout(self, timeout)
    }
}

/// Owns resolution and connection policy for every HTTP(S) hop. The deadline
/// covers resolution, connect, TLS, redirects and response I/O. Implementations
/// must bound their own work by it and validate destinations and generations.
/// An error is final: HTTP never retries through the default network path.
pub trait HttpConnector: Send + Sync {
    fn connect(&self, host: &str, port: u16, deadline: Instant) -> Result<Box<dyn NetworkStream>>;
}

#[derive(Clone)]
pub struct HttpClient {
    timeout: Duration,
    max_body: usize,
    redirects: usize,
    environment_proxy: bool,
    connector: Option<Arc<dyn HttpConnector>>,
    /// Replaces Mynou's own `User-Agent`.
    user_agent: Option<String>,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("timeout", &self.timeout)
            .field("max_body", &self.max_body)
            .field("redirects", &self.redirects)
            .field("environment_proxy", &self.environment_proxy)
            .field("custom_connector", &self.connector.is_some())
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient {
    pub fn new() -> Self {
        Self {
            timeout: Duration::from_secs(15),
            max_body: 16 * 1024 * 1024,
            redirects: 5,
            environment_proxy: true,
            connector: None,
            user_agent: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    pub fn with_max_body(mut self, max_body: usize) -> Self {
        self.max_body = max_body;
        self
    }

    /// Sends `agent` as the `User-Agent` instead of Mynou's own name.
    pub fn with_user_agent(mut self, agent: &str) -> Self {
        self.user_agent = Some(agent.to_owned());
        self
    }

    /// Keep endpoint-bound requests from redirecting to another handler.
    pub fn without_redirects(mut self) -> Self {
        self.redirects = 0;
        self
    }

    /// Ignore HTTP_PROXY/HTTPS_PROXY/NO_PROXY, useful for isolated local peers.
    pub fn without_proxy(mut self) -> Self {
        self.environment_proxy = false;
        self
    }

    /// Use only this connector, including after redirects and underneath TLS.
    /// Environment proxies are ignored. This supplies a transport seam; it does
    /// not enable torrent protection or replace the caller's admission policy.
    pub fn with_connector(mut self, connector: Arc<dyn HttpConnector>) -> Self {
        self.connector = Some(connector);
        self.environment_proxy = false;
        self
    }

    pub fn get(&self, url: &str) -> Result<Response> {
        self.request("GET", url, &[], &[])
    }

    pub fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<Response> {
        if method.is_empty() || method.len() > 32 || !method.bytes().all(token_byte) {
            return Err("Invalid HTTP method".into());
        }
        if body.len() > self.max_body {
            return Err("HTTP request body exceeds the limit".into());
        }
        if headers.len() > 256 {
            return Err("Too many HTTP request headers".into());
        }
        if let Some(agent) = &self.user_agent {
            validate_header("User-Agent", agent)?;
        }
        let mut header_size = 0usize;
        for (name, value) in headers {
            header_size = header_size
                .checked_add(name.len())
                .and_then(|size| size.checked_add(value.len()))
                .and_then(|size| size.checked_add(4))
                .ok_or("HTTP request headers are too large")?;
            if header_size > MAX_HEADER - MAX_LINE - 512 {
                return Err("HTTP request headers exceed the limit".into());
            }
            validate_header(name, value)?;
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "host"
                    | "connection"
                    | "content-length"
                    | "transfer-encoding"
                    | "proxy-authorization"
                    | "proxy-connection"
            ) {
                return Err("Reserved HTTP framing header".into());
            }
        }
        let mut current = parse_url(url)?;
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or("HTTP timeout is too large")?;
        let mut method = method.to_owned();
        let mut headers = headers.to_vec();
        let mut body = body;
        for hop in 0..=self.redirects {
            let response = self.single_request(&method, &current, &headers, body, deadline)?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let Some(location) = response.headers.get("location") else {
                return Ok(response);
            };
            // A client that follows no redirect refuses the first one: it
            // has not looped.
            if self.redirects == 0 {
                return Err("HTTP redirect not followed".into());
            }
            if hop == self.redirects {
                return Err("Too many HTTP redirects".into());
            }
            let next = resolve_redirect(&current, location)
                .map_err(|error| format!("Invalid HTTP redirect: {error}"))?;
            if current.scheme == "https" && next.scheme != "https" {
                return Err("HTTPS to HTTP redirect rejected".into());
            }
            if current.origin() != next.origin() {
                let changes_to_get = (response.status == 303 && method != "HEAD")
                    || (matches!(response.status, 301 | 302) && method == "POST");
                if !body.is_empty() && !changes_to_get {
                    return Err("Cross-origin redirect of an HTTP request body rejected".into());
                }
                headers.retain(|(name, _)| {
                    matches!(
                        name.to_ascii_lowercase().as_str(),
                        "accept"
                            | "accept-language"
                            | "accept-encoding"
                            | "range"
                            | "if-none-match"
                            | "if-modified-since"
                            | "cache-control"
                            | "user-agent"
                    )
                });
            }
            if (response.status == 303 && method != "HEAD")
                || (matches!(response.status, 301 | 302) && method == "POST")
            {
                method = "GET".into();
                body = &[];
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
            }
            current = next;
        }
        Err("Unable to follow HTTP redirect".into())
    }

    fn single_request(
        &self,
        method: &str,
        url: &Url,
        headers: &[(String, String)],
        body: &[u8],
        deadline: Instant,
    ) -> Result<Response> {
        let proxy = if self.connector.is_none() && self.environment_proxy {
            environment_proxy(url)?
        } else {
            None
        };
        let endpoint = proxy.as_ref().unwrap_or(url);
        let mut stream = if let Some(connector) = &self.connector {
            if Instant::now() >= deadline {
                return Err("HTTP deadline exceeded".into());
            }
            DeadlineStream::from_stream(
                connector.connect(&endpoint.host, endpoint.port, deadline)?,
                deadline,
            )
        } else {
            self.direct_stream(endpoint, deadline)?
        };
        if proxy.is_some() && url.scheme == "https" {
            connect_tunnel(&mut stream, url)?;
        }
        let mut transport = if url.scheme == "https" {
            Transport::Tls(Box::new(crate::tls::TlsStream::connect_stream(
                stream,
                &url.host,
                Some(crate::tls::HTTP_1_1),
            )?))
        } else {
            Transport::Tcp(stream)
        };
        self.exchange(method, url, headers, body, proxy.is_some(), &mut transport)
    }

    fn direct_stream(&self, endpoint: &Url, deadline: Instant) -> Result<DeadlineStream> {
        let addresses = (endpoint.host.as_str(), endpoint.port)
            .to_socket_addrs()
            .map_err(|_| "Unable to resolve DNS")?;
        let mut connection = None;
        for address in addresses.take(16) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or("HTTP deadline exceeded")?;
            if let Ok(stream) = TcpStream::connect_timeout(&address, remaining) {
                connection = Some(stream);
                break;
            }
        }
        let stream = connection.ok_or("Unable to establish HTTP connection")?;
        stream
            .set_read_timeout(Some(self.timeout))
            .and_then(|()| stream.set_write_timeout(Some(self.timeout)))
            .map_err(|_| "Unable to configure network timeouts")?;
        let _ = stream.set_nodelay(true);
        Ok(DeadlineStream::new(stream, deadline))
    }

    fn exchange(
        &self,
        method: &str,
        url: &Url,
        headers: &[(String, String)],
        body: &[u8],
        proxy: bool,
        transport: &mut Transport,
    ) -> Result<Response> {
        let host = if url.host.contains(':') {
            format!("[{}]", url.host)
        } else {
            url.host.clone()
        };
        let host_header = if (url.scheme == "http" && url.port == 80)
            || (url.scheme == "https" && url.port == 443)
        {
            host
        } else {
            format!("{host}:{}", url.port)
        };
        let target = if proxy && url.scheme == "http" {
            url.as_string()
        } else {
            url.path.clone()
        };
        let mynou = concat!("Mynou/", env!("CARGO_PKG_VERSION"));
        let mut head = format!(
            "{method} {} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nUser-Agent: {}\r\nContent-Length: {}\r\n",
            target,
            self.user_agent.as_deref().unwrap_or(mynou),
            body.len()
        );
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("accept-encoding"))
        {
            head.push_str("Accept-Encoding: identity\r\n");
        }
        for (name, value) in headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        if head.len() > MAX_HEADER {
            return Err("HTTP request headers exceed the limit".into());
        }
        head.push_str("\r\n");
        transport
            .write_all(head.as_bytes())
            .and_then(|()| transport.write_all(body))
            .and_then(|()| transport.flush())
            .map_err(|error| format!("Unable to write HTTP request: {}", io_cause(&error)))?;
        read_response(BufReader::new(transport), method == "HEAD", self.max_body)
    }
}

fn environment_proxy(url: &Url) -> Result<Option<Url>> {
    if url.host.eq_ignore_ascii_case("localhost")
        || url
            .host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
    {
        return Ok(None);
    }
    let exclusions = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    if exclusions
        .split(',')
        .any(|rule| proxy_exclusion(url, rule.trim()))
    {
        return Ok(None);
    }
    let (upper, lower) = if url.scheme == "https" {
        ("HTTPS_PROXY", "https_proxy")
    } else {
        ("HTTP_PROXY", "http_proxy")
    };
    let value = std::env::var(lower)
        .or_else(|_| std::env::var(upper))
        .or_else(|_| std::env::var("ALL_PROXY"))
        .or_else(|_| std::env::var("all_proxy"));
    let Ok(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let proxy = parse_url(&value).map_err(|_| "Invalid HTTP proxy URL")?;
    if proxy.scheme != "http" || proxy.path != "/" {
        return Err(
            "Proxy: an HTTP URL without a path is required; TLS to the proxy is unsupported".into(),
        );
    }
    Ok(Some(proxy))
}

fn proxy_exclusion(url: &Url, rule: &str) -> bool {
    if rule == "*" {
        return true;
    }
    if rule.is_empty() {
        return false;
    }
    if let Some((address, bits)) = rule.split_once('/') {
        if let (Ok(address), Ok(target), Ok(bits)) = (
            address.parse::<IpAddr>(),
            url.host.parse::<IpAddr>(),
            bits.parse::<u32>(),
        ) {
            return match (address, target) {
                (IpAddr::V4(a), IpAddr::V4(b)) if bits <= 32 => {
                    let mask = if bits == 0 {
                        0
                    } else {
                        u32::MAX << (32 - bits)
                    };
                    u32::from(a) & mask == u32::from(b) & mask
                }
                (IpAddr::V6(a), IpAddr::V6(b)) if bits <= 128 => {
                    let mask = if bits == 0 {
                        0
                    } else {
                        u128::MAX << (128 - bits)
                    };
                    u128::from(a) & mask == u128::from(b) & mask
                }
                _ => false,
            };
        }
        return false;
    }
    let (host, port) = if let Some(ip) = rule.strip_prefix('[') {
        let Some((host, tail)) = ip.split_once(']') else {
            return false;
        };
        (
            host,
            if tail.is_empty() {
                None
            } else {
                tail.strip_prefix(':')
            },
        )
    } else if rule.matches(':').count() == 1 {
        match rule.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rule, None),
        }
    } else {
        (rule, None)
    };
    if port.is_some_and(|port| port.parse::<u16>().ok() != Some(url.port)) {
        return false;
    }
    let host = host
        .trim_prefix("*.")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    url.host == host || url.host.ends_with(&format!(".{host}"))
}

fn connect_tunnel<R: Read + Write>(stream: &mut R, url: &Url) -> Result<()> {
    let host = if url.host.contains(':') {
        format!("[{}]", url.host)
    } else {
        url.host.clone()
    };
    let target = format!("{host}:{}", url.port);
    let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|_| "Unable to write HTTP tunnel request")?;
    let mut reader = BufReader::new(stream);
    let mut budget = MAX_HEADER;
    let line = read_line(&mut reader, &mut budget, PROXY)?;
    let mut fields = line.splitn(3, ' ');
    if !matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1")) || fields.next() != Some("200") {
        return Err("Proxy rejected the HTTPS tunnel".into());
    }
    let headers = read_headers(&mut reader, &mut budget, PROXY)?;
    if headers.contains_key("transfer-encoding")
        || headers
            .get("content-length")
            .is_some_and(|length| length != "0")
        || !reader.buffer().is_empty()
    {
        return Err("Ambiguous HTTP tunnel response".into());
    }
    Ok(())
}

enum Transport {
    Tcp(DeadlineStream),
    Tls(Box<crate::tls::TlsStream>),
}

/// Bounds complete I/O operations, including peers that send a byte at a time.
pub(crate) struct DeadlineStream {
    stream: Box<dyn NetworkStream>,
    deadline: Instant,
}

impl DeadlineStream {
    pub(crate) fn new(stream: TcpStream, deadline: Instant) -> Self {
        Self::from_stream(Box::new(stream), deadline)
    }

    pub(crate) fn from_stream(stream: Box<dyn NetworkStream>, deadline: Instant) -> Self {
        Self { stream, deadline }
    }

    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }

    fn remaining(&self) -> std::io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "Network deadline exceeded")
            })
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(data)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(data)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.flush()
    }
}

impl Read for Transport {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(data),
            Self::Tls(stream) => stream.read(data),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(data),
            Self::Tls(stream) => stream.write(data),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn validate_header(name: &str, value: &str) -> Result<()> {
    if name.is_empty()
        || !name.bytes().all(token_byte)
        || value.bytes().any(|b| (b < 32 && b != b'\t') || b == 127)
    {
        return Err("Invalid HTTP header".into());
    }
    Ok(())
}

/// Whether a read failed for lack of time: a deadline, or a socket timeout,
/// which macOS reports as WouldBlock. A WouldBlock that does not come from
/// the system, such as a full tunnel queue, is not a timeout.
pub(crate) fn timed_out(error: &std::io::Error) -> bool {
    match error.kind() {
        std::io::ErrorKind::TimedOut => true,
        std::io::ErrorKind::WouldBlock => error.raw_os_error().is_some(),
        _ => false,
    }
}

/// An I/O failure in a few words. A timeout is a deadline, whichever stream
/// gave it. Mynou's own streams (tunnel, TLS) explain themselves in fixed
/// text, such as a server's TLS alert; system errors are named by kind.
fn io_cause(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    if timed_out(error) {
        return "deadline exceeded".into();
    }
    if let Some(inner) = error.get_ref() {
        let text = inner.to_string();
        return text
            .chars()
            .filter(|c| !c.is_control())
            .take(CAUSE_TEXT)
            .collect();
    }
    match error.kind() {
        ErrorKind::ConnectionReset => "connection reset",
        ErrorKind::ConnectionAborted => "connection aborted",
        ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe => "connection closed",
        _ => "network error",
    }
    .into()
}

/// Which phase of a request a client message belongs to, first match wins.
/// Read failures name their part of the response, so a TLS failure while
/// reading the head counts as the head.
const PHASES: &[(&str, &str)] = &[
    ("chunk", "body"),
    ("HTTP body", "body"),
    ("response body", "body"),
    ("trailer", "body"),
    ("compression", "body"),
    (HEAD, "headers"),
    ("HTTP status", "headers"),
    ("informational", "headers"),
    ("Ambiguous HTTP framing", "headers"),
    ("content length", "headers"),
    ("transfer encoding", "headers"),
    ("separator", "headers"),
    ("Too many HTTP headers", "headers"),
    ("Missing HTTP response", "headers"),
    ("redirect", "headers"),
    ("write HTTP request", "request"),
    (PROXY, "connect"),
    ("tunnel request", "connect"),
    ("Proxy", "connect"),
    ("TLS", "tls"),
    ("request", "request"),
    ("HTTP method", "request"),
    ("Invalid HTTP header", "request"),
    ("Reserved HTTP", "request"),
    ("timeout is too large", "request"),
    ("URL", "request"),
];
/// Why a request failed, first match wins.
const CAUSES: &[(&str, &str)] = &[
    ("inside a record", "tls_truncated"),
    // Before the other words: an alert's name, such as certificate_revoked,
    // may hold one of them.
    ("alert", "tls_alert"),
    ("deadline", "deadline"),
    ("reset", "reset"),
    ("closed", "closed"),
    ("aborted", "aborted"),
    ("Tunnel operation failed", "aborted"),
    ("revoked", "revoked"),
    ("queue is full", "busy"),
    ("DNS", "dns"),
    ("resolve", "dns"),
    ("establish", "unreachable"),
    ("certificate", "tls_certificate"),
    ("trust", "tls_certificate"),
    ("TLS", "tls"),
    // Before the size words: a redirect limit is not a size, and a Location
    // that is no URL is a redirect's fault.
    ("Too many HTTP redirects", "redirect_limit"),
    ("redirect", "redirect_refused"),
    ("too long", "too_large"),
    ("too large", "too_large"),
    ("exceed", "too_large"),
    ("Too many", "too_large"),
    ("compression", "compressed"),
    ("roxy", "proxy"),
    ("network error", "network"),
];

fn code_in(message: &str, table: &[(&str, &'static str)], otherwise: &'static str) -> &'static str {
    table
        .iter()
        .find(|(needle, _)| message.contains(needle))
        .map_or(otherwise, |&(_, code)| code)
}

/// The phase of a failed request (`connect`, `tls`, `request`, `headers` or
/// `body`) and its cause, as fixed codes read from the client's message.
/// Only the codes may be shown where the message may not.
pub(crate) fn failure_codes(message: &str) -> (&'static str, &'static str) {
    let phase = code_in(message, PHASES, "connect");
    (phase, code_in(message, CAUSES, "invalid"))
}

fn incomplete(what: &str, error: &std::io::Error) -> String {
    format!("Incomplete HTTP {what}: {}", io_cause(error))
}

/// One CRLF-terminated line of `part` of a response. Bytes that are not
/// UTF-8, which header values may carry (obs-text), are replaced.
fn read_line<R: BufRead>(reader: &mut R, budget: &mut usize, part: &str) -> Result<String> {
    let limit = MAX_LINE.min(*budget);
    let mut line = Vec::new();
    // A TLS failure, such as a server's alert, keeps its own message.
    let read = reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut line)
        .map_err(|error| format!("Unable to read HTTP {part}: {}", io_cause(&error)))?;
    if read > limit && limit < MAX_LINE {
        return Err(format!("HTTP {part} exceeds the limit"));
    }
    if read > limit {
        return Err(format!("HTTP {part} line is too long"));
    }
    if !line.ends_with(b"\n") {
        return Err(format!("HTTP connection closed during the {part}"));
    }
    if !line.ends_with(b"\r\n") {
        return Err(format!("HTTP {part} line does not end with CRLF"));
    }
    *budget -= read;
    line.truncate(line.len() - 2);
    Ok(String::from_utf8_lossy(&line).into_owned())
}

fn read_headers<R: BufRead>(
    reader: &mut R,
    budget: &mut usize,
    part: &str,
) -> Result<BTreeMap<String, String>> {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for _ in 0..256 {
        let line = read_line(reader, budget, part)?;
        if line.is_empty() {
            return Ok(headers);
        }
        let (name, value) = line
            .split_once(':')
            .ok_or("HTTP header is missing a separator")?;
        let invalid = |_| format!("Invalid HTTP header in the {part}");
        validate_header(name, value).map_err(invalid)?;
        let name = name.to_ascii_lowercase();
        let value = value.trim_matches([' ', '\t']);
        if let Some(existing) = headers.get_mut(&name) {
            if matches!(
                name.as_str(),
                "content-length" | "transfer-encoding" | "location"
            ) {
                return Err("Ambiguous HTTP framing header".into());
            }
            existing.push_str(", ");
            existing.push_str(value);
        } else {
            headers.insert(name, value.to_owned());
        }
    }
    Err("Too many HTTP headers".into())
}

fn read_response<R: BufRead>(mut reader: R, head_only: bool, max_body: usize) -> Result<Response> {
    let mut budget = MAX_HEADER;
    for interim in 0..=4 {
        let line = read_line(&mut reader, &mut budget, HEAD)?;
        let mut fields = line.splitn(3, ' ');
        let version = fields.next().unwrap_or_default();
        let status_text = fields.next().unwrap_or_default();
        if !matches!(version, "HTTP/1.0" | "HTTP/1.1")
            || status_text.len() != 3
            || !status_text.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("Invalid HTTP status".into());
        }
        let status: u16 = status_text.parse().map_err(|_| "Invalid HTTP status")?;
        if !(100..=599).contains(&status) || status == 101 {
            return Err("Unsupported HTTP status".into());
        }
        let headers = read_headers(&mut reader, &mut budget, HEAD)?;
        if status < 200 {
            if interim == 4 {
                return Err("Too many informational HTTP responses".into());
            }
            continue;
        }
        if headers.contains_key("transfer-encoding") && headers.contains_key("content-length") {
            return Err("Ambiguous HTTP framing".into());
        }
        let body = if head_only || matches!(status, 204 | 304) {
            Vec::new()
        } else if let Some(encoding) = headers.get("transfer-encoding") {
            if !encoding.eq_ignore_ascii_case("chunked") {
                return Err("Unsupported HTTP transfer encoding".into());
            }
            read_chunks(&mut reader, max_body)?
        } else if let Some(length) = headers.get("content-length") {
            if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
                return Err("Invalid HTTP content length".into());
            }
            let length = length
                .parse::<usize>()
                .map_err(|_| "HTTP content length exceeds the limit")?;
            if length > max_body {
                return Err("HTTP response body exceeds the limit".into());
            }
            let mut body = vec![0; length];
            reader
                .read_exact(&mut body)
                .map_err(|error| incomplete("body", &error))?;
            body
        } else {
            let mut body = Vec::new();
            reader
                .take(max_body.saturating_add(1) as u64)
                .read_to_end(&mut body)
                .map_err(|error| incomplete("body", &error))?;
            if body.len() > max_body {
                return Err("HTTP response body exceeds the limit".into());
            }
            body
        };
        if let Some(encoding) = headers.get("content-encoding")
            && !encoding.eq_ignore_ascii_case("identity")
        {
            return Err("HTTP compression is unsupported; request identity encoding".into());
        }
        return Ok(Response {
            status,
            headers,
            body,
        });
    }
    Err("Missing HTTP response".into())
}

fn read_chunks<R: BufRead>(reader: &mut R, max_body: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    // Every chunk holds at least one byte, so framing grows with the body:
    // a long body in many small chunks is as valid as one in a few.
    let mut framing_budget = MAX_HEADER.saturating_add(max_body);
    for _ in 0..1_000_000 {
        let line = read_line(reader, &mut framing_budget, CHUNKS)?;
        let size = line.split(';').next().unwrap_or_default();
        // An extension may follow blanks (BWS) after the size.
        let size = size.trim_end_matches([' ', '\t']);
        if size.is_empty() || size.len() > 16 || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid HTTP chunk size".into());
        }
        let size = usize::from_str_radix(size, 16).map_err(|_| "HTTP chunk exceeds the limit")?;
        if size == 0 {
            let mut budget = framing_budget.min(MAX_HEADER);
            let trailers = read_headers(reader, &mut budget, CHUNKS)?;
            if trailers.keys().any(|name| {
                matches!(
                    name.as_str(),
                    "content-length" | "transfer-encoding" | "host"
                )
            }) {
                return Err("HTTP framing trailer is forbidden".into());
            }
            return Ok(body);
        }
        let new_len = body
            .len()
            .checked_add(size)
            .ok_or("HTTP body exceeds the limit")?;
        if new_len > max_body {
            return Err("HTTP response body exceeds the limit".into());
        }
        let start = body.len();
        body.resize(new_len, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|error| incomplete("chunk", &error))?;
        let mut crlf = [0; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|error| incomplete("chunk", &error))?;
        if crlf != *b"\r\n" {
            return Err("Invalid HTTP chunk terminator".into());
        }
    }
    Err("Too many HTTP chunks".into())
}

/// Whether a URI reference starts with a scheme (RFC 3986 section 3.1):
/// a letter, then letters, digits, `+`, `-` or `.`, up to the first `:`.
/// A `://` later on, as in a query, does not make it absolute.
fn has_scheme(reference: &str) -> bool {
    reference.split_once(':').is_some_and(|(scheme, _)| {
        scheme
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

fn resolve_redirect(base: &Url, location: &str) -> Result<Url> {
    if has_scheme(location) {
        return parse_url(location);
    }
    if location.starts_with("//") {
        return parse_url(&format!("{}:{location}", base.scheme));
    }
    let path = if location.starts_with('/') {
        location.to_owned()
    } else if location.starts_with('?') {
        format!("{}{location}", base.path.split('?').next().unwrap_or("/"))
    } else if location.starts_with('#') || location.is_empty() {
        base.path.clone()
    } else {
        let directory = base.path.split('?').next().unwrap_or("/");
        let end = directory.rfind('/').unwrap_or(0);
        format!("{}/{location}", &directory[..end])
    };
    let mut next = parse_url(&format!("{}{path}", base.origin()))?;
    let (path, query) = match next.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (next.path.as_str(), None),
    };
    let mut components = Vec::new();
    let mut parts = path.split('/').skip(1).peekable();
    while let Some(part) = parts.next() {
        match part {
            "." => {
                if parts.peek().is_none() {
                    components.push("");
                }
            }
            ".." => {
                components.pop();
                if parts.peek().is_none() {
                    components.push("");
                }
            }
            _ => components.push(part),
        }
    }
    let mut normalized = format!("/{}", components.join("/"));
    if let Some(query) = query {
        normalized.push('?');
        normalized.push_str(query);
    }
    next.path = normalized;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn accepted_streams_block_until_their_read_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let _client = TcpStream::connect(address).unwrap();
        let (stream, _) = listener.accept().unwrap();
        // Reproduce macOS: the accepted socket keeps the listener's O_NONBLOCK.
        stream.set_nonblocking(true).unwrap();
        blocking(&stream).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let started = Instant::now();
        assert!((&stream).read_exact(&mut [0]).is_err());
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn urls_are_explicit_and_bounded() {
        let url = parse_url("HTTPS://Example.org/a b?q=%2f#ignored").unwrap();
        assert_eq!(url.host, "example.org");
        assert_eq!(url.path, "/a%20b?q=%2f");
        assert_eq!(parse_url("http://[::1]:8123?q=a").unwrap().port, 8123);
        for bad in [
            "file:///etc/passwd",
            "http://user:secret@host/",
            "http://x:0/",
            "http://x/%xx",
            "http://x/a\r\nInjected: yes",
            "http://x\\y/",
            "http://[::1]tail/",
        ] {
            assert!(parse_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn chunked_and_interim_responses() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;extension=yes\r\nde\r\n0\r\nX-Checksum: yes\r\n\r\n";
        assert_eq!(
            read_response(Cursor::new(wire), false, 5).unwrap().body,
            b"abcde"
        );
        assert!(read_response(Cursor::new(wire), false, 4).is_err());
    }

    /// A response that fails at once with an I/O error of its own.
    struct Failing(std::io::ErrorKind, Option<&'static str>);
    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(match self.1 {
                Some(text) => std::io::Error::new(self.0, text),
                None => self.0.into(),
            })
        }
    }

    #[test]
    fn read_failures_name_their_part_and_cause() {
        let fail = |wire: &[u8]| read_response(Cursor::new(wire), false, 16).unwrap_err();
        let head = "HTTP connection closed during the response head";
        assert_eq!(fail(b""), head);
        assert_eq!(fail(b"HTTP/1.1 200 OK\r\nContent-"), head);
        let bare = b"HTTP/1.1 200 OK\nContent-Length: 1\n\na";
        assert_eq!(fail(bare), "HTTP response head line does not end with CRLF");
        let long = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(9000));
        assert_eq!(fail(long.as_bytes()), "HTTP response head line is too long");
        let short = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nab";
        assert_eq!(fail(short), "Incomplete HTTP body: connection closed");
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let cut = fail(format!("{chunked}5\r\nab").as_bytes());
        assert_eq!(cut, "Incomplete HTTP chunk: connection closed");
        let unended = format!("{chunked}5\r\nabcde\r\n");
        assert_eq!(
            fail(unended.as_bytes()),
            "HTTP connection closed during the chunked body"
        );
        // The system's errors by kind, Mynou's own streams by their text.
        let read = |kind, text| {
            let reader = BufReader::new(Failing(kind, text));
            read_response(reader, false, 16).unwrap_err()
        };
        let reset = read(std::io::ErrorKind::ConnectionReset, None);
        assert_eq!(reset, "Unable to read HTTP response head: connection reset");
        let tls = Some("TLS record authentication failed");
        let tls = read(std::io::ErrorKind::InvalidData, tls);
        assert_eq!(
            tls,
            "Unable to read HTTP response head: TLS record authentication failed"
        );
        let late = read(std::io::ErrorKind::TimedOut, None);
        assert_eq!(late, "Unable to read HTTP response head: deadline exceeded");
    }

    #[test]
    fn latin1_header_values_and_many_small_chunks_are_read() {
        // Header values may hold bytes that are not UTF-8 (obs-text).
        let wire = b"HTTP/1.1 200 OK\r\nContent-Disposition: attachment; filename=\"caf\xe9.torrent\"\r\nContent-Length: 2\r\n\r\nok";
        let response = read_response(Cursor::new(&wire[..]), false, 16).unwrap();
        assert_eq!(response.body, b"ok");
        let disposition = &response.headers["content-disposition"];
        assert_eq!(disposition, "attachment; filename=\"caf\u{fffd}.torrent\"");
        // 30,000 one-byte chunks: more framing than a header block holds.
        let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for _ in 0..30_000 {
            wire.extend_from_slice(b"1\r\na\r\n");
        }
        wire.extend_from_slice(b"2 ;blank=before\r\nbc\r\n0\r\n\r\n");
        let response = read_response(Cursor::new(wire), false, 30_002).unwrap();
        assert_eq!(response.body.len(), 30_002);
        assert!(response.body.ends_with(b"abc"));
    }

    #[test]
    fn failures_map_to_fixed_phase_and_cause_codes() {
        for (message, phase, cause) in [
            ("Unable to resolve DNS", "connect", "dns"),
            (
                "Unable to establish HTTP connection",
                "connect",
                "unreachable",
            ),
            ("HTTP deadline exceeded", "connect", "deadline"),
            ("Tunnel operation deadline exceeded", "connect", "deadline"),
            (
                "Tunnel generation is unavailable or revoked",
                "connect",
                "revoked",
            ),
            ("Tunnel operation failed", "connect", "aborted"),
            ("Proxy rejected the HTTPS tunnel", "connect", "proxy"),
            ("Server rejected the TLS handshake", "tls", "tls"),
            ("TLS alert from server", "tls", "tls_alert"),
            (
                "TLS alert from server: certificate_revoked",
                "tls",
                "tls_alert",
            ),
            (
                "TLS server requires a client certificate, which Mynou does not support",
                "tls",
                "tls_certificate",
            ),
            ("Missing TLS server certificate", "tls", "tls_certificate"),
            (
                "TLS handshake timed out or deadline exceeded",
                "tls",
                "deadline",
            ),
            (
                "Server closed the connection during the TLS handshake",
                "tls",
                "closed",
            ),
            (
                "Server closed the TLS connection inside a record",
                "tls",
                "tls_truncated",
            ),
            (
                "Unable to write HTTP request: connection reset",
                "request",
                "reset",
            ),
            ("Invalid HTTP method", "request", "invalid"),
            (
                "Unable to read HTTP response head: deadline exceeded",
                "headers",
                "deadline",
            ),
            (
                "HTTP connection closed during the response head",
                "headers",
                "closed",
            ),
            ("Invalid HTTP status", "headers", "invalid"),
            (
                "Invalid HTTP header in the response head",
                "headers",
                "invalid",
            ),
            ("Incomplete HTTP body: connection closed", "body", "closed"),
            (
                "Incomplete HTTP chunk: deadline exceeded",
                "body",
                "deadline",
            ),
            ("HTTP response body exceeds the limit", "body", "too_large"),
            ("HTTP redirect not followed", "headers", "redirect_refused"),
            ("Too many HTTP redirects", "headers", "redirect_limit"),
            (
                "HTTPS to HTTP redirect rejected",
                "headers",
                "redirect_refused",
            ),
            (
                "Invalid HTTP redirect: URL is too long or contains control characters",
                "headers",
                "redirect_refused",
            ),
            (
                "HTTP compression is unsupported; request identity encoding",
                "body",
                "compressed",
            ),
        ] {
            assert_eq!(failure_codes(message), (phase, cause), "{message}");
        }
        // A TLS failure while reading the head belongs to the head.
        let tls = "Server closed the TLS connection inside a record";
        let message = format!("Unable to read HTTP {HEAD}: {tls}");
        assert_eq!(failure_codes(&message), ("headers", "tls_truncated"));
        let alert = "TLS alert from server: decode_error";
        let message = format!("Unable to read HTTP {HEAD}: {alert}");
        assert_eq!(failure_codes(&message), ("headers", "tls_alert"));
    }

    #[test]
    fn framing_ambiguities_are_rejected() {
        for wire in [
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\na",
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\na",
            "HTTP/1.1 200 OK\nContent-Length: 1\n\na",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\naXX0\r\n\r\n",
            "HTTP/1.1 101 Upgrade\r\n\r\n",
        ] {
            assert!(read_response(Cursor::new(wire), false, 16).is_err());
        }
    }

    #[test]
    fn local_binary_http_and_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for i in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                if i == 0 {
                    stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n",
                        )
                        .unwrap();
                } else {
                    assert!(request.starts_with(b"GET /next "));
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n\0\xffab")
                        .unwrap();
                }
            }
        });
        let response = HttpClient::new()
            .get(&format!("http://{address}/start"))
            .unwrap();
        assert_eq!(response.body, [0, 255, b'a', b'b']);
        server.join().unwrap();
    }

    #[test]
    fn a_refused_redirect_is_not_reported_as_a_loop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        // Redirects every request to itself until asked to stop, and counts.
        let server = thread::spawn(move || {
            let redirect = b"HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\n\r\n";
            let mut redirects = 0;
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                if request.starts_with(b"GET /stop ") {
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                        .unwrap();
                    return redirects;
                }
                redirects += 1;
                stream.write_all(redirect).unwrap();
            }
        });
        let target = format!("http://{address}/loop");
        let refused = HttpClient::new()
            .without_redirects()
            .get(&target)
            .unwrap_err();
        assert_eq!(refused, "HTTP redirect not followed");
        assert_eq!(failure_codes(&refused), ("headers", "redirect_refused"));
        let looped = HttpClient::new().get(&target).unwrap_err();
        assert_eq!(looped, "Too many HTTP redirects");
        assert_eq!(failure_codes(&looped), ("headers", "redirect_limit"));
        let stop = format!("http://{address}/stop");
        assert_eq!(HttpClient::new().get(&stop).unwrap().status, 204);
        // One answer refused; the first and five followed ones for the loop.
        assert_eq!(server.join().unwrap(), 1 + 6);
    }

    #[test]
    fn redirect_paths_are_resolved() {
        let base = parse_url("https://example.org/dir/file?q=old").unwrap();
        assert_eq!(
            resolve_redirect(&base, "../target?q=new").unwrap().path,
            "/target?q=new"
        );
        assert_eq!(
            resolve_redirect(&base, "?q=new").unwrap().path,
            "/dir/file?q=new"
        );
        assert_eq!(resolve_redirect(&base, "/a/../b/.").unwrap().path, "/b/");
        // A URL inside the query keeps the reference relative.
        let next = resolve_redirect(&base, "/download?next=https://example.net/x").unwrap();
        assert_eq!(next.host, "example.org");
        assert_eq!(next.path, "/download?next=https://example.net/x");
        assert_eq!(
            resolve_redirect(&base, "HTTPS://example.net/y")
                .unwrap()
                .host,
            "example.net"
        );
        assert!(resolve_redirect(&base, "ftp://example.net/").is_err());
    }

    #[test]
    fn redirect_dot_segments_preserve_empty_segments() {
        let base = parse_url("https://example.org/dir//file?q=old").unwrap();
        for (location, expected) in [
            ("/a//b", "/a//b"),
            ("/a//b//", "/a//b//"),
            ("/a//./b", "/a//b"),
            ("/a//../b", "/a/b"),
            ("/a//.", "/a//"),
            ("/a///..", "/a//"),
            ("/../../b", "/b"),
            ("../target", "/dir/target"),
            ("next//part?q=/../", "/dir//next//part?q=/../"),
            ("?q=new", "/dir//file?q=new"),
        ] {
            assert_eq!(resolve_redirect(&base, location).unwrap().path, expected);
        }
    }

    #[test]
    fn proxy_exclusions_are_exact_or_domain_suffixes() {
        let url = parse_url("https://api.example.org:8443/").unwrap();
        assert!(proxy_exclusion(&url, ".example.org"));
        assert!(proxy_exclusion(&url, "example.org:8443"));
        assert!(!proxy_exclusion(&url, "example.org:443"));
        assert!(!proxy_exclusion(&url, "ample.org"));
        assert!(proxy_exclusion(
            &parse_url("http://10.2.3.4/").unwrap(),
            "10.0.0.0/8"
        ));
        assert!(!proxy_exclusion(
            &parse_url("http://11.2.3.4/").unwrap(),
            "10.0.0.0/8"
        ));
        assert!(proxy_exclusion(
            &parse_url("http://[2001:db8::a]/").unwrap(),
            "2001:db8::/32"
        ));
    }

    #[test]
    fn cross_origin_redirect_does_not_forward_credentials() {
        let source = TcpListener::bind("127.0.0.1:0").unwrap();
        let destination = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_address = source.local_addr().unwrap();
        let destination_address = destination.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = source.accept().unwrap();
            let mut request = BufReader::new(stream.try_clone().unwrap());
            let mut budget = MAX_HEADER;
            read_line(&mut request, &mut budget, "request").unwrap();
            let headers = read_headers(&mut request, &mut budget, "request").unwrap();
            assert_eq!(headers.get("authorization").unwrap(), "Bearer secret");
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: http://{destination_address}/next\r\nContent-Length: 0\r\n\r\n").unwrap();
            let (mut stream, _) = destination.accept().unwrap();
            let mut request = BufReader::new(stream.try_clone().unwrap());
            let mut budget = MAX_HEADER;
            read_line(&mut request, &mut budget, "request").unwrap();
            let headers = read_headers(&mut request, &mut budget, "request").unwrap();
            assert!(!headers.contains_key("authorization"));
            assert!(!headers.contains_key("x-plex-token"));
            assert!(!headers.contains_key("cookie"));
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .unwrap();
        });
        let headers = vec![
            ("Authorization".into(), "Bearer secret".into()),
            ("Cookie".into(), "session=secret".into()),
            ("X-Plex-Token".into(), "secret".into()),
        ];
        assert_eq!(
            HttpClient::new()
                .request("GET", &format!("http://{source_address}/"), &headers, &[])
                .unwrap()
                .status,
            204
        );
        server.join().unwrap();
    }

    #[test]
    fn header_injection_is_rejected_before_connecting() {
        let client = HttpClient::new();
        assert!(
            client
                .request("GET\r\nINJECT", "http://127.0.0.1:1/", &[], &[])
                .unwrap_err()
                .contains("HTTP method")
        );
        let error = client
            .request(
                "GET",
                "http://127.0.0.1:1/",
                &[("Authorization".into(), "secret\r\nInjected: yes".into())],
                &[],
            )
            .unwrap_err();
        assert!(error.contains("HTTP header"));
        assert!(!error.contains("secret"));
    }

    #[test]
    fn absolute_deadline_stops_a_trickling_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for byte in b"slow response that never finishes" {
                thread::sleep(Duration::from_millis(20));
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        let stream = TcpStream::connect(address).unwrap();
        let mut stream = DeadlineStream::new(stream, Instant::now() + Duration::from_millis(70));
        let started = Instant::now();
        let error = stream.read_exact(&mut [0; 32]).unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(stream);
        server.join().unwrap();
    }
}
