//! `semon receive`'s listener: the push protocol over HTTP/1.1, plain on
//! a proxy-facing address behind an HTTPS proxy. It serves push routes to
//! [`Receiver`], pairing, and the read-only Viewer.
//!
//! Each connection has its own thread, up to [`Limits::connections`] in
//! all. Until one of its requests passes the token check, a connection also
//! counts against its address (an IPv6 address by its /64), which may hold
//! [`Limits::connections_per_ip`]; one more over either is closed as soon
//! as it is accepted. Once authenticated, it counts only in the total, so
//! several machines behind one address (an SSH tunnel, a NAT) each keep
//! their connection. A request's token is checked, and its
//! declared length against [`MAX_BODY_BYTES`], before any of its body is
//! read. Every read and write of the socket, runs against a deadline (see [`Limits`]), so a client that trickles bytes
//! can't hold a connection past it. Semon never opens a port in a firewall
//! or obtains a certificate.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[path = "serve_auth.rs"]
mod auth;
use auth::Authenticator;

use crate::{
    owner_log_api,
    owner_log_store::Store as OwnerLogStore,
    receiver::{DEFAULT_MAX_BYTES, Endpoint, MAX_BODY_BYTES, Receiver, WakeWriter},
    search_api::{self, Route as SearchRoute, SearchApi},
};

/// Where `semon receive` listens unless told otherwise.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8735";
/// The largest request head (request line and headers).
pub const HEAD_MAX_BYTES: usize = 16 * 1024;
/// The most header lines in one request.
const MAX_HEADERS: usize = 64;
/// What an early close reads and drops at most, so the client gets the
/// answer rather than a reset.
const LINGER_BYTES: usize = 256 * 1024;

/// How many connections are served, and how long each may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Connections served at once (32).
    pub connections: usize,
    /// Connections not yet authenticated from one IP address (an IPv6
    /// address by its /64) at once (4).
    pub connections_per_ip: usize,
    /// Authenticated search connections served at once (8).
    pub search_connections: usize,
    /// From accepting a connection to the end of its first request's head,
    /// for a later request, from its first byte
    /// (10 s).
    pub head: Duration,
    /// The longest wait for the next request on a kept-alive connection
    /// (30 s).
    pub idle: Duration,
    /// The longest a single read or write may wait (30 s).
    pub gap: Duration,
    /// From the end of a request's head to the end of its body (120 s).
    pub body: Duration,
    /// To write a response (30 s).
    pub write: Duration,
    /// How long an early close reads and drops what the client still sends
    /// (2 s).
    pub linger: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 32,
            connections_per_ip: 4,
            search_connections: 8,
            head: Duration::from_secs(10),
            idle: Duration::from_secs(30),
            gap: Duration::from_secs(30),
            body: Duration::from_secs(120),
            write: Duration::from_secs(30),
            linger: Duration::from_secs(2),
        }
    }
}

impl Limits {
    /// These limits with no zero in them: a count is at least 1 and a
    /// duration at least 1 ms (a zero timeout can't be set on a socket).
    /// [`Limits::linger`] may be zero.
    pub fn clamped(self) -> Self {
        let at_least = |duration: Duration| duration.max(Duration::from_millis(1));
        Self {
            connections: self.connections.max(1),
            connections_per_ip: self.connections_per_ip.max(1),
            search_connections: self.search_connections.max(1),
            head: at_least(self.head),
            idle: at_least(self.idle),
            gap: at_least(self.gap),
            body: at_least(self.body),
            write: at_least(self.write),
            linger: self.linger,
        }
    }
}

/// What a connection counts against: its IPv4 address, or its IPv6
/// address's /64 (one host usually holds a whole /64). An IPv4-mapped IPv6
/// address counts as the IPv4 one.
fn ip_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (u128::MAX << 64))),
        },
    }
}

#[derive(Clone, Debug)]
pub struct ServeOptions {
    /// The receiver's directory: `tokens` and `machines/`.
    pub dir: PathBuf,
    pub listen: SocketAddr,
    /// The most bytes one machine's copy may hold ([`DEFAULT_MAX_BYTES`]).
    pub max_bytes: u64,
}

impl ServeOptions {
    /// `dir` on the default loopback address, without TLS, with the default
    /// cap.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            listen: DEFAULT_LISTEN.parse().expect("the default address parses"),
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

/// Who is connected: in all, and, not yet authenticated, from each address.
#[derive(Default)]
struct Admission {
    open: usize,
    viewers: usize,
    search_connections: usize,
    per_ip: HashMap<IpAddr, usize>,
}

struct Shared {
    receiver: Receiver,
    wake: WakeWriter,
    tokens: Authenticator,
    limits: Limits,
    admission: Mutex<Admission>,
    viewer: Option<Arc<semon_sessions::Viewer>>,
    search: Option<SearchApi>,
}

impl Shared {
    fn admission(&self) -> std::sync::MutexGuard<'_, Admission> {
        self.admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// A connection's place under the limits, given back when it is dropped.
struct Slot {
    shared: Arc<Shared>,
    /// The address it counts against, until it authenticates.
    ip: Option<IpAddr>,
    viewer: bool,
    search: bool,
}

fn release_ip(admission: &mut Admission, ip: IpAddr) {
    if let Some(count) = admission.per_ip.get_mut(&ip) {
        *count -= 1;
        if *count == 0 {
            admission.per_ip.remove(&ip);
        }
    }
}

impl Slot {
    fn admit(shared: &Arc<Shared>, ip: IpAddr) -> Option<Self> {
        let ip = ip_key(ip);
        let mut admission = shared.admission();
        let from_ip = admission.per_ip.get(&ip).copied().unwrap_or(0);
        if admission.open >= shared.limits.connections
            || from_ip >= shared.limits.connections_per_ip
        {
            return None;
        }
        admission.open += 1;
        admission.per_ip.insert(ip, from_ip + 1);
        Some(Self {
            shared: Arc::clone(shared),
            ip: Some(ip),
            viewer: false,
            search: false,
        })
    }

    // Browser work must not consume the unauthenticated share of one tunnel
    // address. Four Viewer requests may run, leaving the remaining total for push.
    fn admit_viewer(&mut self) -> bool {
        let mut admission = self.shared.admission();
        if admission.viewers >= 4 {
            return false;
        }
        admission.viewers += 1;
        self.viewer = true;
        if let Some(ip) = self.ip.take() {
            release_ip(&mut admission, ip);
        }
        true
    }

    fn admit_search(&mut self) -> bool {
        let mut admission = self.shared.admission();
        if admission.search_connections >= self.shared.limits.search_connections {
            return false;
        }
        admission.search_connections += 1;
        self.search = true;
        true
    }

    /// A request on this connection passed the token check: from now on it
    /// counts in the total only, not against its address.
    fn authenticated(&mut self) {
        if let Some(ip) = self.ip.take() {
            release_ip(&mut self.shared.admission(), ip);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut admission = self.shared.admission();
        admission.open = admission.open.saturating_sub(1);
        if self.viewer {
            admission.viewers -= 1;
        }
        if self.search {
            admission.search_connections -= 1;
        }
        if let Some(ip) = self.ip.take() {
            release_ip(&mut admission, ip);
        }
    }
}

/// A bound receiver, ready to [`Server::run`].
pub struct Server {
    listener: TcpListener,
    credential_count: usize,
    receiver: Receiver,
    tokens: Authenticator,
    limits: Limits,
    viewer: Option<Arc<semon_sessions::Viewer>>,
    search: Option<SearchApi>,
}

impl Server {
    /// Checks the options and the directory (created 0700 when missing; an
    /// existing one others can read is refused), and binds.
    pub fn bind(options: &ServeOptions) -> Result<Self, String> {
        let dir = &options.dir;
        crate::simple_pair::initialize(dir)?;
        let tokens = Authenticator::open(dir)?;
        let credential_count = tokens.count()?;
        let listener = TcpListener::bind(options.listen)
            .map_err(|error| format!("cannot listen on {}: {error}", options.listen))?;
        Ok(Self {
            listener,
            credential_count,
            receiver: Receiver::new(dir.clone())
                .map_err(|error| error.to_string())?
                .with_max_bytes(options.max_bytes),
            tokens,
            limits: Limits::default(),
            viewer: None,
            search: None,
        })
    }

    /// Attach the existing Viewer handler to this listener.
    pub fn with_viewer(mut self, viewer: semon_sessions::Viewer) -> Result<Self, String> {
        self.viewer = Some(Arc::new(viewer));
        Ok(self)
    }

    /// Enables private owner-log push and API routes on this listener.
    pub fn with_owner_log(mut self, config: &std::path::Path) -> Result<Self, String> {
        self.receiver.owner_log = Some(OwnerLogStore::open(config)?);
        Ok(self)
    }

    /// Enables the Bearer-authenticated search API and MCP routes on this listener.
    pub fn with_search(mut self, config: &std::path::Path) -> Result<Self, String> {
        self.search = Some(SearchApi::load(config)?);
        Ok(self)
    }

    /// Other limits than the defaults (tests use short ones), with any
    /// zero raised to the least usable value ([`Limits::clamped`]).
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits.clamped();
        self
    }

    /// The fence shared by this receiver and its Viewer's rebuilds.
    pub fn received_custody(&self) -> Arc<semon_sessions::ReceivedCustody> {
        self.receiver.received_custody()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Plain HTTP; HTTPS terminates at the proxy.
    pub fn scheme(&self) -> &'static str {
        "http"
    }

    /// Number of configured credentials observed at startup.
    pub fn tokens(&self) -> usize {
        self.credential_count
    }

    /// Serves until the process ends.
    pub fn run(self) -> Result<(), String> {
        let shared = Arc::new(Shared {
            receiver: self.receiver,
            wake: WakeWriter::new(),
            tokens: self.tokens,
            limits: self.limits,
            admission: Mutex::new(Admission::default()),
            viewer: self.viewer,
            search: self.search,
        });
        for accepted in self.listener.incoming() {
            let socket = match accepted {
                Ok(socket) => socket,
                Err(error) => {
                    // Out of descriptors, or a connection reset before it
                    // was accepted: wait a little and go on.
                    eprintln!("semon receive: accept: {error}");
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let accepted = Instant::now();
            let Ok(peer) = socket.peer_addr() else {
                continue;
            };
            // Over a limit: closed at once, never queued.
            let Some(slot) = Slot::admit(&shared, peer.ip()) else {
                drop(socket);
                continue;
            };
            // The slot is given back when the connection ends, or if its
            // thread can't start.
            let spawned = thread::Builder::new()
                .name("semon-receive".into())
                .spawn(move || {
                    let mut slot = slot;
                    serve_connection(&mut slot, socket, accepted);
                });
            if let Err(error) = spawned {
                eprintln!("semon receive: cannot start a connection thread: {error}");
            }
        }
        Ok(())
    }
}

struct Timed {
    socket: TcpStream,
    deadline: Instant,
    gap: Duration,
}

impl Timed {
    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(remaining.min(self.gap))
    }
}

impl Read for Timed {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let timeout = self.remaining()?;
        self.socket.set_read_timeout(Some(timeout))?;
        self.socket.read(buffer)
    }
}

impl Write for Timed {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let timeout = self.remaining()?;
        self.socket.set_write_timeout(Some(timeout))?;
        self.socket.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// One request's head, as far as the receiver cares.
#[derive(Debug, Default, PartialEq, Eq)]
struct Head {
    header_bytes: usize,
    headers: Vec<(String, String)>,
    method: String,
    target: String,
    content_length: Option<u64>,
    transfer_encoding: bool,
    /// The connection ends after this request.
    close: bool,
    expect_continue: bool,
    /// An `Expect` other than `100-continue`.
    expect_other: bool,
    authorization: Option<String>,
    content_type: Option<String>,
    accept_encoding: Option<String>,
}

/// Why no request head was read.
#[derive(Debug, PartialEq, Eq)]
enum NoHead {
    /// The client closed the connection, or it failed, between requests.
    Closed,
    /// Time ran out; `started` when part of a request had arrived.
    TimedOut { started: bool },
    /// The head is malformed (400), too large (431) or not HTTP/1 (505).
    Refused(u16, &'static str),
}

struct Connection {
    stream: Timed,
    head_only: bool,
    /// Bytes read and not yet used.
    buffer: Vec<u8>,
    limits: Limits,
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

impl Connection {
    /// Reads once, by `deadline`.
    fn read_more(&mut self, deadline: Instant, remaining: usize) -> io::Result<usize> {
        self.stream.deadline = deadline;
        let mut chunk = [0u8; 16 * 1024];
        let bound = remaining.min(chunk.len());
        let read = self.stream.read(&mut chunk[..bound])?;
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(read)
    }

    /// The next request's head. The first request must be in within [`Limits::head`] of `accepted`; a later
    /// one may wait [`Limits::idle`] to start, then has [`Limits::head`].
    fn read_head(&mut self, accepted: Option<Instant>) -> Result<Head, NoHead> {
        let now = Instant::now();
        let wait = now + self.limits.idle;
        let mut deadline = match accepted {
            Some(accepted) => Some(accepted + self.limits.head),
            None if !self.buffer.is_empty() => Some(now + self.limits.head),
            None => None,
        };
        let mut searched = 0;
        loop {
            if let Some(at) = find(&self.buffer[searched..], b"\r\n\r\n") {
                let end = searched + at + 4;
                if end > HEAD_MAX_BYTES {
                    return Err(NoHead::Refused(431, "the request head is too large"));
                }
                let head = parse_head(&self.buffer[..end]);
                self.buffer.drain(..end);
                return head.map_err(|(status, message)| NoHead::Refused(status, message));
            }
            if self.buffer.len() >= HEAD_MAX_BYTES {
                return Err(NoHead::Refused(431, "the request head is too large"));
            }
            searched = self.buffer.len().saturating_sub(3);
            self.stream.deadline = deadline.unwrap_or(wait);
            let mut byte = [0u8; 1];
            let read = self.stream.read(&mut byte);
            if let Ok(1) = read {
                self.buffer.push(byte[0]);
            }
            match read {
                Ok(0) => return Err(NoHead::Closed),
                Ok(_) => {
                    let head = self.limits.head;
                    deadline.get_or_insert_with(|| Instant::now() + head);
                }
                Err(error) if is_timeout(&error) => {
                    return Err(NoHead::TimedOut {
                        started: !self.buffer.is_empty(),
                    });
                }
                Err(_) => return Err(NoHead::Closed),
            }
        }
    }

    /// Exactly `length` body bytes, within [`Limits::body`].
    fn read_body(&mut self, length: usize) -> io::Result<Vec<u8>> {
        self.read_body_until(length, Instant::now() + self.limits.body)
    }
    fn read_body_until(&mut self, length: usize, deadline: Instant) -> io::Result<Vec<u8>> {
        while self.buffer.len() < length {
            if self.read_more(deadline, length - self.buffer.len())? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        let rest = self.buffer.split_off(length);
        Ok(std::mem::replace(&mut self.buffer, rest))
    }

    /// Writes `bytes`, within [`Limits::write`].
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.deadline = Instant::now() + self.limits.write;
        self.stream.write_all(bytes)?;
        self.stream.flush()
    }

    fn respond(
        &mut self,
        status: u16,
        body: &Value,
        close: bool,
        headers: &[(&str, &str)],
    ) -> io::Result<()> {
        self.respond_with_compression(status, body, close, headers, false)
    }

    fn respond_with_compression(
        &mut self,
        status: u16,
        body: &Value,
        close: bool,
        headers: &[(&str, &str)],
        gzip_status: bool,
    ) -> io::Result<()> {
        let body = body.to_string();
        let encoded = if gzip_status && body.len() >= 1024 {
            use flate2::{Compression, write::GzEncoder};
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(body.as_bytes())?;
            let compressed = encoder.finish()?;
            (compressed.len() < body.len()).then_some(compressed)
        } else {
            None
        };
        let wire_body = encoded.as_deref().unwrap_or(body.as_bytes());
        let mut out = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\n",
            reason(status),
            wire_body.len()
        );
        if encoded.is_some() {
            out.push_str("Content-Encoding: gzip\r\nVary: Accept-Encoding\r\n");
        }
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        if close {
            out.push_str("Connection: close\r\n");
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        if !self.head_only {
            bytes.extend_from_slice(wire_body);
        }
        self.send(&bytes)
    }

    /// Answers `status` and closes the connection.
    fn refuse(mut self, status: u16, message: &str, headers: &[(&str, &str)]) {
        let _ = self.respond(status, &json!({"error": message}), true, headers);
        self.close();
    }

    /// Ends the connection: no more writes, then what the
    /// client still sends is read and dropped for [`Limits::linger`], so it
    /// reads the answer before the socket closes rather than a reset.
    fn close(mut self) {
        let linger = self.limits.linger;
        let socket = &mut self.stream.socket;
        let _ = socket.shutdown(Shutdown::Write);
        let deadline = Instant::now() + linger;
        let mut sink = [0u8; 16 * 1024];
        let mut drained = 0;
        while drained < LINGER_BYTES {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || socket.set_read_timeout(Some(remaining)).is_err() {
                break;
            }
            match socket.read(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(read) => drained += read,
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    }
}

/// A header name's characters (RFC 9110 `tchar`).
fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn accepts_gzip(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        value.split(',').any(|coding| {
            let mut parts = coding.trim().split(';');
            let name = parts.next().unwrap_or_default().trim();
            let quality = parts.find_map(|part| {
                let part = part.trim();
                part.strip_prefix("q=").or_else(|| part.strip_prefix("Q="))
            });
            name.eq_ignore_ascii_case("gzip")
                && quality.is_none_or(|q| q.parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0))
        })
    })
}

fn parse_head(bytes: &[u8]) -> Result<Head, (u16, &'static str)> {
    const MALFORMED: (u16, &str) = (400, "the request head is malformed");
    let text = std::str::from_utf8(bytes).map_err(|_| MALFORMED)?;
    if text
        .bytes()
        .any(|byte| (byte < 0x20 && !matches!(byte, b'\r' | b'\n' | b'\t')) || byte == 0x7f)
    {
        return Err(MALFORMED);
    }
    let mut lines = text.split("\r\n");
    let request = lines.next().unwrap_or_default();
    if request.contains(['\r', '\n']) {
        return Err(MALFORMED);
    }
    let header_bytes = bytes.len().saturating_sub(request.len() + 2);
    let mut request = request.split(' ');
    let (Some(method), Some(target), Some(version), None) = (
        request.next(),
        request.next(),
        request.next(),
        request.next(),
    ) else {
        return Err(MALFORMED);
    };
    if method.is_empty() || !method.bytes().all(is_token_byte) || target.is_empty() {
        return Err(MALFORMED);
    }
    let http10 = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ if version.starts_with("HTTP/") => {
            return Err((505, "only HTTP/1.1 is served"));
        }
        _ => return Err(MALFORMED),
    };
    let mut head = Head {
        header_bytes,
        method: method.to_owned(),
        target: target.to_owned(),
        ..Head::default()
    };
    let mut keep_alive = false;
    let mut count = 0;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_HEADERS {
            return Err((431, "too many request headers"));
        }
        // Bare carriage returns and line feeds, and obsolete line folding,
        // are refused.
        if line.contains(['\r', '\n']) || line.starts_with([' ', '\t']) {
            return Err(MALFORMED);
        }
        let (name, value) = line.split_once(':').ok_or(MALFORMED)?;
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return Err(MALFORMED);
        }
        let value = value.trim_matches([' ', '\t']);
        head.headers.push((name.to_owned(), value.to_owned()));
        match name.to_ascii_lowercase().as_str() {
            "content-length" => {
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(MALFORMED);
                }
                let length = value.parse::<u64>().map_err(|_| MALFORMED)?;
                if head.content_length.is_some_and(|known| known != length) {
                    return Err(MALFORMED);
                }
                head.content_length = Some(length);
            }
            "transfer-encoding" => head.transfer_encoding = true,
            "connection" => {
                for option in value.split(',').map(str::trim) {
                    if option.eq_ignore_ascii_case("close") {
                        head.close = true;
                    } else if option.eq_ignore_ascii_case("keep-alive") {
                        keep_alive = true;
                    }
                }
            }
            "expect" => {
                if value.eq_ignore_ascii_case("100-continue") {
                    head.expect_continue = true;
                } else {
                    head.expect_other = true;
                }
            }
            "content-type" => {
                if head.content_type.is_some() {
                    return Err(MALFORMED);
                }
                head.content_type = Some(value.to_owned());
            }
            "accept-encoding" => {
                let target = head.accept_encoding.get_or_insert_with(String::new);
                if !target.is_empty() {
                    target.push(',');
                }
                target.push_str(value);
            }
            "authorization" => {
                if head.authorization.is_some() {
                    return Err(MALFORMED);
                }
                head.authorization = Some(value.to_owned());
            }
            _ => {}
        }
    }
    if http10 && !keep_alive {
        head.close = true;
    }
    Ok(head)
}

fn serve_connection(slot: &mut Slot, socket: TcpStream, accepted: Instant) {
    let owner = Arc::clone(&slot.shared);
    let shared = &*owner;
    let _ = socket.set_nodelay(true);
    let limits = shared.limits;
    let timed = Timed {
        socket,
        deadline: accepted + limits.head,
        gap: limits.gap,
    };
    let mut connection = Connection {
        stream: timed,
        head_only: false,
        buffer: Vec::new(),
        limits,
    };
    let mut first = Some(accepted);
    loop {
        let head = match connection.read_head(first.take()) {
            Ok(head) => head,
            Err(NoHead::Refused(status, message)) => {
                return connection.refuse(status, message, &[]);
            }
            Err(NoHead::TimedOut { started: true }) => {
                return connection.refuse(408, "the request took too long", &[]);
            }
            Err(NoHead::TimedOut { started: false } | NoHead::Closed) => {
                return connection.close();
            }
        };
        if head.target != "/v1/pair"
            && head.target != "/v1/unpair"
            && !head.target.starts_with("/v1/push/")
            && !head.target.starts_with("/v1/manage/")
            && !owner_log_api::matches(&head.target)
            && !search_api::matches(&head.target)
            && let Some(viewer) = &shared.viewer
        {
            if !slot.admit_viewer() {
                return connection.refuse(503, "request refused", &[]);
            }
            return serve_viewer(viewer, connection, head);
        }
        connection.head_only = head.method == "HEAD";
        match answer(shared, slot, &mut connection, &head) {
            Next::Continue if !head.close => {}
            Next::Continue | Next::Close => return connection.close(),
            Next::Refuse(status, message, headers) => {
                if head.target != crate::manage::ROUTE {
                    log_refusal(&head, status);
                }
                return connection.refuse(status, message, headers);
            }
        }
    }
}

// The receiver parser reads exactly through the head, leaving the body on the
// socket. tiny_http retains the Viewer's body framing and response behavior.
fn serve_viewer(viewer: &semon_sessions::Viewer, mut connection: Connection, head: Head) {
    let timed = &mut connection.stream;
    let Ok(writer) = timed.socket.try_clone() else {
        return;
    };
    let _ = timed.socket.set_read_timeout(Some(connection.limits.gap));
    let _ = writer.set_write_timeout(Some(connection.limits.write));
    let peer = timed.socket.peer_addr().ok();
    let Ok(reader) = timed.socket.try_clone() else {
        return;
    };
    let Ok(method) = head.method.parse::<tiny_http::Method>() else {
        return;
    };
    let Ok(mut headers) = head
        .headers
        .into_iter()
        .map(|(name, value)| tiny_http::Header::from_bytes(name, value))
        .collect::<Result<Vec<_>, _>>()
    else {
        return;
    };
    headers.retain(|h| !h.field.equiv("Connection"));
    headers.push(tiny_http::Header::from_bytes("Connection", "close").unwrap());
    if let Ok(request) = tiny_http::new_request(
        false,
        method,
        head.target,
        tiny_http::HTTPVersion(1, 1),
        headers,
        peer,
        reader,
        writer,
    ) {
        viewer.handle_received(request);
    }
}

enum Next {
    /// Answered: read the next request unless this one closes.
    Continue,
    /// The connection can't go on (its body was cut short, or the answer
    /// couldn't be written).
    Close,
    /// Answer this and close, the body unread.
    Refuse(u16, &'static str, &'static [(&'static str, &'static str)]),
}

// Use only fixed route labels: an unknown target can contain secrets or control bytes.
fn log_refusal(head: &Head, status: u16) {
    let endpoint = match head.target.as_str() {
        "/v1/pair" => "/v1/pair",
        "/v1/unpair" => "/v1/unpair",
        "/v1/push/append" => "/v1/push/append",
        "/v1/push/facts" => "/v1/push/facts",
        "/v1/push/magpie-cache-receipts" => "/v1/push/magpie-cache-receipts",
        "/v1/push/owner-log" => "/v1/push/owner-log",
        "/v1/push/status" => "/v1/push/status",
        target if owner_log_api::matches(target) => "/api/owner-log",
        target => SearchRoute::from_target(target).map_or("unknown", SearchRoute::label),
    };
    let reason = match status {
        401 if head.authorization.is_none() => "missing_token",
        401 => "unknown_token",
        404 => "unknown_endpoint",
        403 if head.target == "/v1/pair" || head.target == "/v1/unpair" => "pairing_refused",
        _ => "request_refused",
    };
    eprintln!("semon receive: endpoint={endpoint} status={status} reason={reason}");
}

fn authority_refusal() -> Next {
    Next::Refuse(401, "request refused", &[("WWW-Authenticate", "Bearer")])
}
fn answer_pair(shared: &Shared, slot: &mut Slot, connection: &mut Connection, head: &Head) -> Next {
    let refused = || Next::Refuse(403, "pairing refused", &[]);
    if (head.target == "/v1/pair" && head.authorization.is_some())
        || head.method != "POST"
        || head.transfer_encoding
        || head.expect_other
    {
        return refused();
    }
    let Some(length) = head.content_length.filter(|n| *n <= 8192) else {
        return refused();
    };
    if head.expect_continue && connection.send(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
        return Next::Close;
    }
    let Ok(body) = connection.read_body(length as usize) else {
        return refused();
    };
    let Ok(now) = crate::simple_pair::now() else {
        return refused();
    };
    let reply = if head.target == "/v1/pair" {
        let Ok(reply) = shared.tokens.registry().pair(&body, now) else {
            return refused();
        };
        serde_json::to_value(&reply).expect("pair response serializes")
    } else {
        if shared
            .tokens
            .registry()
            .unpair(head.authorization.as_deref(), now)
            .is_err()
        {
            return authority_refusal();
        }
        json!({"version": 1})
    };
    slot.authenticated();
    match connection.respond(200, &reply, head.close, &[]) {
        Ok(()) => Next::Continue,
        Err(_) => Next::Close,
    }
}

/// Checks a request in order (endpoint, framing, token, method, size) and,
/// only once all pass, reads its body and answers it.
fn answer_snapshot(
    shared: &Shared,
    slot: &mut Slot,
    connection: &mut Connection,
    head: &Head,
) -> Next {
    let registry = shared.tokens.registry();
    let identity = registry.snapshot_identity(head.authorization.as_deref());
    let id = identity.as_ref().map_or("unknown", |(id, _)| id.as_str());
    let audit = |status| {
        eprintln!(
            "semon receive: endpoint={} snapshot_credential_id={id} status={status}",
            crate::manage::ROUTE
        );
    };
    let mut ingest = || {
        if !matches!(identity.as_ref(), Some((_, false))) {
            return authority_refusal();
        }
        if head.method != "POST" {
            return Next::Refuse(
                405,
                "the snapshot endpoint is POST only",
                &[("Allow", "POST")],
            );
        }
        if head.transfer_encoding
            || !head.content_type.as_deref().is_some_and(|media| {
                let mut parts = media.split(';').map(str::trim);
                parts
                    .next()
                    .is_some_and(|part| part.eq_ignore_ascii_case("application/json"))
                    && parts
                        .next()
                        .is_none_or(|part| part.eq_ignore_ascii_case("charset=utf-8"))
                    && parts.next().is_none()
            })
            || head.headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("content-encoding")
                    && !value.eq_ignore_ascii_case("identity")
            })
        {
            return Next::Refuse(
                415,
                "expected uncompressed application/json with Content-Length",
                &[],
            );
        }
        let Some(length) = head.content_length else {
            return Next::Refuse(411, "a Content-Length is required", &[]);
        };
        if length > crate::manage::LIMIT as u64 {
            return Next::Refuse(413, "the body is over the 256 KiB limit", &[]);
        }
        if head.expect_other {
            return Next::Refuse(417, "only Expect: 100-continue is understood", &[]);
        }
        slot.authenticated();
        if head.expect_continue && connection.send(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
            return Next::Close;
        }
        let body = match connection.read_body(length as usize) {
            Ok(body) => zeroize::Zeroizing::new(body),
            Err(error) if is_timeout(&error) => {
                return Next::Refuse(408, "the request took too long", &[]);
            }
            Err(_) => return Next::Close,
        };
        let now = crate::manage::now();
        let Ok((generation, snapshot)) = crate::manage::validate(&body, now) else {
            return Next::Refuse(400, "invalid snapshot", &[]);
        };
        if crate::manage::append(registry.dir(), id.to_owned(), now, generation, snapshot).is_err()
        {
            return Next::Refuse(503, "snapshot storage unavailable", &[]);
        }
        audit(204);
        let close = if head.close {
            "Connection: close\r\n"
        } else {
            ""
        };
        let response = format!(
            "HTTP/1.1 204 {}\r\nCache-Control: no-store\r\n{close}\r\n",
            reason(204)
        );
        if connection.send(response.as_bytes()).is_err() {
            return Next::Close;
        }
        Next::Continue
    };
    let result = ingest();
    if let Next::Refuse(status, _, _) = result {
        audit(status);
    }
    result
}

fn answer(shared: &Shared, slot: &mut Slot, connection: &mut Connection, head: &Head) -> Next {
    if let Some(route) = SearchRoute::from_target(&head.target) {
        return answer_search(shared.search.as_ref(), slot, connection, head, route);
    }
    if owner_log_api::matches(&head.target) {
        return answer_owner_log(shared, slot, connection, head);
    }
    if head.target == "/v1/pair" || head.target == "/v1/unpair" {
        return answer_pair(shared, slot, connection, head);
    }
    if head.target == crate::manage::ROUTE {
        return answer_snapshot(shared, slot, connection, head);
    }
    let Some(endpoint) = Endpoint::from_path(&head.target) else {
        return Next::Refuse(404, "unknown endpoint", &[]);
    };
    if endpoint == Endpoint::PushOwnerLog && shared.receiver.owner_log.is_none() {
        return Next::Refuse(404, "unknown endpoint", &[]);
    }
    if head.transfer_encoding {
        return Next::Refuse(
            411,
            "a Content-Length is required; chunked bodies are not accepted",
            &[],
        );
    }
    if head.expect_other {
        return Next::Refuse(417, "only Expect: 100-continue is understood", &[]);
    }
    let Some(machine) = shared
        .tokens
        .registry()
        .authenticate(head.authorization.as_deref())
    else {
        return authority_refusal();
    };
    if endpoint == Endpoint::PushOwnerLog
        && shared
            .receiver
            .owner_log
            .as_ref()
            .is_some_and(|store| !store.permits_machine(&machine))
    {
        return Next::Refuse(403, "owner-log push refused", &[]);
    }
    if head.method != "POST" {
        return Next::Refuse(405, "the push protocol is POST only", &[("Allow", "POST")]);
    }
    let Some(length) = head.content_length else {
        return Next::Refuse(411, "a Content-Length is required", &[]);
    };
    slot.authenticated();
    if endpoint == Endpoint::MagpieCacheReceipts
        && length > semon_sessions::MAGPIE_CACHE_RECEIPTS_MAX_BYTES as u64
    {
        return Next::Refuse(400, "Magpie cache receipts exceed the 4 MiB limit", &[]);
    }
    if length > MAX_BODY_BYTES as u64 {
        return Next::Refuse(413, "the body is over the 6 MiB limit", &[]);
    }
    if head.expect_continue && connection.send(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
        return Next::Close;
    }
    let body = match connection.read_body(length as usize) {
        Ok(body) => body,
        Err(error) if is_timeout(&error) => {
            return Next::Refuse(408, "the request took too long", &[]);
        }
        Err(_) => return Next::Close,
    };
    let reply = shared.receiver.handle(&machine, endpoint, &body);
    if reply.status == 200 {
        match endpoint {
            Endpoint::Append
            | Endpoint::Facts
            | Endpoint::MagpieCacheReceipts
            | Endpoint::AntigravityTelemetry => shared.wake.bump_sessions(shared.receiver.dir()),
            Endpoint::T3Telemetry => shared.wake.bump_t3(shared.receiver.dir()),
            Endpoint::Status | Endpoint::PushOwnerLog => {}
        }
    }
    if endpoint != Endpoint::PushOwnerLog
        && let Some(viewer) = &shared.viewer
    {
        viewer.record_push_storage(
            &machine,
            reply.status,
            reply.body["code"].as_str(),
            matches!(
                endpoint,
                Endpoint::Append
                    | Endpoint::Facts
                    | Endpoint::T3Telemetry
                    | Endpoint::AntigravityTelemetry
                    | Endpoint::MagpieCacheReceipts
            ),
        );
    }
    let rebuilding = reply.status == 503 && reply.body["code"] == crate::wire::RECEIVER_REBUILDING;
    let headers: &[(&str, &str)] = if rebuilding {
        &[("Retry-After", "60")]
    } else {
        if reply.status >= 500 {
            eprintln!("semon receive: {machine}: {}", reply.body);
        } else if reply.status >= 400 {
            log_refusal(head, reply.status);
        }
        &[]
    };
    let gzip = endpoint == Endpoint::Status
        && reply.status == 200
        && accepts_gzip(head.accept_encoding.as_deref());
    match connection.respond_with_compression(reply.status, &reply.body, head.close, headers, gzip)
    {
        Ok(()) => Next::Continue,
        Err(_) => Next::Close,
    }
}

fn answer_search(
    api: Option<&SearchApi>,
    slot: &mut Slot,
    connection: &mut Connection,
    head: &Head,
    route: SearchRoute,
) -> Next {
    let Some(api) = api else {
        return Next::Refuse(404, "unknown endpoint", &[]);
    };
    let Some(token) = api.authenticate(head.authorization.as_deref()) else {
        return authority_refusal();
    };
    slot.authenticated();
    if !slot.admit_search() {
        // Over-capacity callers must not hold total slots while draining a
        // body that was never admitted.
        connection.limits.linger = Duration::ZERO;
        return Next::Refuse(503, "search is busy", &[("Retry-After", "1")]);
    }
    if !api.take_request(token) {
        return Next::Refuse(429, "search rate limit exceeded", &[("Retry-After", "1")]);
    }
    if head.target.len() > search_api::TARGET_LIMIT {
        return Next::Refuse(414, "search request target exceeds 4 KiB", &[]);
    }
    if head.header_bytes > search_api::HEADER_LIMIT {
        return Next::Refuse(431, "search request headers exceed 8 KiB", &[]);
    }
    let response = match route {
        SearchRoute::Search => {
            if head.expect_other {
                return Next::Refuse(417, "only Expect: 100-continue is understood", &[]);
            }
            if head.method != "GET" {
                return Next::Refuse(405, "search requires GET", &[("Allow", "GET")]);
            }
            if head.transfer_encoding
                || head.content_length.unwrap_or(0) != 0
                || head.expect_continue
            {
                return Next::Refuse(400, "search GET does not accept a body", &[]);
            }
            match api.http_search(token, &head.target) {
                Ok(value) => value,
                Err((status, message)) => return Next::Refuse(status, message, &[]),
            }
        }
        SearchRoute::Mcp => {
            if head.method != "POST" {
                return Next::Refuse(405, "MCP requires POST", &[("Allow", "POST")]);
            }
            let Some(length) = head.content_length.filter(|_| !head.transfer_encoding) else {
                return Next::Refuse(411, "MCP requires a Content-Length", &[]);
            };
            if length > search_api::BODY_LIMIT {
                return Next::Refuse(413, "MCP body exceeds 64 KiB", &[]);
            }
            if head.expect_other {
                return Next::Refuse(417, "only Expect: 100-continue is understood", &[]);
            }
            if head.expect_continue && connection.send(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
                return Next::Close;
            }
            let body = match connection.read_body(length as usize) {
                Ok(body) => body,
                Err(error) if is_timeout(&error) => {
                    return Next::Refuse(408, "the request took too long", &[]);
                }
                Err(_) => return Next::Close,
            };
            api.mcp(token, &body)
        }
    };
    // Search connections end with their response so idle clients do not hold
    // admission slots while waiting to send another request.
    let _ = connection.respond(200, &response, true, &[]);
    Next::Close
}

fn answer_owner_log(
    shared: &Shared,
    slot: &mut Slot,
    connection: &mut Connection,
    head: &Head,
) -> Next {
    let Some(store) = &shared.receiver.owner_log else {
        return Next::Refuse(404, "unknown endpoint", &[]);
    };
    let request = match owner_log_api::Request::authorize(
        store,
        &head.method,
        &head.target,
        head.authorization.as_deref(),
    ) {
        Ok(request) => request,
        Err((401, _)) => return authority_refusal(),
        Err((status, message)) => return Next::Refuse(status, message, &[]),
    };
    if head.transfer_encoding {
        return Next::Refuse(
            411,
            "a Content-Length is required; chunked bodies are not accepted",
            &[],
        );
    }
    if head.expect_other {
        return Next::Refuse(417, "only Expect: 100-continue is understood", &[]);
    }
    let body = if request.has_body() {
        let Some(length) = head.content_length else {
            return Next::Refuse(411, "a Content-Length is required", &[]);
        };
        if length > owner_log_api::PRIVACY_BODY_LIMIT {
            return Next::Refuse(413, "owner-log privacy body exceeds 4 KiB", &[]);
        }
        slot.authenticated();
        if head.expect_continue && connection.send(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
            return Next::Close;
        }
        match connection.read_body(length as usize) {
            Ok(body) => body,
            Err(error) if is_timeout(&error) => {
                return Next::Refuse(408, "the request took too long", &[]);
            }
            Err(_) => return Next::Close,
        }
    } else {
        if head.content_length.unwrap_or(0) != 0 || head.expect_continue {
            return Next::Refuse(400, "owner-log GET does not accept a body", &[]);
        }
        slot.authenticated();
        Vec::new()
    };
    match request.answer(store, &body) {
        Ok(reply) => match connection.respond(reply.status, &reply.body, head.close, &[]) {
            Ok(()) => Next::Continue,
            Err(_) => Next::Close,
        },
        Err((status, message)) => Next::Refuse(status, message, &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn owner_log_rejects_public_and_symlinked_configuration() {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
            time::SystemTime,
        };

        let nonce = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("semon-owner-config-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("owner-log.json");
        let config =
            json!({"store_path":dir.join("owner-log.sqlite3"),"allowed_machines":[],"tokens":[]});
        fs::write(&path, config.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(OwnerLogStore::open(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let link = dir.join("link.json");
        symlink(&path, &link).unwrap();
        assert!(OwnerLogStore::open(&link).is_err());
        assert!(OwnerLogStore::open(&path).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_successful_pushes_advance_the_wake_file() {
        use crate::{
            receiver::{WAKE_FILE, WakeSignal},
            simple_pair,
            wire::{Append, T3_TELEMETRY_VERSION, T3TelemetryPush, base64_encode, head_sha256},
        };

        let dir = std::env::temp_dir().join(format!("semon-serve-wake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut options = ServeOptions::new(&dir);
        options.listen.set_port(0);
        let server = Server::bind(&options).unwrap();
        let now = simple_pair::now().unwrap();
        let pair = |machine_id: &str| {
            let (code, _) = simple_pair::issue(&dir, now).unwrap();
            let body = serde_json::to_vec(&simple_pair::Request {
                version: 1,
                code: crate::pairing::display_code(&code).expose().into(),
                machine_id: machine_id.into(),
                hostname: "fixture".into(),
            })
            .unwrap();
            simple_pair::pair(&dir, &body, now).unwrap().token
        };
        let first = format!("machine-{}", "a".repeat(16));
        let second = format!("machine-{}", "b".repeat(16));
        let token = pair(&first);
        let second_token = pair(&second);
        let address = server.local_addr().unwrap();
        let shared = Arc::new(Shared {
            receiver: server.receiver,
            wake: WakeWriter::new(),
            tokens: server.tokens,
            limits: server.limits,
            admission: Mutex::new(Admission::default()),
            viewer: None,
            search: None,
        });
        let post_as = |token: &str, route: &str, body: &str| {
            thread::scope(|scope| {
                scope.spawn(|| {
                    let (socket, peer) = server.listener.accept().unwrap();
                    let mut slot = Slot::admit(&shared, peer.ip()).unwrap();
                    serve_connection(&mut slot, socket, Instant::now());
                });
                let mut stream = TcpStream::connect(address).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                write!(
                    stream,
                    "POST /v1/push/{route} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.shutdown(Shutdown::Write).unwrap();
                let mut reply = String::new();
                stream.read_to_string(&mut reply).unwrap();
                reply.lines().next().unwrap().to_owned()
            })
        };
        let post = |route, body| post_as(&token, route, body);
        let wake = dir.join(WAKE_FILE);
        let append = serde_json::to_string(&Append {
            redactor_version: crate::redact::VERSION,
            relocation: None,
            root: "claude".into(),
            path: "projects/-work/test.jsonl".into(),
            offset: 0,
            head_sha256: head_sha256(b"{}\n"),
            bytes: base64_encode(b"{}\n"),
            replace: false,
            generation: None,
        })
        .unwrap();
        let telemetry = serde_json::to_string(&T3TelemetryPush {
            version: T3_TELEMETRY_VERSION,
            observed_at_ms: 1,
            snapshot: Default::default(),
        })
        .unwrap();
        assert!(post("append", "{").starts_with("HTTP/1.1 400 "));
        assert!(!wake.exists());
        assert!(post("append", &append).starts_with("HTTP/1.1 200 "));
        let before = std::fs::read(&wake).unwrap();
        let initial: WakeSignal = serde_json::from_slice(&before).unwrap();
        assert_eq!((initial.sessions, initial.t3), (1, 0));
        assert!(post("append", &append).starts_with("HTTP/1.1 409 "));
        assert!(post("t3-telemetry", "{").starts_with("HTTP/1.1 400 "));
        assert_eq!(std::fs::read(&wake).unwrap(), before);
        assert!(post("t3-telemetry", &telemetry).starts_with("HTTP/1.1 200 "));
        let next: WakeSignal = serde_json::from_slice(&std::fs::read(&wake).unwrap()).unwrap();
        assert_eq!(next, WakeSignal { t3: 1, ..initial });
        assert!(post("magpie-cache-receipts", "{").starts_with("HTTP/1.1 400 "));
        assert_eq!(
            serde_json::from_slice::<WakeSignal>(&std::fs::read(&wake).unwrap()).unwrap(),
            next,
        );
        assert!(
            post(
                "magpie-cache-receipts",
                r#"{"version":1,"pairs":{"session":["response"]}}"#
            )
            .starts_with("HTTP/1.1 200 ")
        );
        let next: WakeSignal = serde_json::from_slice(&std::fs::read(&wake).unwrap()).unwrap();
        assert_eq!(
            next,
            WakeSignal {
                sessions: 2,
                t3: 1,
                ..initial
            }
        );

        let route = "antigravity-telemetry";
        let mut antigravity = crate::receiver::tests::antigravity_fixture();
        let body = antigravity.to_string();
        assert!(post_as("invalid-fixture-token", route, &body).starts_with("HTTP/1.1 401 "));
        antigravity["message"] = json!("synthetic body");
        let body = antigravity.to_string();
        assert!(post(route, &body).starts_with("HTTP/1.1 400 "));
        antigravity.as_object_mut().unwrap().remove("message");
        assert_eq!(
            serde_json::from_slice::<WakeSignal>(&std::fs::read(&wake).unwrap()).unwrap(),
            next,
        );
        let body = antigravity.to_string();
        assert!(post_as(&second_token, route, &body).starts_with("HTTP/1.1 200 "));
        let second_db = shared
            .receiver
            .machine_dir(&second)
            .join(semon_sessions::ANTIGRAVITY_TELEMETRY_DIR)
            .join(semon_sessions::ANTIGRAVITY_TELEMETRY_DB);
        let before = std::fs::read(&second_db).unwrap();
        antigravity["runs"][0]["selected_model"] = json!("other-model");
        antigravity["transcript_steps"][0]["input_tokens"] = json!(321);
        let body = antigravity.to_string();
        assert!(post(route, &body).starts_with("HTTP/1.1 200 "));
        assert_eq!(std::fs::read(second_db).unwrap(), before);
        let first_db = shared
            .receiver
            .machine_dir(&first)
            .join(semon_sessions::ANTIGRAVITY_TELEMETRY_DIR)
            .join(semon_sessions::ANTIGRAVITY_TELEMETRY_DB);
        assert_ne!(std::fs::read(first_db).unwrap(), before);
        let next = WakeSignal {
            sessions: 4,
            t3: 1,
            ..initial
        };
        assert_eq!(
            serde_json::from_slice::<WakeSignal>(&std::fs::read(&wake).unwrap()).unwrap(),
            next,
        );

        // Failure to create the temporary wake file leaves the HTTP ack intact.
        std::fs::create_dir(dir.join(".materialize.wake.tmp")).unwrap();
        assert!(
            post(
                "facts",
                &serde_json::to_string(&semon_sessions::Facts::default()).unwrap()
            )
            .starts_with("HTTP/1.1 200 ")
        );
        assert_eq!(
            serde_json::from_slice::<WakeSignal>(&std::fs::read(&wake).unwrap()).unwrap(),
            next,
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_head_is_parsed_strictly() {
        let head = parse_head(
            b"POST /v1/push/append HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer abc\r\nContent-Length: 12\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.target, "/v1/push/append");
        assert_eq!(head.content_length, Some(12));
        assert_eq!(head.authorization.as_deref(), Some("Bearer abc"));
        assert!(head.close);
        assert!(
            parse_head(b"POST / HTTP/1.0\r\n\r\n").unwrap().close,
            "HTTP/1.0 closes by default"
        );
        let bad: [&[u8]; 12] = [
            b"POST /\r\n\r\n",
            b"POST  / HTTP/1.1\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: +5\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n",
            b"POST / HTTP/1.1\r\nBad Name: 1\r\n\r\n",
            b"POST / HTTP/1.1\r\nA: 1\r\n folded\r\n\r\n",
            b"POST / HTTP/1.1\r\nA: 1\nB: 2\r\n\r\n",
            b"POST / HTTP/1.1\r\nA: \x01\r\n\r\n",
            b"POST / HTTP/1.1\r\nAuthorization: a\r\nAuthorization: b\r\n\r\n",
            b"POST / HTTP/1.1\r\n\xff: 1\r\n\r\n",
            b"POST / HTTP/1.1\r\nA: 1\rB: 2\r\n\r\n",
            b"POST /\r HTTP/1.1\r\n\r\n",
        ];
        for bad in bad {
            assert_eq!(
                parse_head(bad).map(|_| ()).unwrap_err().0,
                400,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(parse_head(b"POST / HTTP/2.0\r\n\r\n").unwrap_err().0, 505);
        let many: String = (0..=MAX_HEADERS).map(|n| format!("X-{n}: 1\r\n")).collect();
        let many = format!("POST / HTTP/1.1\r\n{many}\r\n");
        assert_eq!(parse_head(many.as_bytes()).unwrap_err().0, 431);
    }

    #[test]
    fn an_ipv6_peer_counts_by_its_64() {
        let key = |text: &str| ip_key(text.parse().unwrap());
        assert_eq!(key("2001:db8::1"), key("2001:db8::ffff:ffff:1"));
        assert_eq!(key("2001:db8::1"), key("2001:db8:0:0:1234::"));
        assert_ne!(key("2001:db8::1"), key("2001:db8:0:1::1"));
        assert_eq!(key("::ffff:192.0.2.7"), key("192.0.2.7"));
        assert_ne!(key("192.0.2.7"), key("192.0.2.8"));
    }

    #[test]
    fn zero_limits_are_raised_to_usable_ones() {
        let zero = Limits {
            connections: 0,
            connections_per_ip: 0,
            search_connections: 0,
            head: Duration::ZERO,
            idle: Duration::ZERO,
            gap: Duration::ZERO,
            body: Duration::ZERO,
            write: Duration::ZERO,
            linger: Duration::ZERO,
        }
        .clamped();
        assert_eq!(zero.connections, 1);
        assert_eq!(zero.connections_per_ip, 1);
        assert_eq!(zero.search_connections, 1);
        for duration in [zero.head, zero.idle, zero.gap, zero.body, zero.write] {
            assert!(!duration.is_zero());
        }
        assert_eq!(Limits::default().clamped(), Limits::default());
    }

    #[test]
    fn gzip_negotiation_honors_quality_and_is_not_wildcard() {
        assert!(accepts_gzip(Some("gzip")));
        assert!(accepts_gzip(Some("br, gzip;q=0.5")));
        assert!(!accepts_gzip(Some("gzip;q=0")));
        assert!(!accepts_gzip(Some("gzip;q=2")));
        assert!(!accepts_gzip(Some("*")));
        assert!(!accepts_gzip(None));
    }
}
