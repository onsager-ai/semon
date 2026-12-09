//! `semon push`: a client of the push protocol (docs/push-protocol.md).
//! It keeps a receiver's copy of this machine's session logs in step with
//! the originals, appending as they grow, and sends the machine's facts.
//!
//! - Only native input sources are read (`semon_sessions::inputs`), including
//!   compressed history prepared by the bounded private archive reader.
//! - Native log bytes are redacted first ([`redact`]). An opt-in owner log
//!   sends verbatim text to a dedicated, private receiver endpoint.
//! - A JSONL log is sent in complete lines only; its last, incomplete line
//!   waits until it is complete.
//! - Where each file stands is kept in a private state file, so an
//!   interrupted push resumes. One push at a time holds it ([`StateLock`]).
//! - A push, `--watch` included, ends cleanly on a [`Stop`], and its token
//!   can come from memory ([`Credential::Memory`]), so an app can run it
//!   in-process.
//!
//! The receiving side is here too, as the protocol's reference
//! implementation: [`receiver::Receiver`] over a directory, its tokens
//! ([`tokens`]) and `semon receive`'s listener ([`serve`]).

use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt, fs,
    io::{self, Read, Seek, SeekFrom},
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use semon_asi::{Clock, SystemClock};
use semon_sessions::owner_log;
use semon_sessions::{Facts, FactsSource, Input, MagpieRoutingFiles, Options};
use serde::{Deserialize, Serialize};

mod antigravity;
mod archives;
#[cfg(unix)]
pub mod credentials;
#[cfg(unix)]
pub mod enrollment;
mod lock;
mod manage;
mod owner_log_api;
mod owner_log_store;
#[cfg(unix)]
pub mod pairing;
pub mod read_token;
pub mod receiver;
pub use semon_sessions::redact;
mod search_api;
pub use search_api::search_tool_schema;
pub mod serve;
pub mod simple_pair;
mod status;
mod stop;
pub mod tokens;
pub mod wire;

use lock::Hold;
pub use lock::StateLock;
pub use stop::Stop;

use wire::{
    Append, HEAD_BYTES, Length, T3_TELEMETRY_VERSION, T3TelemetryPush, base64_encode, head_sha256,
    sha256_hex,
};

/// A line longer than this is redacted and sent in pieces of this size.
const LINE_CAP: usize = 64 * 1024 * 1024;
/// Whole-file inputs (`*.json`) larger than this are skipped.
const WHOLE_CAP: u64 = 4 * 1024 * 1024;
/// Keep file uploads within the receiver's larger protocol chunk limit.
const UPLOAD_CHUNK_BYTES: usize = 256 * 1024;
/// Allow whole-file requests to finish on slow links; the receiver uses the
/// same 120 s limit.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound how long the CLI waits for work left running after a stop.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// End a watch sweep after one foreground/history scheduling cycle so
/// growing logs get fresh targets while old history continues backfilling.
const WATCH_BATCHES: usize = 4;
/// How often `--watch` looks for new lines, and sends facts.
const PASS_EVERY: Duration = Duration::from_secs(2);
const FACTS_EVERY: Duration = Duration::from_secs(10);
const T3_TELEMETRY_EVERY: Duration = Duration::from_secs(300);
const ANTIGRAVITY_TELEMETRY_EVERY: Duration = Duration::from_secs(1800);

#[cfg(test)]
thread_local! {
    static INPUT_OPENS: std::cell::RefCell<BTreeMap<PathBuf, usize>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

pub type Result<T> = std::result::Result<T, String>;

fn decode_response_body(
    successful_status_ack: bool,
    coding: &str,
    encoded: Vec<u8>,
) -> Result<String> {
    if encoded.len() > receiver::MAX_BODY_BYTES {
        return Err("response exceeds the 6 MiB limit".into());
    }
    let decoded = match coding.to_ascii_lowercase().as_str() {
        "identity" => encoded,
        "gzip" if successful_status_ack => {
            // Read through every member and its trailer before accepting the ACK.
            let decoder = flate2::bufread::MultiGzDecoder::new(encoded.as_slice());
            let mut decoded = Vec::new();
            decoder
                .take((receiver::MAX_BODY_BYTES + 1) as u64)
                .read_to_end(&mut decoded)
                .map_err(|error| error.to_string())?;
            if decoded.len() > receiver::MAX_BODY_BYTES {
                return Err("decoded response exceeds the 6 MiB limit".into());
            }
            decoded
        }
        _ => return Err(format!("unexpected response coding: {coding}")),
    };
    if successful_status_ack {
        if decoded
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            != Some(b'{')
        {
            return Err("expected a JSON object in the status acknowledgment".into());
        }
        #[derive(Deserialize)]
        struct StatusAck {
            #[serde(rename = "confirmed")]
            _confirmed: Vec<wire::SyncTarget>,
        }
        serde_json::from_slice::<StatusAck>(&decoded)
            .map_err(|error| format!("invalid status acknowledgment: {error}"))?;
    }
    String::from_utf8(decoded).map_err(|error| error.to_string())
}

#[derive(Clone, Debug)]
pub struct PushOptions {
    /// The receiver's base URL; requests go to `<url>/v1/push/…`.
    pub url: String,
    pub credential: Credential,
    pub sessions: Options,
    /// Publish typed stream cards to this configured receiver.
    pub stream_cards: bool,
    /// Native T3 projection database to publish separately from facts.
    pub t3_db: Option<PathBuf>,
    /// Opt-in native Antigravity metadata source.
    pub antigravity: Option<semon_sessions::ManagedAntigravitySources>,
    /// Private JSON file selecting the T3 threads for verbatim owner-log push.
    pub owner_log_targets: Option<PathBuf>,
    /// Send redacted Claude Markdown memory from explicitly selected projects.
    pub push_memory: bool,
    /// Project slugs eligible for memory discovery; empty means none.
    pub push_memory_projects: std::collections::BTreeSet<String>,
    /// Restrict discovery to inputs modified at or after this cutoff.
    pub since: Option<Since>,
    /// Average serialized append body rate in KiB/s.
    pub max_rate: Option<NonZeroU64>,
    /// Where to keep the cursor state (0600). A push holds the lock beside
    /// it ([`StateLock`]) while it runs.
    pub state: PathBuf,
}

/// A fixed UTC date or a rolling window evaluated at the start of each sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    Date(chrono::NaiveDate),
    Duration(Duration),
}

impl std::str::FromStr for Since {
    type Err = String;

    fn from_str(value: &str) -> Result<Self> {
        if let Ok(duration) = semon_sessions::parse_duration(value) {
            return Ok(Self::Duration(duration));
        }
        if value.len() == 10
            && let Ok(date) = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            && date.format("%Y-%m-%d").to_string() == value
        {
            return Ok(Self::Date(date));
        }
        Err(format!(
            "invalid --since: {value}; expected YYYY-MM-DD or a duration such as 7d"
        ))
    }
}

impl Since {
    fn cutoff_ns(self, now: SystemTime) -> i128 {
        match self {
            Self::Date(date) => {
                i128::from(date.and_time(chrono::NaiveTime::MIN).and_utc().timestamp())
                    * 1_000_000_000
            }
            Self::Duration(duration) => {
                let now_ns = match now.duration_since(UNIX_EPOCH) {
                    Ok(elapsed) => elapsed.as_nanos() as i128,
                    Err(error) => -(error.duration().as_nanos() as i128),
                };
                now_ns - duration.as_nanos() as i128
            }
        }
    }
}

/// Where a push's bearer token comes from.
#[derive(Clone, Debug)]
pub enum Credential {
    /// A 0600 file, read once when the push starts ([`read_token`]).
    File(PathBuf),
    /// A token an embedding app holds in memory, from its OS credential
    /// store for instance. It is never written to disk.
    Memory(Token),
}

impl Credential {
    fn token(&self) -> Result<Token> {
        match self {
            Self::File(path) => read_token(path).map(Token),
            Self::Memory(token) => Ok(token.clone()),
        }
    }
}

/// A push's bearer token. It leaves this crate only in the `Authorization`
/// header of a request to the receiver: it has no `Display`, its `Debug`
/// shows `Token(<redacted>)`, and nothing here writes it to a file or a log.
/// Its memory is not zeroised when dropped, and the HTTP client keeps its
/// own copy of the header while a request runs.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// A token as a token file holds it: surrounding whitespace is trimmed,
    /// and an empty token, or one with a space or a control character, is
    /// refused.
    pub fn new(token: &str) -> Result<Self> {
        let token = token.trim();
        if usable_token(token) {
            Ok(Self(token.to_owned()))
        } else {
            Err("the token is empty, or holds a space or a control character".to_owned())
        }
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Token(<redacted>)")
    }
}

fn usable_token(token: &str) -> bool {
    !token.is_empty()
        && !token
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
}

/// The default state file for a receiver URL, under the XDG state
/// directory.
pub fn default_state_path(url: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"));
    // Keyed by the URL as a push uses it ([`check_url`]), so spellings of
    // one receiver share one state file and one lock.
    let key = check_url(url).unwrap_or_else(|_| url.to_owned());
    base.join("semon/push")
        .join(format!("{}.json", &sha256_hex(key.as_bytes())[..16]))
}

/// Reads a bearer token from `path`, refusing a file that anyone but its
/// owner can read or write.
pub fn read_token(path: &Path) -> Result<String> {
    let meta = fs::metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "{} is mode {mode:03o}; the token file must be 0600 (chmod 600 it)",
                path.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    let token = fs::read_to_string(path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .trim()
        .to_owned();
    if !usable_token(&token) {
        return Err(format!("{} holds no usable token", path.display()));
    }
    Ok(token)
}

/// Checks the receiver URL: https, or http on a loopback address only, and
/// no query or fragment. Returns it normalised: the scheme and host in
/// lower case, and no trailing slash.
pub fn check_url(url: &str) -> Result<String> {
    let url = url.trim_end_matches('/');
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("{url} is not a URL"))?;
    let scheme = scheme.to_ascii_lowercase();
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let path = &rest[host.len()..];
    let host = host.to_ascii_lowercase();
    let host = host.as_str();
    let normal = format!("{scheme}://{host}{path}");
    let hostname = host
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(host, |(name, _)| name);
    if host.is_empty() || host.contains('@') {
        return Err(format!("{url}: no host, or credentials in the URL"));
    }
    if url.contains(['?', '#']) {
        return Err(format!("{url}: no query or fragment allowed"));
    }
    match scheme.as_str() {
        "https" => Ok(normal),
        "http" if loopback(hostname) => Ok(normal),
        "http" => Err(format!(
            "{url}: plain http is allowed to a loopback address only"
        )),
        _ => Err(format!("{url}: the URL must be https")),
    }
}

/// `localhost`, `[::1]` or any address in 127.0.0.0/8.
fn loopback(host: &str) -> bool {
    host == "localhost"
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FileState {
    /// Bytes of the original acknowledged by the receiver.
    sent: u64,
    #[serde(default)]
    generation: String,
    #[serde(default)]
    confirmed: bool,
    #[serde(default)]
    redacted_head: String,
    /// SHA-256 of the original's first `min(4096, sent)` bytes: a change
    /// means the file was rewritten, and is sent again whole.
    raw_head: String,
    #[serde(default)]
    len: u64,
    #[serde(default)]
    mtime_ns: Option<i128>,
    #[serde(default)]
    dev: u64,
    #[serde(default)]
    ino: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileStat {
    len: u64,
    mtime_ns: Option<i128>,
    dev: u64,
    ino: u64,
}

impl FileStat {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(not(unix))]
        let (dev, ino) = (0, 0);

        Self {
            len: metadata.len(),
            mtime_ns: metadata_mtime_ns(metadata),
            dev,
            ino,
        }
    }
}

impl FileState {
    fn has_stat(&self) -> bool {
        self.mtime_ns.is_some()
    }

    fn matches_stat(&self, stat: FileStat) -> bool {
        self.len == stat.len
            && self.mtime_ns == stat.mtime_ns
            && self.dev == stat.dev
            && self.ino == stat.ino
    }

    fn set_stat(&mut self, stat: FileStat) {
        self.len = stat.len;
        self.mtime_ns = stat.mtime_ns;
        self.dev = stat.dev;
        self.ino = stat.ino;
    }
}

#[cfg(unix)]
fn metadata_mtime_ns(metadata: &fs::Metadata) -> Option<i128> {
    use std::os::unix::fs::MetadataExt;
    Some(i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()))
}

#[cfg(not(unix))]
fn metadata_mtime_ns(metadata: &fs::Metadata) -> Option<i128> {
    use std::time::UNIX_EPOCH;
    let Ok(modified) = metadata.modified() else {
        return None;
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => Some(i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)),
        Err(error) => Some(-i128::try_from(error.duration().as_nanos()).unwrap_or(i128::MAX)),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    version: u32,
    url: String,
    files: BTreeMap<String, FileState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_t3_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    antigravity: Option<antigravity::Cursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_magpie_cache_receipts_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    owner_log_cursors: owner_log::Cursors,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    memory_files: BTreeMap<String, MemoryFileState>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    memory_projects: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_manifest_payload: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_manifest_head_sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MemoryFileState {
    sha256: String,
    #[serde(default)]
    head_sha256: String,
    bytes: u64,
    mtime_ms: u64,
}

/// What one pass sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub files: usize,
    pub bytes: u64,
    pub replaced: usize,
}

enum Answer {
    Ok(Length),
    Conflict(Length),
}

/// Learned only from successful append ACKs, and reset on each Client.
#[repr(u8)]
enum GenerationSupport {
    Unknown,
    Legacy,
    Supported,
}

struct Source {
    path: PathBuf,
    plain: Option<PathBuf>,
    prepared: bool,
}

type HttpFactory = dyn Fn() -> Result<(reqwest::blocking::Client, Token)> + Send + Sync;

pub struct Client {
    url: String,
    http: Arc<HttpFactory>,
    stop: Stop,
    lock: Option<Arc<StateLock>>,
    state_path: PathBuf,
    state: State,
    push_memory: bool,
    push_memory_projects: BTreeSet<String>,
    memory_complete: bool,
    memory_projects_root: PathBuf,
    memory_supported: bool,
    warned_missing_t3_endpoint: bool,
    warned_missing_magpie_endpoint: bool,
    magpie_routing_dir: Option<PathBuf>,
    magpie_routing_files: Option<MagpieRoutingFiles>,
    chunk: usize,
    heads: BTreeMap<String, Vec<u8>>,
    since: Option<Since>,
    max_rate: Option<NonZeroU64>,
    generation_support: AtomicU8,
    progress: Arc<Mutex<status::Progress>>,
    completed_inventory: Option<BTreeSet<String>>,
    committed_inventory: Option<BTreeSet<String>>,
    codex_inventory_filtered: bool,
    archives: archives::Cache,
    sources: BTreeMap<String, Source>,
    catchup_pending: bool,
    #[cfg(test)]
    completed_transports: Arc<std::sync::atomic::AtomicUsize>,
}

/// Bound each upload read and check cancellation before releasing bytes.
struct UploadBody {
    bytes: std::io::Cursor<Vec<u8>>,
    stop: Stop,
}
impl Read for UploadBody {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.stop.is_stopped() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "delivery stopped",
            ));
        }
        let length = output.len().min(16 * 1024);
        self.bytes.read(&mut output[..length])
    }
}

fn append_pacing_delay(rate: NonZeroU64, bytes: usize, started: Instant, now: Instant) -> Duration {
    let budget = Duration::from_secs_f64(bytes as f64 / (rate.get() as f64 * 1024.0));
    budget.saturating_sub(now.saturating_duration_since(started))
}

impl Client {
    pub fn new(options: &PushOptions) -> Result<Self> {
        Self::with_http_builder(options, reqwest::blocking::Client::builder)
    }
    fn with_http_builder(
        options: &PushOptions,
        builder: impl Fn() -> reqwest::blocking::ClientBuilder + Send + Sync + 'static,
    ) -> Result<Self> {
        let url = check_url(&options.url)?;
        options.credential.token()?;
        let credential = options.credential.clone();
        let http: Arc<HttpFactory> = Arc::new(move || {
            let token = credential.token()?;
            let http = builder();
            http.redirect(reqwest::redirect::Policy::none())
                .no_gzip()
                .timeout(REQUEST_TIMEOUT)
                .user_agent(concat!("semon-push/", env!("CARGO_PKG_VERSION")))
                .build()
                .map(|http| (http, token))
                .map_err(|error| error.to_string())
        });
        let state = fs::read(&options.state)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<State>(&bytes).ok())
            .filter(|state| state.version == 1 && state.url == url)
            .unwrap_or(State {
                version: 1,
                url: url.clone(),
                files: BTreeMap::new(),
                last_t3_sha256: None,
                antigravity: None,
                last_magpie_cache_receipts_sha256: None,
                owner_log_cursors: BTreeMap::new(),
                memory_files: BTreeMap::new(),
                memory_projects: BTreeSet::new(),
                memory_manifest_sha256: None,
                memory_manifest_payload: None,
                memory_manifest_head_sha256: None,
            });
        Ok(Self {
            url,
            http,
            stop: Stop::new(),
            lock: None,
            state_path: options.state.clone(),
            state,
            push_memory: options.push_memory,
            push_memory_projects: options.push_memory_projects.clone(),
            memory_complete: false,
            memory_projects_root: options.sessions.claude_home.join("projects"),
            memory_supported: true,
            warned_missing_t3_endpoint: false,
            warned_missing_magpie_endpoint: false,
            magpie_routing_dir: semon_sessions::local_magpie_routing_dir(),
            magpie_routing_files: None,
            chunk: UPLOAD_CHUNK_BYTES,
            heads: BTreeMap::new(),
            since: options.since,
            max_rate: options.max_rate,
            generation_support: AtomicU8::new(GenerationSupport::Unknown as u8),
            progress: Arc::new(Mutex::new(status::Progress::new(wire::new_generation()?))),
            completed_inventory: None,
            committed_inventory: None,
            codex_inventory_filtered: false,
            archives: archives::Cache::new(&options.state),
            sources: BTreeMap::new(),
            catchup_pending: false,
            #[cfg(test)]
            completed_transports: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }

    /// Smaller chunks, for tests.
    #[doc(hidden)]
    pub fn with_chunk(mut self, chunk: usize) -> Self {
        self.chunk = chunk.max(1);
        self
    }

    /// Ends passes and requests early once `stop` is stopped.
    pub fn with_stop(mut self, stop: Stop) -> Self {
        self.stop = stop;
        self
    }

    /// Holds `lock` from each request's own thread too, so a request a stop
    /// leaves running keeps the state locked until it ends.
    pub(crate) fn with_lock(mut self, lock: Arc<StateLock>) -> Self {
        self.lock = Some(lock);
        self
    }

    /// Check cancellation at dispatch and between upload chunks. The worker
    /// retains the state lock until HTTP ends.
    fn post(&self, route: &str, body: String) -> std::result::Result<(u16, String), Failure> {
        self.post_wait(route, body, |delay| self.stop.sleep(delay))
    }

    fn post_wait(
        &self,
        route: &str,
        body: String,
        mut wait: impl FnMut(Duration) -> bool,
    ) -> std::result::Result<(u16, String), Failure> {
        let mut retries = 0;
        let mut transient_retries = 0;
        let rate = self
            .max_rate
            .filter(|_| matches!(route, "append" | "antigravity-telemetry"));
        let body_bytes = body.len();
        let advertise_gzip = route == "status";
        loop {
            let started = rate.map(|_| Instant::now());
            let factory = Arc::clone(&self.http);
            let request_url = format!("{}/v1/push/{route}", self.url);
            let body = body.clone();
            let lock = self.lock.clone();
            let dispatch_stop = self.stop.clone();
            #[cfg(test)]
            let completed_transports = Arc::clone(&self.completed_transports);
            let answer = self.stop.run(route, move || {
                let _lock = lock;
                if dispatch_stop.is_stopped() {
                    return Err("delivery stopped".to_owned());
                }
                // The last handle joins its private reqwest runtime.
                let (http, token) = factory()?;
                let mut request = http
                    .post(request_url)
                    .bearer_auth(token.expose())
                    .header("content-type", "application/json")
                    .body(reqwest::blocking::Body::sized(
                        UploadBody {
                            bytes: std::io::Cursor::new(body.clone().into_bytes()),
                            stop: dispatch_stop.clone(),
                        },
                        body.len() as u64,
                    ));
                if advertise_gzip {
                    request = request.header(reqwest::header::ACCEPT_ENCODING, "gzip");
                }
                // The outer error is a local refusal; the inner one is a
                // transport failure, which an idempotent route may retry.
                let result =
                    Ok::<_, String>(request.send().map_err(|error| error.to_string()).and_then(
                        |response| {
                            let status = response.status().as_u16();
                            let retry = response
                                .headers()
                                .get("retry-after")
                                .and_then(|value| value.to_str().ok())
                                .and_then(|value| {
                                    value.parse::<u64>().ok().or_else(|| {
                                        httpdate::parse_http_date(value).ok().map(|date| {
                                            date.duration_since(std::time::SystemTime::now())
                                                .unwrap_or_default()
                                                .as_secs()
                                        })
                                    })
                                })
                                .unwrap_or(2);
                            let mut codings = response
                                .headers()
                                .get_all(reqwest::header::CONTENT_ENCODING)
                                .iter();
                            let coding = match (codings.next(), codings.next()) {
                                (None, _) => "identity",
                                (Some(value), None) => {
                                    value.to_str().map_err(|error| error.to_string())?
                                }
                                _ => return Err("multiple response codings are unsupported".into()),
                            };
                            let successful_status_ack = advertise_gzip && status == 200;
                            if !successful_status_ack && coding.eq_ignore_ascii_case("identity") {
                                return Ok((status, response.text().unwrap_or_default(), retry));
                            }
                            let coding = coding.to_owned();
                            let mut encoded = Vec::new();
                            response
                                .take((receiver::MAX_BODY_BYTES + 1) as u64)
                                .read_to_end(&mut encoded)
                                .map_err(|error| error.to_string())?;
                            let body =
                                decode_response_body(successful_status_ack, &coding, encoded)?;
                            Ok((status, body, retry))
                        },
                    ));
                drop(http);
                #[cfg(test)]
                completed_transports.fetch_add(1, Ordering::SeqCst);
                result
            });
            if let Some((rate, started)) = rate.zip(started) {
                // Pace every attempt outside the HTTP timeout. If a stop wakes
                // the wait, still let the caller checkpoint an available ACK.
                let delay = append_pacing_delay(rate, body_bytes, started, Instant::now());
                if !delay.is_zero() {
                    wait(delay);
                }
            }
            // Appends are offset/head checked, status is sequenced, and facts
            // and sidecars are snapshots. Owner-log records are deduplicated.
            let transient = |answer: &std::result::Result<(u16, String, u64), String>| {
                matches!(
                    route,
                    "append"
                        | "facts"
                        | "status"
                        | "t3-telemetry"
                        | "antigravity-telemetry"
                        | "magpie-cache-receipts"
                        | "owner-log"
                ) && match answer {
                    Ok((status, text, _)) => {
                        matches!(status, 502..=504) && !receiver_rebuilding(*status, text)
                    }
                    Err(_) => true,
                }
            };
            let answer = match answer {
                Ok(Some(Err(_) | Ok(Err(_)))) if self.stop.is_stopped() => {
                    return Err(Failure::Stopped);
                }
                Ok(Some(Ok(answer))) if transient_retries < 3 && transient(&answer) => {
                    transient_retries += 1;
                    if wait(Duration::from_millis(500 << (transient_retries - 1))) {
                        return Err(Failure::Stopped);
                    }
                    continue;
                }
                Ok(Some(Ok(Ok(answer)))) => answer,
                Ok(Some(Ok(Err(error)) | Err(error))) => {
                    return Err(Failure::Remote(format!("{route}: {error}")));
                }
                Ok(None) => return Err(Failure::Stopped),
                Err(error) => return Err(Failure::Remote(error)),
            };
            let (status, text, retry) = answer;
            if route == "append" && status == 429 {
                self.progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .phase = wire::SyncPhase::WaitingToRetry;
            }
            if status == 429 && error_kind(&text).as_deref() == Some("rate_limited") {
                retries += 1;
                if retries == 2 {
                    eprintln!("semon push: rate limited; retrying after {retry} seconds");
                }
                if wait(Duration::from_secs(retry)) {
                    return Err(Failure::Stopped);
                }
                continue;
            }
            return match status {
                403 if route == "owner-log" => Ok((status, text)),
                401 | 403 => Err(Failure::Refused(format!(
                    "{route}: the receiver refused the token ({status})"
                ))),
                503 if receiver_rebuilding(status, &text) => Err(Failure::Refused(
                    "receiver is rebuilding history. Retrying with up to 10 minutes between attempts"
                        .into(),
                )),
                507 => Err(Failure::Refused(format!(
                    "storage is full: {}; retrying with up to 10 minutes between attempts",
                    error_kind(&text).unwrap_or_else(|| "receiver refused the push (507)".into())
                ))),
                413 if error_kind(&text).as_deref() == Some("storage_limit") => {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                    Err(Failure::Refused(format!(
                        "storage is full (used {} of {}); nothing more is sent until space is freed; nothing already sent was deleted",
                        value["used"], value["limit"]
                    )))
                }
                423 if error_kind(&text).as_deref() == Some("paused") => Err(Failure::Refused(
                    "pushes are paused by the owner; they resume when the owner resumes them"
                        .into(),
                )),
                _ => Ok((status, text)),
            };
        }
    }

    /// Sends the machine's facts.
    pub fn send_facts(&self, facts: &Facts) -> Result<()> {
        self.post_facts(facts).map_err(Failure::message)
    }

    fn post_facts(&self, facts: &Facts) -> std::result::Result<(), Failure> {
        let mut prepared = facts.clone();
        prepared.codex_provisional_rollouts = None;
        {
            // Progress snapshot and facts fence share the status allocator.
            let mut context = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            context.sequence += 1;
            prepared.push_observation_id = Some(context.observation_id.clone());
            prepared.push_sequence = Some(context.sequence);
        }
        let body =
            serde_json::to_string(&prepared).map_err(|error| Failure::Remote(error.to_string()))?;
        match self.post("facts", body)? {
            (200..=299, _) => Ok(()),
            (status, text) => Err(Failure::Remote(format!("facts: {status} {}", text.trim()))),
        }
    }

    fn push_memory_files(&mut self) -> std::result::Result<(), Failure> {
        if self.push_memory_projects.is_empty()
            && self.state.memory_projects.is_empty()
            && self.state.memory_manifest_payload.is_none()
        {
            return Ok(());
        }
        let projects = self.push_memory_projects.clone();
        let mut files = BTreeMap::new();
        for slug in &projects {
            if !safe_memory_component(slug) {
                return Err(Failure::Local("invalid Claude memory project slug".into()));
            }
            let project = self.memory_projects_root.join(slug);
            match fs::symlink_metadata(&project) {
                Ok(metadata) if metadata.file_type().is_dir() => (),
                Ok(_) => {
                    return Err(Failure::Local(
                        "Claude project path is not a directory".into(),
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(local(error)),
            };
            let root = project.join("memory");
            match fs::symlink_metadata(&root) {
                Ok(metadata) if metadata.file_type().is_dir() => (),
                Ok(_) => {
                    return Err(Failure::Local(
                        "Claude memory path is not a directory".into(),
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(local(error)),
            };
            let entries = fs::read_dir(&root).map_err(local)?;
            for entry in entries {
                let entry = entry.map_err(local)?;
                let path = entry.path();
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if !safe_memory_markdown_filename(name) {
                    continue;
                }
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.file_type().is_file() => metadata,
                    _ => continue,
                };
                if metadata.len() > wire::CHUNK_BYTES as u64 {
                    return Err(Failure::Local("Claude memory file exceeds 4 MiB".into()));
                }
                let mut options = fs::OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                }
                let file = options.open(&path).map_err(local)?;
                let opened = file.metadata().map_err(local)?;
                if !opened.file_type().is_file() || opened.len() != metadata.len() {
                    return Err(Failure::Local(
                        "Claude memory file changed during discovery".into(),
                    ));
                }
                let mut bytes = Vec::with_capacity(opened.len() as usize);
                file.take(wire::CHUNK_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(local)?;
                if bytes.len() > wire::CHUNK_BYTES {
                    return Err(Failure::Local("Claude memory file exceeds 4 MiB".into()));
                }
                std::str::from_utf8(&bytes)
                    .map_err(|_| Failure::Local("Claude memory file is not UTF-8".into()))?;
                redact::redact(&mut bytes);
                let relative = format!("claude/{slug}/{name}");
                let mtime_ms = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|time| time.as_millis().min(u64::MAX as u128) as u64)
                    .unwrap_or(0);
                let state = MemoryFileState {
                    sha256: sha256_hex(&bytes),
                    head_sha256: head_sha256(&bytes),
                    bytes: bytes.len() as u64,
                    mtime_ms,
                };
                let known = self.state.memory_files.get(&relative);
                let content_changed = known.is_none_or(|old| {
                    old.sha256 != state.sha256 || old.head_sha256 != state.head_sha256
                });
                let remote_matches = if !content_changed {
                    let saved = known.expect("unchanged memory file has saved state");
                    self.probe_memory_file(&relative, saved.bytes, &saved.head_sha256)?
                } else {
                    false
                };
                if !remote_matches {
                    let append = Append {
                        redactor_version: redact::VERSION,
                        relocation: None,
                        generation: Some(wire::new_generation().map_err(Failure::Local)?),
                        root: "memory".into(),
                        path: relative.clone(),
                        offset: 0,
                        head_sha256: state.head_sha256.clone(),
                        bytes: base64_encode(&bytes),
                        replace: true,
                    };
                    match self.send(&append)? {
                        Answer::Ok(ack) if ack.length == bytes.len() as u64 => {}
                        Answer::Ok(_) => {
                            return Err(Failure::Remote("memory file ACK length disagrees".into()));
                        }
                        Answer::Conflict(_) => {
                            return Err(Failure::Remote(
                                "memory file replacement was refused".into(),
                            ));
                        }
                    }
                }
                files.insert(relative, state);
            }
        }
        #[derive(Serialize)]
        struct Manifest<'a> {
            version: u8,
            generated_at: String,
            redactor_version: u8,
            entries: Vec<ManifestEntry<'a>>,
        }
        #[derive(Serialize)]
        struct ManifestEntry<'a> {
            path: &'a str,
            sha256: &'a str,
            bytes: u64,
            mtime_ms: u64,
        }
        let entries = files
            .iter()
            .map(|(path, state)| ManifestEntry {
                path,
                sha256: &state.sha256,
                bytes: state.bytes,
                mtime_ms: state.mtime_ms,
            })
            .collect();
        let manifest_state = serde_json::to_vec(&(&projects, &files))
            .map_err(|error| Failure::Local(error.to_string()))?;
        let manifest_sha256 = sha256_hex(&manifest_state);
        let manifest_changed =
            self.state.memory_manifest_sha256.as_deref() != Some(manifest_sha256.as_str());
        let had_manifest = self.state.memory_manifest_payload.is_some();
        let publish_manifest = if manifest_changed {
            !files.is_empty() || had_manifest
        } else if had_manifest {
            let bytes = self
                .state
                .memory_manifest_payload
                .as_deref()
                .expect("saved manifest payload")
                .as_bytes();
            match self.state.memory_manifest_head_sha256.as_deref() {
                Some(head) => !self.probe_memory_file("manifest.json", bytes.len() as u64, head)?,
                None => true,
            }
        } else {
            false
        };
        let manifest = Manifest {
            version: 1,
            generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            redactor_version: redact::VERSION as u8,
            entries,
        };
        if publish_manifest {
            let body = if manifest_changed {
                serde_json::to_vec(&manifest).map_err(|error| Failure::Local(error.to_string()))?
            } else {
                match self.state.memory_manifest_payload.as_deref() {
                    Some(payload) => payload.as_bytes().to_vec(),
                    None => serde_json::to_vec(&manifest)
                        .map_err(|error| Failure::Local(error.to_string()))?,
                }
            };
            if body.len() > 1 << 20 {
                return Err(Failure::Local(
                    "Claude memory manifest exceeds 1 MiB".into(),
                ));
            }
            let append = Append {
                redactor_version: redact::VERSION,
                relocation: None,
                generation: Some(wire::new_generation().map_err(Failure::Local)?),
                root: "memory".into(),
                path: "manifest.json".into(),
                offset: 0,
                head_sha256: head_sha256(&body),
                bytes: base64_encode(&body),
                replace: true,
            };
            match self.send(&append)? {
                Answer::Ok(ack) if ack.length == body.len() as u64 => {}
                Answer::Ok(_) => {
                    return Err(Failure::Remote(
                        "memory manifest ACK length disagrees".into(),
                    ));
                }
                Answer::Conflict(_) => {
                    return Err(Failure::Remote(
                        "memory manifest replacement was refused".into(),
                    ));
                }
            }
            self.state.memory_manifest_sha256 = Some(manifest_sha256);
            self.state.memory_manifest_head_sha256 = Some(head_sha256(&body));
            self.state.memory_manifest_payload =
                Some(String::from_utf8(body).map_err(|error| {
                    Failure::Local(format!("memory manifest was not UTF-8: {error}"))
                })?);
        }
        self.state.memory_files = files;
        self.state.memory_projects = projects;
        self.save().map_err(Failure::Local)?;
        Ok(())
    }

    fn probe_memory_file(
        &self,
        path: &str,
        bytes: u64,
        expected_head_sha256: &str,
    ) -> std::result::Result<bool, Failure> {
        let append = Append {
            redactor_version: redact::VERSION,
            relocation: None,
            generation: None,
            root: "memory".into(),
            path: path.into(),
            offset: bytes,
            head_sha256: expected_head_sha256.into(),
            bytes: String::new(),
            replace: false,
        };
        match self.send(&append)? {
            Answer::Ok(ack) if ack.length == bytes => Ok(true),
            Answer::Ok(_) => Ok(false),
            Answer::Conflict(_) => Ok(false),
        }
    }

    fn push_t3_telemetry(&mut self, path: &Path, hold: &Hold) -> std::result::Result<(), Failure> {
        let path = path.to_owned();
        let lock = hold.share();
        let read = self
            .stop
            .run("T3 telemetry", move || {
                let _lock = lock;
                let home = std::env::var_os("HOME").map(PathBuf::from);
                semon_sessions::read_t3_telemetry(&path, home.as_deref(), true)
            })
            .map_err(Failure::Remote)?;
        let snapshot = read
            .ok_or(Failure::Stopped)?
            .map_err(|error| Failure::Remote(error.to_string()))?;
        // Leave space for the version and timestamp in the wire envelope.
        let snapshot = semon_sessions::t3_sidecar::trim_snapshot_to_bytes(
            snapshot,
            receiver::MAX_BODY_BYTES - 128,
        )
        .map_err(|error| Failure::Remote(error.to_string()))?;
        let snapshot_json =
            serde_json::to_vec(&snapshot).map_err(|error| Failure::Remote(error.to_string()))?;
        let digest = sha256_hex(&snapshot_json);
        if self.state.last_t3_sha256.as_ref() == Some(&digest) {
            return Ok(());
        }
        let payload = T3TelemetryPush {
            version: T3_TELEMETRY_VERSION,
            observed_at_ms: SystemClock.now_ms(),
            snapshot,
        };
        let body =
            serde_json::to_string(&payload).map_err(|error| Failure::Remote(error.to_string()))?;
        if body.len() > receiver::MAX_BODY_BYTES {
            return Err(Failure::Remote(
                "T3 telemetry: snapshot exceeds the 6 MiB limit".into(),
            ));
        }
        match self.post("t3-telemetry", body)? {
            (200..=299, _) => {
                let previous = self.state.last_t3_sha256.replace(digest);
                if let Err(error) = self.save() {
                    self.state.last_t3_sha256 = previous;
                    return Err(Failure::Remote(error));
                }
                Ok(())
            }
            (404, _) => {
                if !self.warned_missing_t3_endpoint {
                    eprintln!("semon push: receiver does not support T3 telemetry");
                    self.warned_missing_t3_endpoint = true;
                }
                Ok(())
            }
            (status, text) => Err(Failure::Remote(format!(
                "T3 telemetry: {status} {}",
                text.trim()
            ))),
        }
    }

    fn push_owner_log(
        &mut self,
        path: &Path,
        targets: &Arc<owner_log::Targets>,
        hold: &Hold,
    ) -> std::result::Result<(), Failure> {
        let path = path.to_owned();
        let targets = Arc::clone(targets);
        let lock = hold.share();
        let mut next = self.state.owner_log_cursors.clone();
        let (batch, next) = self
            .stop
            .run("T3 owner log", move || {
                let _lock = lock;
                owner_log::extract(&path, &targets, &mut next, SystemClock.now_ms())
                    .map(|batch| (batch, next))
            })
            .map_err(Failure::Local)?
            .ok_or(Failure::Stopped)?
            .map_err(local)?;
        if next == self.state.owner_log_cursors {
            return Ok(());
        }

        let mut entries = batch.entries.as_slice();
        let mut gaps = batch.gaps.as_slice();
        loop {
            let (sent_entries, sent_gaps) = self.post_owner_log_batch(entries, gaps)?;
            entries = &entries[sent_entries..];
            gaps = &gaps[sent_gaps..];
            if entries.is_empty() && gaps.is_empty() {
                break;
            }
        }
        let previous = std::mem::replace(&mut self.state.owner_log_cursors, next);
        if let Err(error) = self.save() {
            self.state.owner_log_cursors = previous;
            return Err(Failure::Local(error));
        }
        Ok(())
    }

    fn post_owner_log_batch(
        &self,
        entries: &[wire::OwnerLogIngestEntry],
        gaps: &[wire::OwnerLogGap],
    ) -> std::result::Result<(usize, usize), Failure> {
        let mut entry_count = entries.len().min(wire::OWNER_LOG_BATCH_LIMIT);
        let mut gap_count = gaps.len().min(wire::OWNER_LOG_BATCH_LIMIT);
        let body = loop {
            let body = serde_json::to_string(&wire::OwnerLogPush {
                version: wire::OWNER_LOG_VERSION,
                entries: &entries[..entry_count],
                gaps: &gaps[..gap_count],
            })
            .map_err(|_| Failure::Local("could not encode owner log".into()))?;
            if body.len() <= receiver::MAX_BODY_BYTES {
                break body;
            }
            match (entry_count, gap_count) {
                (2.., _) => entry_count /= 2,
                (_, 2..) => gap_count /= 2,
                (1, 1) => gap_count = 0,
                _ => {
                    return Err(Failure::Local(
                        "an owner-log record exceeds the 6 MiB push limit".into(),
                    ));
                }
            }
        };

        let (status, response) = self.post("owner-log", body)?;
        if status != 200 {
            return Err(Failure::Remote(format!(
                "owner-log push refused ({status})"
            )));
        }
        let ack: wire::OwnerLogPushResponse = serde_json::from_str(&response)
            .map_err(|_| Failure::Remote("invalid owner-log acknowledgement".into()))?;
        if ack.accepted_entries.checked_add(ack.duplicate_entries) != Some(entry_count)
            || ack.accepted_gaps.checked_add(ack.duplicate_gaps) != Some(gap_count)
        {
            return Err(Failure::Remote(
                "incomplete owner-log acknowledgement".into(),
            ));
        }
        Ok((entry_count, gap_count))
    }

    fn push_magpie_cache_receipts(&mut self, hold: &Hold) -> std::result::Result<bool, Failure> {
        let directory = self.magpie_routing_dir.clone();
        let previous = self.magpie_routing_files.take();
        let lock = hold.share();
        let (files, snapshot) = self
            .stop
            .run("Magpie cache receipts", move || {
                let _lock = lock;
                let files = directory
                    .as_deref()
                    .map(MagpieRoutingFiles::scan)
                    .unwrap_or_default();
                let snapshot =
                    (previous.as_ref() != Some(&files)).then(|| files.serialize_receipts());
                (files, snapshot)
            })
            .map_err(Failure::Local)?
            .ok_or(Failure::Stopped)?;
        let Some(snapshot) = snapshot else {
            self.magpie_routing_files = Some(files);
            return Ok(false);
        };
        let (bytes, fingerprint, is_empty) = snapshot.map_err(Failure::Local)?;
        let acknowledged = self.state.last_magpie_cache_receipts_sha256.as_ref();
        if acknowledged == Some(&fingerprint) || (is_empty && acknowledged.is_none()) {
            self.magpie_routing_files = Some(files);
            return Ok(false);
        }
        let sent = self.post_magpie_cache_receipts(bytes, fingerprint)?;
        if sent {
            self.magpie_routing_files = Some(files);
        }
        Ok(sent)
    }

    fn post_magpie_cache_receipts(
        &mut self,
        bytes: Vec<u8>,
        fingerprint: String,
    ) -> std::result::Result<bool, Failure> {
        let body = String::from_utf8(bytes).map_err(|error| Failure::Remote(error.to_string()))?;
        match self.post("magpie-cache-receipts", body)? {
            (200, _) => {
                let previous = self
                    .state
                    .last_magpie_cache_receipts_sha256
                    .replace(fingerprint);
                if let Err(error) = self.save() {
                    self.state.last_magpie_cache_receipts_sha256 = previous;
                    return Err(Failure::Remote(error));
                }
                Ok(true)
            }
            (404, _) => {
                if !self.warned_missing_magpie_endpoint {
                    eprintln!("semon push: receiver does not support Magpie cache receipts");
                    self.warned_missing_magpie_endpoint = true;
                }
                Ok(false)
            }
            (status, _) => Err(Failure::Remote(format!(
                "Magpie cache receipts: HTTP {status}"
            ))),
        }
    }

    fn append(&self, append: &Append) -> std::result::Result<Answer, Failure> {
        let body =
            serde_json::to_string(append).map_err(|error| Failure::Remote(error.to_string()))?;
        let (status, text) = self.post("append", body)?;
        let parsed = || {
            serde_json::from_str::<Length>(&text)
                .map_err(|_| Failure::Remote(format!("append: {status} with an unreadable body")))
        };
        match status {
            200..=299 => {
                let ack = parsed()?;
                let supported = append
                    .generation
                    .as_deref()
                    .is_some_and(|generation| ack.generation.as_deref() == Some(generation));
                self.generation_support.store(
                    if supported {
                        GenerationSupport::Supported
                    } else {
                        GenerationSupport::Legacy
                    } as u8,
                    Ordering::Relaxed,
                );
                Ok(Answer::Ok(ack))
            }
            409 => Ok(Answer::Conflict(parsed()?)),
            _ => Err(Failure::Remote(format!(
                "append {}/{}: {status} {}",
                append.root,
                append.path,
                text.trim()
            ))),
        }
    }

    fn save(&self) -> Result<()> {
        write_private(
            &self.state_path,
            &serde_json::to_vec(&self.state).map_err(|e| e.to_string())?,
        )
        .map_err(|error| format!("{}: {error}", self.state_path.display()))
    }

    /// Brings the receiver up to date with every input file once. A file
    /// that can't be read now is reported and tried again next pass; any
    /// error from the receiver ends the pass. A stop ends it too, as `Ok`
    /// with what was sent before it: a file it caught midway keeps its last
    /// recorded place, and the rest wait for the next push.
    pub fn pass(&mut self, sessions: &Options) -> Result<Report> {
        self.pass_limited(sessions, None)
    }

    fn watch_pass(&mut self, sessions: &Options) -> Result<Report> {
        self.pass_limited(sessions, Some(WATCH_BATCHES))
    }

    fn push_pass(
        &mut self,
        sessions: &Options,
        watch: bool,
        hold: &Hold,
    ) -> Result<(Report, bool)> {
        self.memory_complete = false;
        let report = if watch {
            self.watch_pass(sessions)?
        } else {
            self.pass(sessions)?
        };
        if self.push_memory && self.memory_supported && self.memory_complete {
            match self.push_memory_files() {
                Ok(()) => {}
                Err(Failure::Stopped) => return Ok((report, false)),
                Err(Failure::Refused(error)) => return Err(error),
                Err(error) => {
                    let message = error.message();
                    if message.contains(" 404 ") || message.contains(" 405 ") {
                        self.memory_supported = false;
                    }
                    eprintln!("semon push: Claude memory push was not committed: {message}");
                }
            }
        }
        match self.push_magpie_cache_receipts(hold) {
            Ok(acknowledged) => Ok((report, acknowledged)),
            Err(Failure::Stopped) => Ok((report, false)),
            Err(Failure::Refused(error)) => Err(error),
            Err(error) => {
                eprintln!("semon push: {}", error.message());
                Ok((report, false))
            }
        }
    }

    fn pass_limited(&mut self, sessions: &Options, batch_limit: Option<usize>) -> Result<Report> {
        self.catchup_pending = false;
        self.completed_inventory = None;
        let cutoff = self.since.map(|since| since.cutoff_ns(SystemTime::now()));
        {
            let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            progress.clear_targets();
            progress.inventory_complete = false;
            progress.phase = wire::SyncPhase::Syncing;
        }
        let mut report = Report::default();
        let mut touched = BTreeSet::new();
        let mut selected = BTreeMap::<String, (Input, FileStat, status::TargetRank)>::new();
        let mut foreground = VecDeque::new();
        let mut history = VecDeque::new();
        let mut foreground_turns = 0;
        let mut local_failure = false;
        let mut batches = 0;
        let mut complete = false;
        self.discover(
            sessions,
            cutoff,
            &mut selected,
            &mut foreground,
            &mut history,
        )?;
        let mut discovered = Instant::now();
        loop {
            if self.stop.is_stopped() {
                break;
            }
            if discovered.elapsed() >= PASS_EVERY {
                self.discover(
                    sessions,
                    cutoff,
                    &mut selected,
                    &mut foreground,
                    &mut history,
                )?;
                discovered = Instant::now();
            }
            if foreground.is_empty() && history.is_empty() {
                self.discover(
                    sessions,
                    cutoff,
                    &mut selected,
                    &mut foreground,
                    &mut history,
                )?;
                if foreground.is_empty() && history.is_empty() {
                    complete = true;
                    break;
                }
                discovered = Instant::now();
            }
            let use_foreground =
                !foreground.is_empty() && (history.is_empty() || foreground_turns < 3);
            let key = if use_foreground {
                foreground_turns += 1;
                foreground.pop_front().expect("foreground")
            } else {
                foreground_turns = 0;
                history.pop_front().expect("history")
            };
            let (input, target, rank) = selected.get_mut(&key).expect("selected");
            let source = self.sources.get_mut(&key).expect("discovered source");
            let path = if source.path.extension().is_some_and(|ext| ext == "zst") {
                match self.archives.step(&source.path, source.plain.as_deref()) {
                    Ok(Some(path)) => {
                        if !source.prepared {
                            *target = FileStat::from_metadata(
                                &fs::metadata(&path).map_err(|e| e.to_string())?,
                            );
                            source.prepared = true;
                        }
                        path
                    }
                    Ok(None) => {
                        if use_foreground {
                            foreground.push_back(key);
                        } else {
                            history.push_back(key);
                        }
                        // Waiting for an admission slot cannot exhaust the
                        // budget before active archive jobs get another turn.
                        if self.archives.active(&source.path) {
                            batches += 1;
                        }
                        if batch_limit.is_some_and(|limit| batches >= limit) {
                            break;
                        }
                        continue;
                    }
                    Err(error) => {
                        local_failure = true;
                        eprintln!("semon push: {key}: {error}");
                        continue;
                    }
                }
            } else {
                source.path.clone()
            };
            let log = input.path.ends_with(".jsonl");
            let outcome = if log {
                self.sync_log(input, &path, target.len)
            } else {
                self.sync_whole(input, &path)
            };
            match outcome {
                Ok((bytes, replaced)) => {
                    if bytes > 0 || replaced {
                        batches += 1;
                        touched.insert(key.clone());
                        report.bytes += bytes;
                        report.replaced += usize::from(replaced);
                    }
                    self.update_target(input, target.len, *rank, None);
                    // A scheduling turn is one complete redaction batch. A
                    // split long line remains one indivisible checkpoint.
                    if log
                        && bytes > 0
                        && self
                            .state
                            .files
                            .get(&key)
                            .is_some_and(|f| f.sent < target.len)
                    {
                        if use_foreground {
                            foreground.push_back(key);
                        } else {
                            history.push_back(key);
                        }
                    } else if log {
                        // An incomplete frozen tail is not a transferable target.
                        let sent = self.state.files.get(&key).map_or(0, |f| f.sent);
                        self.update_target(input, sent.min(target.len), *rank, None);
                    }
                }
                Err(Failure::Local(error)) => {
                    local_failure = true;
                    eprintln!("semon push: {key}: {error}");
                }
                Err(Failure::Remote(error) | Failure::Refused(error)) => {
                    self.save()?;
                    return Err(error);
                }
                Err(Failure::Stopped) => break,
            }
            if batch_limit.is_some_and(|limit| batches >= limit) {
                break;
            }
        }
        report.files = touched.len();
        self.catchup_pending = !foreground.is_empty() || !history.is_empty();
        self.save()?;
        if complete && !local_failure && !self.stop.is_stopped() {
            self.memory_complete = true;
            self.completed_inventory = Some(
                selected
                    .values()
                    .filter(|(input, _, _)| input.root == semon_sessions::InputRoot::Codex)
                    .map(|(input, _, _)| input.path.clone())
                    .collect(),
            );
        }
        self.refresh_phase();
        Ok(report)
    }

    fn refresh_phase(&self) {
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        if self.completed_inventory.is_some()
            && self.completed_inventory == self.committed_inventory
            && progress.inventory_complete
            && progress.targets.values().all(|t| {
                t.acked_bytes == t.target_bytes
                    && self
                        .state
                        .files
                        .get(&format!("{}/{}", t.root, t.path))
                        .is_some_and(|f| f.confirmed)
            })
        {
            progress.phase = wire::SyncPhase::UpToDate;
        }
    }

    fn facts_inventory(&self) -> Option<BTreeSet<String>> {
        if self.codex_inventory_filtered {
            // An authoritative subset would retire already-received sources.
            return None;
        }
        self.completed_inventory.clone()
    }

    fn discover(
        &mut self,
        sessions: &Options,
        cutoff: Option<i128>,
        selected: &mut BTreeMap<String, (Input, FileStat, status::TargetRank)>,
        foreground: &mut VecDeque<String>,
        history: &mut VecDeque<String>,
    ) -> Result<()> {
        let runtime = semon_sessions::local_runtime_facts(sessions).map_err(|e| e.to_string())?;
        let mut fresh = Vec::new();
        let discovered = semon_sessions::inputs(sessions).map_err(|e| e.to_string())?;
        // Both encodings name one logical pushed path. Coexisting sources
        // must agree over their common prefix before selecting the longer one.
        let mut inputs = BTreeMap::<String, (Input, Source)>::new();
        for source in discovered {
            let mut input = source.clone();
            let archive = input.path.ends_with(".jsonl.zst");
            if archive {
                input.path.truncate(input.path.len() - 4);
            }
            let key = Self::key(&input);
            let path = source.full_path(sessions);
            if let Some((_, found)) = inputs.get_mut(&key) {
                if archive {
                    found.plain = Some(found.path.clone());
                    found.path = path;
                } else {
                    found.plain = Some(path);
                }
            } else {
                inputs.insert(
                    key,
                    (
                        input,
                        Source {
                            path,
                            plain: None,
                            prepared: false,
                        },
                    ),
                );
            }
        }
        self.codex_inventory_filtered = false;
        let mut filtered = false;
        let mut eligible = Vec::new();
        for (key, (input, source)) in inputs {
            let stat = if cutoff.is_some() || !selected.contains_key(&key) {
                let meta = fs::metadata(&source.path).map_err(|e| e.to_string())?;
                Some(FileStat::from_metadata(&meta))
            } else {
                None
            };
            if let Some(cutoff) = cutoff
                && stat
                    .and_then(|stat| stat.mtime_ns)
                    .is_none_or(|mtime| mtime < cutoff)
            {
                // Keep the normal prefix check when either representation of
                // the same logical input has a recent modification time.
                let mut recent_plain = false;
                if let Some(plain) = &source.plain {
                    let meta = fs::metadata(plain).map_err(|e| e.to_string())?;
                    recent_plain = metadata_mtime_ns(&meta).is_some_and(|mtime| mtime >= cutoff);
                }
                if !recent_plain {
                    filtered = true;
                    self.codex_inventory_filtered |= input.root == semon_sessions::InputRoot::Codex;
                    continue;
                }
            }
            eligible.push((input, source, stat));
        }
        let present = eligible
            .iter()
            .map(|(input, _, _)| Self::key(input))
            .collect::<BTreeSet<_>>();
        self.sources.retain(|key, _| present.contains(key));
        self.archives.retain(
            &eligible
                .iter()
                .map(|(_, source, _)| source.path.clone())
                .collect(),
        );
        selected.retain(|key, _| present.contains(key));
        foreground.retain(|key| present.contains(key));
        history.retain(|key| present.contains(key));
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prune_targets(&present);
        for (input, source, stat) in eligible {
            let key = Self::key(&input);
            if selected.contains_key(&key) {
                continue;
            }
            let stat = stat.expect("stat for a new input");
            let live = input.root == semon_sessions::InputRoot::Codex
                && !runtime.codex_locks.is_empty()
                && semon_sessions::codex_native_id_prefix(&input.full_path(sessions), stat.len)
                    .ok()
                    .flatten()
                    .is_some_and(|id| runtime.codex_locks.contains_key(&id));
            self.sources.insert(key, source);
            fresh.push((input, stat, live));
        }
        // Recent files first, deterministic ties; small files win equal time.
        fresh.sort_by(|(a, sa, la), (b, sb, lb)| {
            lb.cmp(la)
                .then(sb.mtime_ns.cmp(&sa.mtime_ns))
                .then(sa.len.cmp(&sb.len))
                .then(a.cmp(b))
        });
        let mut new_foreground = VecDeque::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i128;
        for (input, stat, live) in fresh {
            let key = Self::key(&input);
            let changed = self
                .state
                .files
                .get(&key)
                .is_some_and(|f| !f.matches_stat(stat));
            let recent = stat
                .mtime_ns
                .is_some_and(|mtime| now.saturating_sub(mtime) <= 600_000_000_000);
            let is_foreground = live || changed || recent || input.path.ends_with(".json");
            let rank = status::TargetRank {
                live,
                foreground: is_foreground,
                modified_ns: stat.mtime_ns,
                small: std::cmp::Reverse(stat.len),
            };
            if is_foreground {
                new_foreground.push_back(key.clone());
            } else {
                history.push_back(key.clone());
            }
            if !self.sources[&key]
                .path
                .extension()
                .is_some_and(|ext| ext == "zst")
            {
                self.update_target(&input, stat.len, rank, Some(stat));
            }
            selected.insert(key, (input, stat, rank));
        }
        // Refill vacancies after deletion/moves without rescanning files or
        // promoting old ACKs. Only discovery examines the complete frozen set.
        for (input, stat, rank) in selected.values() {
            let missing = !self
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .targets
                .contains_key(&Self::key(input));
            if missing
                && !self.sources[&Self::key(input)]
                    .path
                    .extension()
                    .is_some_and(|ext| ext == "zst")
            {
                self.update_target(input, stat.len, *rank, Some(*stat));
            }
        }
        new_foreground.append(foreground);
        *foreground = new_foreground;
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        progress.inventory_complete = !filtered && selected.len() == progress.targets.len();
        progress.phase = wire::SyncPhase::Syncing;
        Ok(())
    }

    fn update_target(
        &self,
        input: &Input,
        target: u64,
        rank: status::TargetRank,
        observed: Option<FileStat>,
    ) {
        let key = Self::key(input);
        let known = self.state.files.get(&key);
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        progress.admit_target(
            key,
            wire::SyncTarget {
                root: input.root.as_str().into(),
                path: input.path.clone(),
                generation: known.map_or_else(String::new, |f| f.generation.clone()),
                target_bytes: target,
                acked_bytes: known
                    .filter(|f| f.confirmed && observed.is_none_or(|stat| f.matches_stat(stat)))
                    .map_or(0, |f| f.sent.min(target)),
                head_sha256: known
                    .filter(|f| !f.redacted_head.is_empty())
                    .map_or_else(|| head_sha256(&[]), |f| f.redacted_head.clone()),
            },
            rank,
        );
    }

    fn key(input: &Input) -> String {
        format!("{}/{}", input.root.as_str(), input.path)
    }

    fn send(&self, append: &Append) -> std::result::Result<Answer, Failure> {
        self.append(append)
    }

    fn needs_generation_probe(&self, file: &FileState) -> bool {
        (!file.confirmed || file.generation.is_empty())
            && self.generation_support.load(Ordering::Relaxed) != GenerationSupport::Legacy as u8
    }

    /// A small JSON file, sent whole whenever its content changes.
    fn sync_whole(&mut self, input: &Input, path: &Path) -> Synced {
        let stat = FileStat::from_metadata(&fs::metadata(path).map_err(local)?);
        let key = Self::key(input);
        let known = self.state.files.get(&key);
        if known.is_some_and(|file| {
            file.has_stat()
                && file.matches_stat(stat)
                && file.sent == stat.len
                && !self.needs_generation_probe(file)
        }) {
            return Ok((0, false));
        }
        if stat.len > WHOLE_CAP {
            return Ok((0, false));
        }
        let raw = read_input(path).map_err(local)?;
        let digest = sha256_hex(&raw);
        if self.state.files.get(&key).is_some_and(|file| {
            file.raw_head == digest
                && file.sent == raw.len() as u64
                && !self.needs_generation_probe(file)
        }) {
            let file = self.state.files.get_mut(&key).expect("known file");
            file.set_stat(stat);
            return Ok((0, false));
        }
        let mut data = raw.clone();
        redact::redact(&mut data);
        if let Some(known) = self
            .state
            .files
            .get(&key)
            .filter(|file| file.raw_head == digest && file.sent == raw.len() as u64)
        {
            let generation = if known.generation.is_empty() {
                wire::new_generation().map_err(Failure::Local)?
            } else {
                known.generation.clone()
            };
            let bind = Append {
                redactor_version: redact::VERSION,
                relocation: None,
                generation: Some(generation.clone()),
                root: input.root.as_str().into(),
                path: input.path.clone(),
                offset: raw.len() as u64,
                head_sha256: head_sha256(&data),
                bytes: String::new(),
                replace: false,
            };
            match self.send(&bind)? {
                Answer::Ok(ack) if ack.length == raw.len() as u64 => {
                    let file = self.state.files.get_mut(&key).expect("known file");
                    file.confirmed = ack.generation.as_deref() == Some(generation.as_str());
                    file.generation = generation;
                    file.redacted_head = bind.head_sha256;
                    file.set_stat(stat);
                    self.save().map_err(Failure::Local)?;
                    return Ok((0, false));
                }
                Answer::Ok(_) => {
                    return Err(Failure::Remote("whole file ACK length disagrees".into()));
                }
                // No accepted bind: use the existing full replacement path with
                // a new generation rather than retrying an unproved prefix.
                Answer::Conflict(_) => {}
            }
        }
        let generation = wire::new_generation().map_err(Failure::Local)?;
        let append = Append {
            redactor_version: redact::VERSION,
            relocation: None,
            generation: Some(generation.clone()),
            root: input.root.as_str().into(),
            path: input.path.clone(),
            offset: 0,
            head_sha256: head_sha256(&data),
            bytes: base64_encode(&data),
            replace: true,
        };
        let ack = match self.send(&append)? {
            Answer::Ok(ack) if ack.length == raw.len() as u64 => ack,
            Answer::Ok(_) => return Err(Failure::Remote("whole file ACK length disagrees".into())),
            Answer::Conflict(length) => {
                return Err(Failure::Remote(format!(
                    "a replace was refused (receiver at {})",
                    length.length
                )));
            }
        };
        self.state.files.insert(
            key,
            FileState {
                sent: raw.len() as u64,
                confirmed: ack.generation.as_deref() == Some(generation.as_str()),
                generation,
                redacted_head: append.head_sha256.clone(),
                raw_head: digest,
                len: stat.len,
                mtime_ns: stat.mtime_ns,
                dev: stat.dev,
                ino: stat.ino,
            },
        );
        self.save().map_err(Failure::Local)?;
        Ok((raw.len() as u64, true))
    }

    /// A JSONL log: its new complete lines, appended; the whole file again
    /// if it was rewritten or the receiver's copy differs.
    fn sync_log(&mut self, input: &Input, path: &Path, target: u64) -> Synced {
        let key = Self::key(input);
        let stat = FileStat::from_metadata(&fs::metadata(path).map_err(local)?);
        let mut relocation = None;
        let mut known = self.state.files.get(&key).cloned().unwrap_or_default();
        if known.generation.is_empty() && input.root == semon_sessions::InputRoot::Codex {
            let candidates = self
                .state
                .files
                .iter()
                .filter(|(old, state)| {
                    old.starts_with("codex/")
                        && old.as_str() != key
                        && state.confirmed
                        && wire::is_generation(&state.generation)
                        && state.dev == stat.dev
                        && state.ino == stat.ino
                        && state.sent > 0
                        && state.sent <= stat.len
                        && old.starts_with("codex/archived_sessions/")
                            != key.starts_with("codex/archived_sessions/")
                })
                .collect::<Vec<_>>();
            if let [(old, state)] = candidates.as_slice() {
                let old_path = path
                    .ancestors()
                    .find(|parent| {
                        parent
                            .file_name()
                            .is_some_and(|name| name == "sessions" || name == "archived_sessions")
                    })
                    .and_then(Path::parent)
                    .map(|home| home.join(old.trim_start_matches("codex/")));
                if old_path.is_some_and(|old| !old.exists())
                    && let Some(native_id) =
                        semon_sessions::codex_native_id_prefix(path, stat.len).map_err(local)?
                {
                    let mut digest = sha2::Sha256::new();
                    let mut at = 0;
                    while at < state.sent {
                        let (mut bytes, end) = complete_lines_to(path, at, self.chunk, state.sent)
                            .map_err(Failure::Local)?;
                        if end <= at {
                            return Err(Failure::Local(
                                "relocation prefix ends inside a record".into(),
                            ));
                        }
                        redact::redact(&mut bytes);
                        digest.update(&bytes);
                        at = end;
                    }
                    relocation = Some(wire::Relocation {
                        from_path: old.trim_start_matches("codex/").to_owned(),
                        native_id,
                        prefix_sha256: hex::encode(digest.finalize()),
                    });
                    known = (*state).clone();
                    known.set_stat(stat);
                }
            }
        }
        if relocation.is_none()
            && known.has_stat()
            && known.matches_stat(stat)
            && known.sent == stat.len
            && !self.needs_generation_probe(&known)
        {
            return Ok((0, false));
        }
        let mut sent = known.sent;
        let mut replace = false;
        let stat_changed = !known.has_stat() || !known.matches_stat(stat);
        let identity_changed = known.has_stat() && (known.dev != stat.dev || known.ino != stat.ino);
        let shortened = known.has_stat() && stat.len < known.len;
        let head_changed = stat_changed
            && !identity_changed
            && !shortened
            && sent > 0
            && sent <= stat.len
            && raw_head(path, sent).map_err(Failure::Local)? != known.raw_head;
        if sent > stat.len
            || shortened
            || identity_changed
            || head_changed
            || (stat_changed && known.has_stat() && stat.len == known.len && sent > 0)
        {
            sent = 0;
            replace = true;
        }
        let mut generation = if replace || known.generation.is_empty() {
            wire::new_generation().map_err(Failure::Local)?
        } else {
            known.generation.clone()
        };
        let mut confirmed = known.confirmed && !replace;
        let mut head = if replace {
            Vec::new()
        } else {
            self.heads.get(&key).cloned().unwrap_or_default()
        };
        let mut total = 0;
        let mut replaced = false;
        let mut conflicts = 0;
        let mut acknowledged_raw_head = None;
        loop {
            if self.stop.is_stopped() {
                return Err(Failure::Stopped);
            }
            let (mut data, end) = complete_lines_to(path, sent, self.chunk, target.min(stat.len))
                .map_err(Failure::Local)?;
            if data.is_empty()
                && !replace
                && relocation.is_none()
                && !self.needs_generation_probe(&known)
            {
                break;
            }
            if replace {
                head.clear();
            }
            if head.is_empty() && sent > 0 {
                head = redacted_prefix(path, sent).map_err(Failure::Local)?;
            }
            let batch_raw_head = raw_head(path, end).map_err(Failure::Local)?;
            redact::redact(&mut data);
            let mut offset = sent;
            let mut conflict = None;
            // An empty replace still empties the receiver's copy.
            let pieces: Vec<&[u8]> = if data.is_empty() {
                vec![data.as_slice()]
            } else {
                data.chunks(self.chunk).collect()
            };
            for piece in pieces {
                if head.len() < HEAD_BYTES {
                    let take = piece.len().min(HEAD_BYTES - head.len());
                    head.extend_from_slice(&piece[..take]);
                }
                let append = Append {
                    redactor_version: redact::VERSION,
                    relocation: relocation.clone(),
                    generation: Some(generation.clone()),
                    root: input.root.as_str().into(),
                    path: input.path.clone(),
                    offset,
                    head_sha256: head_sha256(&head),
                    bytes: base64_encode(piece),
                    replace,
                };
                match self.send(&append)? {
                    Answer::Ok(ack) if ack.length == offset + piece.len() as u64 => {
                        confirmed = ack.generation.as_deref() == Some(generation.as_str());
                        let length = ack.length;
                        replaced |= replace;
                        replace = false;
                        relocation = None;
                        offset = length;
                        total += piece.len() as u64;
                        self.heads.insert(key.clone(), head.clone());
                    }
                    Answer::Ok(ack) => {
                        let length = ack.length;
                        return Err(Failure::Remote(format!(
                            "the receiver reports {length} bytes after an append to {}",
                            offset + piece.len() as u64
                        )));
                    }
                    Answer::Conflict(length) => {
                        conflict = Some(length);
                        break;
                    }
                }
            }
            if let Some(theirs) = conflict {
                relocation = None;
                conflicts += 1;
                if conflicts > 3 {
                    return Err(Failure::Remote(format!(
                        "the receiver keeps disagreeing about {key}"
                    )));
                }
                // Resume from the receiver's length when its copy is ours up
                // to a line boundary; otherwise send the file again whole.
                if resumable(path, target.min(stat.len), &theirs).map_err(Failure::Local)? {
                    sent = theirs.length;
                    replace = false;
                    if let Some(receiver_generation) =
                        theirs.generation.filter(|g| wire::is_generation(g))
                    {
                        generation = receiver_generation;
                        confirmed = true;
                    } else {
                        confirmed = false;
                    }
                } else {
                    sent = 0;
                    replace = true;
                    confirmed = false;
                    generation = wire::new_generation().map_err(Failure::Local)?;
                }
                head = if replace {
                    Vec::new()
                } else {
                    redacted_prefix(path, sent).map_err(Failure::Local)?
                };
                continue;
            }
            sent = end;
            acknowledged_raw_head = Some(batch_raw_head);
            break;
        }
        let digest = if total > 0 || replaced || sent != known.sent {
            if let Some(head) = acknowledged_raw_head {
                head
            } else {
                raw_head(path, sent).map_err(Failure::Local)?
            }
        } else {
            known.raw_head
        };
        self.state.files.insert(
            key,
            FileState {
                sent,
                generation,
                confirmed,
                redacted_head: head_sha256(&head),
                raw_head: digest,
                len: stat.len,
                mtime_ns: stat.mtime_ns,
                dev: stat.dev,
                ino: stat.ino,
            },
        );
        self.save().map_err(Failure::Local)?;
        Ok((total, replaced))
    }
}

/// Why a file wasn't brought up to date.
#[derive(Debug)]
enum Failure {
    /// Reading the local file failed: try again next pass.
    Local(String),
    /// The request or response failed.
    Remote(String),
    /// Authentication or a receiver-wide restriction stopped the request.
    Refused(String),
    /// The push was stopped.
    Stopped,
}

impl Failure {
    fn message(self) -> String {
        match self {
            Self::Local(message) | Self::Remote(message) | Self::Refused(message) => message,
            Self::Stopped => "stopped".to_owned(),
        }
    }
}

type Synced = std::result::Result<(u64, bool), Failure>;

fn local(error: io::Error) -> Failure {
    Failure::Local(error.to_string())
}

fn safe_memory_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.ends_with(".seal")
        && !value.ends_with(".key")
        && !value
            .chars()
            .any(|character| character == '/' || character == '\\' || character.is_control())
}

fn safe_memory_markdown_filename(value: &str) -> bool {
    if !safe_memory_component(value) {
        return false;
    }
    value.strip_suffix(".md").is_some_and(|stem| {
        !stem.is_empty()
            && stem != "."
            && stem != ".."
            && !stem.ends_with(".seal")
            && !stem.ends_with(".key")
    })
}

/// Whether a Claude project slug is one safe path component for memory push.
pub fn valid_memory_project_slug(value: &str) -> bool {
    safe_memory_component(value)
}

fn open_input(path: &Path) -> io::Result<semon_sessions::sealed::LogFile> {
    let file = semon_sessions::sealed::LogFile::open(path)?;
    #[cfg(test)]
    INPUT_OPENS.with(|opens| {
        *opens.borrow_mut().entry(path.to_owned()).or_default() += 1;
    });
    Ok(file)
}

fn read_input(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_input(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
fn reset_input_opens() {
    INPUT_OPENS.with(|opens| opens.borrow_mut().clear());
}

#[cfg(test)]
fn input_opens() -> BTreeMap<PathBuf, usize> {
    INPUT_OPENS.with(|opens| opens.borrow().clone())
}

/// SHA-256 of the file's first `min(4096, upto)` raw bytes.
fn raw_head(path: &Path, upto: u64) -> Result<String> {
    if upto == 0 {
        return Ok(sha256_hex(&[]));
    }
    let mut buffer = vec![0; upto.min(HEAD_BYTES as u64) as usize];
    let mut file = open_input(path).map_err(|e| e.to_string())?;
    file.read_exact(&mut buffer).map_err(|e| e.to_string())?;
    Ok(sha256_hex(&buffer))
}

/// The first `min(4096, len)` bytes of the file as sent (redacted), where
/// `len` is a line boundary. Redaction works on whole lines, so the lines
/// covering those bytes are read.
fn redacted_prefix(path: &Path, len: u64) -> Result<Vec<u8>> {
    let want = len.min(HEAD_BYTES as u64) as usize;
    if want == 0 {
        return Ok(Vec::new());
    }
    let file = open_input(path).map_err(|e| e.to_string())?;
    let mut reader = file.take(len.min(LINE_CAP as u64));
    let mut raw = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = reader.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
        if raw.len() >= want
            && let Some(newline) = raw[want - 1..].iter().position(|byte| *byte == b'\n')
        {
            raw.truncate(want + newline);
            break;
        }
    }
    redact::redact(&mut raw);
    raw.truncate(want);
    Ok(raw)
}

/// Whether the receiver's copy (`theirs`) is ours, redacted, up to a line
/// boundary.
fn resumable(path: &Path, size: u64, theirs: &Length) -> Result<bool> {
    let length = theirs.length;
    if length == 0 {
        return Ok(theirs.head_sha256.as_deref() == Some(head_sha256(&[]).as_str()));
    }
    if length > size {
        return Ok(false);
    }
    let mut file = open_input(path).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(length - 1))
        .map_err(|e| e.to_string())?;
    let mut last = [0];
    file.read_exact(&mut last).map_err(|e| e.to_string())?;
    if last[0] != b'\n' {
        return Ok(false);
    }
    let ours = head_sha256(&redacted_prefix(path, length)?);
    Ok(theirs.head_sha256.as_deref() == Some(ours.as_str()))
}

/// The raw bytes from `from` to the end of the last complete line within
/// `chunk` bytes, and where they end. A first line longer than `chunk` is
/// read whole, up to [`LINE_CAP`]; one longer than that is cut there.
/// Nothing when no line is complete yet.
fn complete_lines_to(path: &Path, from: u64, chunk: usize, upto: u64) -> Result<(Vec<u8>, u64)> {
    let mut file = open_input(path).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(from))
        .map_err(|e| e.to_string())?;
    let mut file = file.take(upto.saturating_sub(from));
    let mut data = Vec::new();
    let mut buffer = vec![0; chunk.clamp(1, 1 << 20)];
    loop {
        let read = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        data.extend_from_slice(&buffer[..read]);
        if (data.len() >= chunk && data.contains(&b'\n')) || data.len() >= LINE_CAP {
            break;
        }
    }
    let window = &data[..data.len().min(chunk)];
    let end = if let Some(newline) = window.iter().rposition(|byte| *byte == b'\n') {
        newline + 1
    } else if let Some(newline) = data.iter().position(|byte| *byte == b'\n') {
        newline + 1
    } else if data.len() >= LINE_CAP {
        data.len()
    } else {
        0
    };
    data.truncate(end);
    Ok((data, from + end as u64))
}

/// Writes `bytes` to `path` with mode 0600, atomically. A missing directory
/// is created 0700; an existing one's mode is left alone.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use io::Write;
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)
}

/// Creates a missing directory 0700; an existing one's mode is left alone.
fn create_private_dir(directory: &Path) -> io::Result<()> {
    if directory.as_os_str().is_empty() || directory.exists() {
        return Ok(());
    }
    fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// `semon push`: one pass and one facts post, or, with `watch`, a pass every
/// 2 s and facts every 10 s until the process ends. [`push_until`] with a
/// [`Stop`] no one stops.
pub fn push(options: &PushOptions, watch: bool) -> Result<()> {
    push_until(options, watch, &Stop::new())
}

/// [`push`], ended by `stop`: it returns `Ok(())` within about 40 ms of
/// [`Stop::stop`], from the sleep between passes, a pass, a request to the
/// receiver or a facts collection (see [`Stop`]). What the receiver
/// acknowledged is in the state file by then, which is only ever replaced
/// whole ([`write_private`]).
///
/// It holds the state file's [`StateLock`] while it runs, and fails at once
/// when another push holds it. Work a stop left running keeps holding the
/// lock until that work ends (at most the 120 s request timeout, or the
/// facts collection in progress), so a push started again right after a
/// stop can fail with a "still finishing" error; retry it shortly.
///
/// Call it from a plain thread, not from async code: the HTTP client is
/// `reqwest::blocking`, which panics inside a tokio runtime (in an async
/// Tauri command, say; use `spawn_blocking` or `std::thread::spawn`).
pub fn push_until(options: &PushOptions, watch: bool, stop: &Stop) -> Result<()> {
    push_locked(options, watch, stop, StateLock::acquire(&options.state)?)
}

/// Like [`push_until`], but waits up to [`DRAIN_TIMEOUT`] for work holding the
/// state lock to finish. A CLI uses this before reporting it has stopped or
/// exiting on a signal. If the timeout expires, process exit releases the OS
/// lock; acknowledged offsets are already durable in the state file.
pub fn push_until_drained(options: &PushOptions, watch: bool, stop: &Stop) -> Result<()> {
    push_until_drained_for(options, watch, stop, DRAIN_TIMEOUT)
}

/// Like [`push_until_drained`], with a caller supplied bound for the drain wait.
pub fn push_until_drained_for(
    options: &PushOptions,
    watch: bool,
    stop: &Stop,
    timeout: Duration,
) -> Result<()> {
    let mut lock = StateLock::acquire(&options.state)?;
    let released = lock.notify_on_release();
    let result = push_locked(options, watch, stop, lock);
    // The last owner closes the lock file and disconnects the channel. If it
    // outlives the budget, the CLI will exit and the OS releases its flock.
    let _ = released.recv_timeout(timeout);
    result
}

fn push_locked(options: &PushOptions, watch: bool, stop: &Stop, lock: StateLock) -> Result<()> {
    // Declared first, so it can mark the lock as finishing if a worker
    // still holds a share after the foreground work returns.
    let hold = Hold::new(lock);
    let owner_log = options
        .owner_log_targets
        .as_ref()
        .map(|path| {
            let db = options
                .t3_db
                .as_deref()
                .ok_or("--owner-log-targets requires --t3-db")?;
            let targets =
                owner_log::Targets::load(path).map_err(|e| format!("owner-log targets: {e}"))?;
            Ok::<_, String>((db, Arc::new(targets)))
        })
        .transpose()?;
    let mut client = Client::new(options)?
        .with_stop(stop.clone())
        .with_lock(hold.share());
    let heartbeat =
        status::Heartbeat::start(options, stop, hold.share(), Arc::clone(&client.progress))?;
    let result = push_running(options, watch, stop, &hold, &mut client, owner_log);
    if let Some(error) = heartbeat.fatal() {
        return Err(error);
    }
    result
}

fn push_running(
    options: &PushOptions,
    watch: bool,
    stop: &Stop,
    hold: &Hold,
    client: &mut Client,
    owner_log: Option<(&Path, Arc<owner_log::Targets>)>,
) -> Result<()> {
    let initial_pass = client.push_pass(&options.sessions, watch, hold);
    if let Err(error) = &initial_pass
        && error.contains("refused the token")
    {
        return Err(error.clone());
    }
    if !watch && let Err(error) = &initial_pass {
        return Err(error.clone());
    }
    let report = initial_pass
        .as_ref()
        .map(|&(report, _)| report)
        .unwrap_or_default();
    if stop.is_stopped() {
        return Ok(());
    }
    eprintln!(
        "semon push: {} files, {} bytes{}",
        report.files,
        report.bytes,
        if report.replaced > 0 {
            format!(", {} sent again whole", report.replaced)
        } else {
            String::new()
        }
    );
    if !watch {
        let sessions = options.sessions.clone();
        let lock = hold.share();
        let stream_cards = options.stream_cards;
        let Some(facts) = stop.run("facts", move || {
            let _lock = lock;
            collect_push_facts(
                &mut FactsSource::new(&sessions, ""),
                &sessions,
                stream_cards,
            )
        })?
        else {
            return Ok(());
        };
        let mut facts = facts?;
        if client.completed_inventory.is_some() {
            facts.codex_rollouts = client.facts_inventory();
            facts.codex_provisional_rollouts = None;
            match client.post_facts(&facts) {
                Ok(()) => {}
                Err(Failure::Stopped) => return Ok(()),
                Err(error) => return Err(error.message()),
            }
        }
        let owner_result = owner_log
            .as_ref()
            .map(|(db, targets)| client.push_owner_log(db, targets, hold));
        let telemetry_result = options
            .t3_db
            .as_ref()
            .map(|db| client.push_t3_telemetry(db, hold));
        let antigravity_result = options
            .antigravity
            .as_ref()
            .map(|sources| client.push_antigravity_telemetry(&options.sessions, sources, hold));
        for result in [owner_result, telemetry_result, antigravity_result]
            .into_iter()
            .flatten()
        {
            match result {
                Ok(()) | Err(Failure::Stopped) => {}
                Err(error) => return Err(error.message()),
            }
        }
        return Ok(());
    }

    let mut facts = FactsWorker::start(options, hold.share())?;
    let mut backoff = WatchBackoff::default();
    let mut pass = initial_pass;
    let mut last_facts = Instant::now() - FACTS_EVERY;
    let mut last_t3 = None;
    let mut last_antigravity = None;
    let mut last_owner_log_error = None;
    loop {
        if let Err(error) = &pass
            && error.contains("refused the token")
        {
            return Err(error.clone());
        }
        if stop.is_stopped() {
            return Ok(());
        }
        // An idle pass made no request, so it cannot prove the receiver
        // resumed accepting appends. Keep the restriction until a real ack.
        let idle = matches!(&pass, Ok((report, false)) if report.files == 0);
        let catchup_pending = pass.is_ok() && client.catchup_pending;
        let messages = if idle && backoff.state.is_some() {
            Vec::new()
        } else {
            backoff.observe(pass.as_ref().err().map(String::as_str))
        };
        for message in messages {
            eprintln!("semon push: {message}");
        }
        {
            let phase = match backoff.state {
                Some("paused") => wire::SyncPhase::Paused,
                Some("storage full") => wire::SyncPhase::StorageFull,
                Some("receiver rebuilding") => wire::SyncPhase::WaitingToRetry,
                _ if pass.is_err() => wire::SyncPhase::WaitingToRetry,
                _ => {
                    client
                        .progress
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .phase
                }
            };
            client
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .phase = phase;
        }
        if backoff.state.is_none()
            && let Some(end) = after_pass(pass.map(|(report, _)| report), stop)
        {
            return end;
        }
        if backoff.state != Some("paused")
            && client.completed_inventory.is_some()
            && let Some(result) = facts.poll(last_facts.elapsed() >= FACTS_EVERY)?
        {
            match result {
                Ok(mut current) => {
                    current.codex_rollouts = client.facts_inventory();
                    current.codex_provisional_rollouts = None;
                    match client.post_facts(&current) {
                        Ok(()) => {
                            client.committed_inventory = client.completed_inventory.clone();
                            client.refresh_phase();
                            for message in backoff.observe(None) {
                                eprintln!("semon push: {message}");
                            }
                        }
                        Err(Failure::Stopped) => return Ok(()),
                        Err(failure) => {
                            let error = failure.message();
                            if error.contains("refused the token") {
                                return Err(error);
                            }
                            for message in backoff.observe(Some(&error)) {
                                eprintln!("semon push: {message}");
                            }
                            if backoff.state.is_none() {
                                eprintln!("semon push: {error}");
                            }
                        }
                    }
                }
                Err(error) => eprintln!("semon push: {error}"),
            }
            last_facts = Instant::now();
        }
        if backoff.state.is_none()
            && let Some(path) = &options.t3_db
            && last_t3.is_none_or(|last: Instant| last.elapsed() >= T3_TELEMETRY_EVERY)
        {
            last_t3 = Some(Instant::now());
            match client.push_t3_telemetry(path, hold) {
                Ok(()) => {}
                Err(Failure::Stopped) => return Ok(()),
                Err(failure) => {
                    let error = failure.message();
                    if error.contains("refused the token") {
                        return Err(error);
                    }
                    eprintln!("semon push: {error}");
                }
            }
        }
        if backoff.state.is_none()
            && let Some(sources) = &options.antigravity
            && last_antigravity
                .is_none_or(|last: Instant| last.elapsed() >= ANTIGRAVITY_TELEMETRY_EVERY)
        {
            last_antigravity = Some(Instant::now());
            match client.push_antigravity_telemetry(&options.sessions, sources, hold) {
                Ok(()) => {}
                Err(Failure::Stopped) => return Ok(()),
                Err(failure) => {
                    let error = failure.message();
                    if error.contains("refused the token") {
                        return Err(error);
                    }
                    eprintln!("semon push: {error}");
                }
            }
        }
        if backoff.state.is_none()
            && let Some((db, targets)) = &owner_log
        {
            match client.push_owner_log(db, targets, hold) {
                Ok(()) => last_owner_log_error = None,
                Err(Failure::Stopped) => return Ok(()),
                Err(failure) => {
                    let error = failure.message();
                    if error.contains("refused the token") {
                        return Err(error);
                    }
                    if last_owner_log_error.as_ref() != Some(&error) {
                        eprintln!("semon push: {error}");
                        last_owner_log_error = Some(error);
                    }
                }
            }
        }
        let delay = if catchup_pending && backoff.state.is_none() {
            Duration::ZERO
        } else {
            backoff.delay()
        };
        let deadline = Instant::now() + delay;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if stop.sleep(remaining.min(FACTS_EVERY)) {
                return Ok(());
            }
        }
        pass = client.push_pass(&options.sessions, true, hold);
    }
}

fn receiver_rebuilding(status: u16, text: &str) -> bool {
    status == 503
        && serde_json::from_str::<serde_json::Value>(text)
            .is_ok_and(|body| body["code"] == wire::RECEIVER_REBUILDING)
}

fn error_kind(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()?
        .get("error")?
        .as_str()
        .map(str::to_owned)
}

#[derive(Default)]
struct WatchBackoff {
    state: Option<&'static str>,
    delay: Duration,
}
impl WatchBackoff {
    fn observe(&mut self, error: Option<&str>) -> Vec<String> {
        let next = error.and_then(|error| {
            if error.starts_with("storage is full") {
                Some("storage full")
            } else if error.starts_with("receiver is rebuilding history") {
                Some("receiver rebuilding")
            } else if error.starts_with("pushes are paused") {
                Some("paused")
            } else {
                self.state
            }
        });
        let mut messages = Vec::new();
        if next != self.state {
            if let Some(previous) = self.state {
                messages.push(
                    if previous == "paused" {
                        "resumed"
                    } else {
                        "sending again"
                    }
                    .into(),
                );
            }
            if next.is_some() {
                messages.push(error.unwrap().into());
            }
            self.delay = Duration::from_secs(60);
        } else if next.is_some() {
            self.delay = (self.delay * 2).min(Duration::from_secs(600));
        }
        self.state = next;
        messages
    }
    fn delay(&self) -> Duration {
        if self.state.is_some() {
            self.delay
        } else {
            PASS_EVERY
        }
    }
}

/// What `--watch` does with a pass's result: `Some` ends the push with it.
/// A refused token ends it as an error even when a stop came with the
/// refusal; otherwise a stop ends it cleanly, and other errors are reported
/// and tried again next pass.
fn after_pass(result: Result<Report>, stop: &Stop) -> Option<Result<()>> {
    match result {
        Err(error) if error.contains("refused the token") => Some(Err(error)),
        _ if stop.is_stopped() => Some(Ok(())),
        Ok(report) => {
            if report.files > 0 {
                eprintln!("semon push: {} files, {} bytes", report.files, report.bytes);
            }
            None
        }
        Err(error) => {
            eprintln!("semon push: {error}");
            None
        }
    }
}

fn collect_push_facts(
    source: &mut FactsSource,
    options: &Options,
    stream_cards: bool,
) -> Result<Facts> {
    let mut facts = source.facts().map_err(|error| error.to_string())?;
    if stream_cards {
        facts.stream_cards = semon_sessions::body_query::collect_stream_cards(options)
            .map_err(|error| format!("stream cards: {error}"))?;
        for card in &mut facts.stream_cards {
            card.redact(redact::redact);
        }
    }
    Ok(facts)
}

/// Collects `--watch`'s facts on a thread of its own, where its
/// [`FactsSource`] lives, so a stop doesn't wait for a collection (the
/// first can read every log's metadata). A collection a stop leaves behind
/// finishes there, holding the state lock; the thread ends when this is
/// dropped.
struct FactsWorker {
    ask: mpsc::Sender<()>,
    answers: mpsc::Receiver<Result<Facts>>,
    pending: bool,
}

impl FactsWorker {
    fn start(options: &PushOptions, lock: Arc<StateLock>) -> Result<Self> {
        let sessions = options.sessions.clone();
        let stream_cards = options.stream_cards;
        Self::start_with(lock, move || {
            let mut source = FactsSource::new(&sessions, "");
            move || collect_push_facts(&mut source, &sessions, stream_cards)
        })
    }

    fn start_with<F: FnMut() -> Result<Facts> + Send + 'static>(
        lock: Arc<StateLock>,
        make: impl FnOnce() -> F + Send + 'static,
    ) -> Result<Self> {
        let (ask, asked) = mpsc::channel::<()>();
        let (answer, answers) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("semon-push-facts".to_owned())
            .spawn(move || {
                let _lock = lock;
                let mut collect = make();
                for () in asked {
                    let facts = collect();
                    if answer.send(facts).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| format!("facts: {error}"))?;
        Ok(Self {
            ask,
            answers,
            pending: false,
        })
    }

    /// Keep shipping Raw while the single in-flight collection runs.
    fn poll(&mut self, request: bool) -> Result<Option<Result<Facts>>> {
        if !self.pending {
            if request {
                self.ask
                    .send(())
                    .map_err(|_| "facts: its thread ended".to_owned())?;
                self.pending = true;
            }
            return Ok(None);
        }
        match self.answers.try_recv() {
            Ok(facts) => {
                self.pending = false;
                Ok(Some(facts))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err("facts: its thread ended".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };

    use serde_json::json;
    use tiny_http::{Header, Response, Server};

    use crate::wire::base64_decode;

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    const TOKEN: &str = "test-token-0123456789";
    const LARGE_LINE_BYTES: usize = 2 * 1024 * 1024;

    struct Fixture {
        root: PathBuf,
        options: Options,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "semon-push-idle-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            let options = Options {
                claude_home: root.join("claude"),
                claude_json: root.join(".claude.json"),
                codex_home: root.join("codex"),
                copilot_home: root.join("copilot"),
                proc_root: root.join("proc"),
                cache: root.join("index.json"),
                all: true,
                since: Duration::from_secs(86_400),
                session: None,
                index_recovery: Default::default(),
                facts: None,
                annotations: root.join("annotations.jsonl"),
                scan_window: false,
            };
            let fixture = Self { root, options };
            fixture.write("token", TOKEN.as_bytes());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(
                    fixture.root.join("token"),
                    fs::Permissions::from_mode(0o600),
                )
                .unwrap();
            }
            fixture
        }

        fn write(&self, relative: &str, contents: &[u8]) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            path
        }

        fn append(&self, path: &Path, contents: &[u8]) {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(contents).unwrap();
        }

        fn push_options(&self, url: &str) -> PushOptions {
            PushOptions {
                url: url.to_owned(),
                credential: Credential::File(self.root.join("token")),
                sessions: self.options.clone(),
                stream_cards: false,
                t3_db: None,
                antigravity: None,
                owner_log_targets: None,
                push_memory: false,
                push_memory_projects: std::collections::BTreeSet::new(),
                since: None,
                max_rate: None,
                state: self.root.join("state/push.json"),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct Receiver {
        url: String,
        server: Arc<Server>,
        appends: Arc<Mutex<Vec<Append>>>,
    }

    impl Receiver {
        fn len(&self) -> usize {
            self.appends.lock().unwrap().len()
        }

        fn from(&self, index: usize) -> Vec<Append> {
            self.appends.lock().unwrap()[index..].to_vec()
        }
    }

    impl Drop for Receiver {
        fn drop(&mut self) {
            self.server.unblock();
        }
    }

    fn receiver() -> Receiver {
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let appends = Arc::new(Mutex::new(Vec::<Append>::new()));
        let (worker, shared) = (Arc::clone(&server), Arc::clone(&appends));
        thread::spawn(move || {
            for mut request in worker.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let response = if request.url() == "/v1/push/append" {
                    match serde_json::from_str::<Append>(&body) {
                        Ok(append) => {
                            let length = append.offset
                                + base64_decode(&append.bytes).map_or(0, |bytes| bytes.len())
                                    as u64;
                            let generation = append.generation.clone();
                            shared.lock().unwrap().push(append);
                            Response::from_data(
                                json!({"length": length, "generation": generation})
                                    .to_string()
                                    .into_bytes(),
                            )
                            .with_status_code(tiny_http::StatusCode(200))
                        }
                        Err(_) => Response::from_data(Vec::new())
                            .with_status_code(tiny_http::StatusCode(400)),
                    }
                } else {
                    Response::from_data(Vec::new()).with_status_code(tiny_http::StatusCode(404))
                };
                let response = response
                    .with_header(Header::from_bytes("Content-Type", "application/json").unwrap());
                let _ = request.respond(response);
            }
        });
        Receiver {
            url: format!("http://127.0.0.1:{port}"),
            server,
            appends,
        }
    }

    fn memory_receiver(dir: &Path) -> (Receiver, Arc<crate::receiver::Receiver>) {
        fs::create_dir_all(dir).unwrap();
        let actual = Arc::new(crate::receiver::Receiver::new(dir).unwrap());
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let appends = Arc::new(Mutex::new(Vec::<Append>::new()));
        let (worker, shared, receiver) = (
            Arc::clone(&server),
            Arc::clone(&appends),
            Arc::clone(&actual),
        );
        thread::spawn(move || {
            for mut request in worker.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let response = match serde_json::from_str::<Append>(&body) {
                    Ok(append) if request.url() == "/v1/push/append" => {
                        shared.lock().unwrap().push(append.clone());
                        let reply = receiver.append("test-machine", &append);
                        Response::from_data(reply.body.to_string().into_bytes())
                            .with_status_code(tiny_http::StatusCode(reply.status))
                    }
                    _ => {
                        Response::from_data(Vec::new()).with_status_code(tiny_http::StatusCode(400))
                    }
                };
                let _ = request.respond(response);
            }
        });
        (
            Receiver {
                url: format!("http://127.0.0.1:{port}"),
                server,
                appends,
            },
            actual,
        )
    }

    fn generation_receiver(
        fixture: &Fixture,
    ) -> (
        Receiver,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<receiver::Receiver>,
    ) {
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let appends = Arc::new(Mutex::new(Vec::<Append>::new()));
        let upgraded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let directory = fixture.root.join("receiver");
        fs::create_dir_all(&directory).unwrap();
        let reference = Arc::new(receiver::Receiver::new(directory).unwrap());
        let (worker, recorded, enabled, sink) = (
            Arc::clone(&server),
            Arc::clone(&appends),
            Arc::clone(&upgraded),
            Arc::clone(&reference),
        );
        thread::spawn(move || {
            for mut request in worker.incoming_requests() {
                assert_eq!(request.url(), "/v1/push/append");
                let mut body = Vec::new();
                request.as_reader().read_to_end(&mut body).unwrap();
                let mut append: Append = serde_json::from_slice(&body).unwrap();
                recorded.lock().unwrap().push(append.clone());
                if !enabled.load(Ordering::SeqCst) {
                    // Emulate a receiver predating the optional generation field:
                    // real storage is written, without a generation marker/echo.
                    append.generation = None;
                }
                let reply = sink.append("fixture", &append);
                request
                    .respond(
                        Response::from_string(reply.body.to_string())
                            .with_status_code(reply.status),
                    )
                    .unwrap();
            }
        });
        (
            Receiver {
                url,
                server,
                appends,
            },
            upgraded,
            reference,
        )
    }

    #[test]
    fn since_parses_a_fixed_utc_date_or_a_rolling_duration() {
        let date = "1970-01-02".parse::<Since>().unwrap();
        let day = Duration::from_secs(86_400);
        assert_eq!(date.cutoff_ns(UNIX_EPOCH), day.as_nanos() as i128);
        assert_eq!(date.cutoff_ns(UNIX_EPOCH + day), date.cutoff_ns(UNIX_EPOCH));
        for (value, days) in [("48h", 2), ("7d", 7)] {
            let duration = value.parse::<Since>().unwrap();
            assert_eq!(duration, Since::Duration(day * days));
            assert_eq!(duration.cutoff_ns(UNIX_EPOCH + day * days), 0);
            assert_eq!(
                duration.cutoff_ns(UNIX_EPOCH + day * (days + 1)),
                day.as_nanos() as i128
            );
        }
        for invalid in ["2025-02-29", "2026-1-02", "48", "-7d", "3fortnights"] {
            assert!(invalid.parse::<Since>().is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn watch_discovers_recent_writes_and_does_not_publish_a_filtered_inventory() {
        let home = Fixture::new();
        let receiver = receiver();
        let old = "sessions/rollout-old.jsonl";
        let recent = "sessions/rollout-recent.jsonl";
        let old_path = home.write(&format!("codex/{old}"), b"{}\n");
        fs::File::open(&old_path)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        home.write(&format!("codex/{recent}"), b"{}\n");
        let mut options = home.push_options(&receiver.url);
        options.since = Some("7d".parse().unwrap());
        let mut client = Client::new(&options).unwrap();
        client.watch_pass(&options.sessions).unwrap();

        let first = receiver.from(0);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].path, recent);
        assert_eq!(
            client.completed_inventory,
            Some(BTreeSet::from([recent.to_owned()]))
        );
        assert_eq!(client.facts_inventory(), None);
        assert!(!client.progress.lock().unwrap().inventory_complete);

        home.append(&old_path, b"{}\n");
        client.watch_pass(&options.sessions).unwrap();
        let later = receiver.from(first.len());
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].path, old);
        assert_eq!(
            client.facts_inventory(),
            Some(BTreeSet::from([old.to_owned(), recent.to_owned()]))
        );
        assert!(client.progress.lock().unwrap().inventory_complete);
    }

    #[test]
    fn append_pacing_charges_encoded_bytes_and_credits_request_time() {
        let rate = NonZeroU64::new(2).unwrap();
        let bytes = 3 * 1024;
        let started = Instant::now();
        // Advance the injected reading without waiting.
        assert_eq!(
            append_pacing_delay(rate, bytes, started, started),
            Duration::from_millis(1500)
        );
        assert_eq!(
            append_pacing_delay(rate, bytes, started, started + Duration::from_millis(250)),
            Duration::from_millis(1250)
        );
        assert_eq!(
            append_pacing_delay(rate, bytes, started, started + Duration::from_secs(2)),
            Duration::ZERO
        );
    }

    #[test]
    fn memory_push_replaces_changed_files_and_publishes_complete_tombstones() {
        let fixture = Fixture::new();
        let (receiver, persisted) = memory_receiver(&fixture.root.join("received"));
        let memory = fixture.root.join("claude/projects/project-a/memory");
        fs::create_dir_all(&memory).unwrap();
        fs::write(memory.join("MEMORY.md"), "first version\n").unwrap();
        fs::write(memory.join("notes.txt"), "ignored\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::write(fixture.root.join("outside.md"), "outside content\n").unwrap();
            symlink(fixture.root.join("outside.md"), memory.join("linked.md")).unwrap();
        }

        let disabled = fixture.push_options(&receiver.url);
        let hold = Hold::new(StateLock::acquire(&disabled.state).unwrap());
        let mut client = Client::new(&disabled).unwrap();
        client.push_pass(&disabled.sessions, false, &hold).unwrap();
        assert_eq!(receiver.len(), 0, "memory is disabled by default");
        drop(hold);

        let mut empty = fixture.push_options(&receiver.url);
        empty.push_memory = true;
        let hold = Hold::new(StateLock::acquire(&empty.state).unwrap());
        let mut client = Client::new(&empty).unwrap();
        client.push_pass(&empty.sessions, false, &hold).unwrap();
        assert_eq!(
            receiver.len(),
            0,
            "an empty project allowlist sends nothing"
        );
        drop(hold);

        let mut options = fixture.push_options(&receiver.url);
        options.push_memory = true;
        options.push_memory_projects.insert("project-a".into());
        let mut client = Client::new(&options).unwrap();

        client.push_memory_files().unwrap();
        let first = receiver.from(0);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].root, "memory");
        assert_eq!(first[0].path, "claude/project-a/MEMORY.md");
        assert!(first[0].replace);
        assert_eq!(first[1].path, "manifest.json");
        assert_eq!(
            fs::read(
                persisted
                    .machine_dir("test-machine")
                    .join("memory/claude/project-a/MEMORY.md")
            )
            .unwrap(),
            b"first version\n"
        );
        let first_manifest = base64_decode(&first[1].bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&first_manifest).unwrap()["entries"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            fs::read(
                persisted
                    .machine_dir("test-machine")
                    .join("memory/manifest.json")
            )
            .unwrap(),
            first_manifest
        );
        assert!(
            client
                .state
                .memory_files
                .contains_key("claude/project-a/MEMORY.md")
        );

        client.push_memory_files().unwrap();
        let unchanged = receiver.from(first.len());
        assert_eq!(unchanged.len(), 2, "each file and the manifest are probed");
        assert!(unchanged.iter().all(|append| !append.replace));
        assert!(
            !fixture
                .root
                .join("received/machines/test-machine/archive")
                .exists(),
            "unchanged probes do not create archive entries"
        );

        fs::write(memory.join("MEMORY.md"), "updated version\n").unwrap();
        client.push_memory_files().unwrap();
        let updated = receiver.from(first.len() + unchanged.len());
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0].path, "claude/project-a/MEMORY.md");

        fs::remove_file(memory.join("MEMORY.md")).unwrap();
        client.push_memory_files().unwrap();
        let deleted = receiver.from(first.len() + unchanged.len() + updated.len());
        assert_eq!(deleted.len(), 1);
        assert!(deleted[0].replace);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&base64_decode(&deleted[0].bytes).unwrap())
                .unwrap()["entries"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        client.push_memory_files().unwrap();
        let empty_unchanged =
            receiver.from(first.len() + unchanged.len() + updated.len() + deleted.len());
        assert_eq!(empty_unchanged.len(), 1);
        assert!(!empty_unchanged[0].replace);

        client.push_memory_projects.clear();
        let removed_project_start = receiver.len();
        client.push_memory_files().unwrap();
        let removed_project = receiver.from(removed_project_start);
        assert_eq!(removed_project.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &base64_decode(&removed_project[0].bytes).unwrap()
            )
            .unwrap()["entries"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let removed_project_count = receiver.len();
        client.push_memory_files().unwrap();
        let empty_project_unchanged = receiver.from(removed_project_count);
        assert_eq!(empty_project_unchanged.len(), 1);
        assert!(!empty_project_unchanged[0].replace);

        fs::remove_dir_all(fixture.root.join("received/machines/test-machine")).unwrap();
        let reset_start = receiver.len();
        client.push_memory_files().unwrap();
        let repaired = receiver.from(reset_start);
        assert_eq!(
            repaired.len(),
            2,
            "reset receiver gets a probe and empty manifest"
        );
        assert_eq!(repaired[0].path, "manifest.json");
        assert!(!repaired[0].replace);
        assert!(repaired[1].replace);
    }

    #[test]
    fn memory_push_reconciles_a_reset_receiver_before_reusing_saved_state() {
        let fixture = Fixture::new();
        let (receiver, persisted) = memory_receiver(&fixture.root.join("received"));
        let memory = fixture.root.join("claude/projects/project-a/memory");
        fs::create_dir_all(&memory).unwrap();
        fs::write(memory.join("MEMORY.md"), "retained memory\n").unwrap();
        let mut options = fixture.push_options(&receiver.url);
        options.push_memory = true;
        options.push_memory_projects.insert("project-a".into());

        let mut client = Client::new(&options).unwrap();
        client.push_memory_files().unwrap();
        assert_eq!(receiver.len(), 2);
        fs::remove_dir_all(fixture.root.join("received/machines/test-machine")).unwrap();
        client.push_memory_files().unwrap();
        let repaired = receiver.from(2);
        assert_eq!(repaired.len(), 4);
        assert_eq!(repaired[0].path, "claude/project-a/MEMORY.md");
        assert!(!repaired[0].replace, "the sender probes the receiver copy");
        assert_eq!(repaired[1].path, "claude/project-a/MEMORY.md");
        assert!(repaired[1].replace);
        assert_eq!(repaired[2].path, "manifest.json");
        assert!(!repaired[2].replace);
        assert!(repaired[3].replace);
        let machine = persisted.machine_dir("test-machine");
        assert_eq!(
            fs::read(machine.join("memory/claude/project-a/MEMORY.md")).unwrap(),
            b"retained memory\n"
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(machine.join("memory/manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["entries"][0]["path"], "claude/project-a/MEMORY.md");
        drop(client);
        let mut restored = Client::new(&options).unwrap();
        restored.push_memory_files().unwrap();
        let after_reload = receiver.from(6);
        assert_eq!(after_reload.len(), 2);
        assert!(after_reload.iter().all(|append| !append.replace));
    }

    #[test]
    fn memory_push_repairs_partial_loss_and_probes_the_first_4096_bytes() {
        let fixture = Fixture::new();
        let (receiver, persisted) = memory_receiver(&fixture.root.join("received"));
        let memory = fixture.root.join("claude/projects/project-a/memory");
        fs::create_dir_all(&memory).unwrap();
        let large = vec![b'x'; HEAD_BYTES + 128];
        fs::write(memory.join("MEMORY.md"), &large).unwrap();
        fs::write(memory.join("notes.md"), b"second file\n").unwrap();
        let mut options = fixture.push_options(&receiver.url);
        options.push_memory = true;
        options.push_memory_projects.insert("project-a".into());
        let mut client = Client::new(&options).unwrap();
        client.push_memory_files().unwrap();
        assert_eq!(receiver.len(), 3);

        fs::remove_file(
            persisted
                .machine_dir("test-machine")
                .join("memory/claude/project-a/notes.md"),
        )
        .unwrap();
        client.push_memory_files().unwrap();
        let repaired = receiver.from(3);
        assert_eq!(repaired.len(), 4);
        assert!(repaired[0..2].iter().all(|append| !append.replace));
        assert_eq!(repaired[2].path, "claude/project-a/notes.md");
        assert!(repaired[2].replace);
        assert_eq!(repaired[3].path, "manifest.json");
        assert!(!repaired[3].replace);

        fs::remove_file(
            persisted
                .machine_dir("test-machine")
                .join("memory/manifest.json"),
        )
        .unwrap();
        client.push_memory_files().unwrap();
        let manifest_repaired = receiver.from(7);
        assert_eq!(manifest_repaired.len(), 4);
        assert!(manifest_repaired[..3].iter().all(|append| !append.replace));
        assert_eq!(manifest_repaired[3].path, "manifest.json");
        assert!(manifest_repaired[3].replace);

        client.push_memory_files().unwrap();
        let large_probe = receiver
            .from(11)
            .into_iter()
            .find(|append| append.path == "claude/project-a/MEMORY.md")
            .expect("large file probe");
        assert!(!large_probe.replace);
        assert_eq!(large_probe.head_sha256, head_sha256(&large));
        assert_ne!(large_probe.head_sha256, sha256_hex(&large));
    }

    #[test]
    fn newer_archives_cannot_starve_the_decoders_already_admitted_across_watch_passes() {
        let fixture = Fixture::new();
        let receiver = receiver();
        let raw = b"{}\n".repeat(1_000_000);
        let encoded = zstd::stream::encode_all(raw.as_slice(), 3).unwrap();
        for n in 0..4 {
            fixture.write(
                &format!("codex/archived_sessions/old-{n}.jsonl.zst"),
                &encoded,
            );
        }
        let mut client = Client::new(&fixture.push_options(&receiver.url)).unwrap();
        client.watch_pass(&fixture.options).unwrap();
        assert_eq!(client.archives.jobs_len_for_test(), 4);
        assert!(client.catchup_pending);
        for n in 0..4 {
            let path = fixture.write(
                &format!("codex/archived_sessions/new-{n}.jsonl.zst"),
                &encoded,
            );
            fs::File::open(path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
                .unwrap();
        }
        for _ in 0..200 {
            client.watch_pass(&fixture.options).unwrap();
            if client.completed_inventory.is_some() {
                break;
            }
        }
        assert_eq!(
            client.completed_inventory.as_ref().map(BTreeSet::len),
            Some(8)
        );
        assert!(!client.catchup_pending);
        for n in 0..4 {
            for prefix in ["old", "new"] {
                let key = format!("codex/archived_sessions/{prefix}-{n}.jsonl");
                assert_eq!(client.state.files[&key].sent, raw.len() as u64);
            }
        }
    }

    #[test]
    fn old_generation_acks_persist_then_rebind_whole_and_log_after_receiver_upgrade() {
        let fixture = Fixture::new();
        let log = fixture.write("claude/projects/-work/old.jsonl", b"{}\n");
        let whole = fixture.write(
            "claude/sessions/42.json",
            b"{\"pid\":42,\"status\":\"idle\"}",
        );
        let (receiver, upgraded, reference) = generation_receiver(&fixture);
        let options = fixture.push_options(&receiver.url);
        let mut client = Client::new(&options).unwrap();
        assert_eq!(client.pass(&fixture.options).unwrap().files, 2);
        assert_eq!(receiver.len(), 2);
        assert_eq!(client.state.files.len(), 2);
        assert!(
            client
                .state
                .files
                .values()
                .all(|f| !f.confirmed && wire::is_generation(&f.generation))
        );
        for _ in 0..3 {
            reset_input_opens();
            assert_eq!(client.pass(&fixture.options).unwrap(), Report::default());
            assert!(input_opens().is_empty());
        }
        assert_eq!(
            receiver.len(),
            2,
            "negative support must keep old idle passes cheap"
        );
        drop(client);
        // A fresh client gets one probe, then negatively caches the old receiver.
        let mut client = Client::new(&options).unwrap();
        for _ in 0..3 {
            assert_eq!(client.pass(&fixture.options).unwrap(), Report::default());
        }
        assert_eq!(receiver.len(), 3);
        let attempts = receiver.from(2);
        assert_eq!(attempts.len(), 1);
        assert!(decode(&attempts[0]).is_empty() && !attempts[0].replace);
        drop(client);
        upgraded.store(true, Ordering::SeqCst);
        let mut client = Client::new(&options).unwrap();
        assert_eq!(client.pass(&fixture.options).unwrap(), Report::default());
        let binds = receiver.from(3);
        assert_eq!(
            binds.len(),
            2,
            "restart qualifies both saved unconfirmed cursor kinds"
        );
        for bind in &binds {
            assert!(decode(bind).is_empty() && !bind.replace);
            let source = if bind.path.ends_with(".jsonl") {
                &log
            } else {
                &whole
            };
            let raw = fs::read(source).unwrap();
            assert_eq!(bind.offset, raw.len() as u64);
            assert_eq!(bind.head_sha256, head_sha256(&raw));
            assert_eq!(
                fs::read(
                    reference
                        .machine_dir("fixture")
                        .join("claude")
                        .join(&bind.path)
                )
                .unwrap(),
                raw
            );
        }
        assert!(client.state.files.values().all(|f| f.confirmed));
        let persisted: State = serde_json::from_slice(&fs::read(&options.state).unwrap()).unwrap();
        assert!(persisted.files.values().all(|f| f.confirmed));
        reset_input_opens();
        assert_eq!(client.pass(&fixture.options).unwrap(), Report::default());
        assert!(input_opens().is_empty());
        assert_eq!(receiver.len(), 5);
    }

    #[test]
    fn positive_data_ack_promotes_legacy_generation_cache_without_restart() {
        let fixture = Fixture::new();
        let log = fixture.write("claude/projects/-work/growing.jsonl", b"{}\n");
        fixture.write("claude/sessions/42.json", b"{\"pid\":42}");
        let (receiver, upgraded, reference) = generation_receiver(&fixture);
        let mut client = Client::new(&fixture.push_options(&receiver.url)).unwrap();
        assert_eq!(client.pass(&fixture.options).unwrap().files, 2);
        upgraded.store(true, Ordering::SeqCst);
        fixture.append(&log, b"{\"new\":true}\n");
        let report = client.pass(&fixture.options).unwrap();
        assert_eq!(report.bytes, b"{\"new\":true}\n".len() as u64);
        assert_eq!(report.replaced, 0);
        assert_eq!(client.pass(&fixture.options).unwrap(), Report::default());
        let sent = receiver.from(2);
        assert_eq!(
            sent.len(),
            2,
            "data echo must enable the remaining whole-file bind"
        );
        let data = sent.iter().find(|a| !decode(a).is_empty()).unwrap();
        assert_eq!(data.offset, 3);
        assert_eq!(decode(data), b"{\"new\":true}\n");
        let bind = sent.iter().find(|a| decode(a).is_empty()).unwrap();
        assert_eq!(bind.path, "sessions/42.json");
        assert!(sent.iter().all(|a| !a.replace));
        assert!(client.state.files.values().all(|f| f.confirmed));
        assert_eq!(
            fs::read(
                reference
                    .machine_dir("fixture")
                    .join("claude/projects/-work/growing.jsonl")
            )
            .unwrap(),
            fs::read(log).unwrap()
        );
    }

    #[test]
    fn missing_resumable_proof_requires_replacement_even_for_an_empty_copy() {
        let fixture = Fixture::new();
        let path = fixture.write("claude/projects/-work/empty.jsonl", b"");
        let unknown = Length {
            length: 0,
            generation: None,
            head_sha256: None,
        };
        assert!(!resumable(&path, 0, &unknown).unwrap());
        let known = Length {
            head_sha256: Some(head_sha256(&[])),
            ..unknown
        };
        assert!(resumable(&path, 0, &known).unwrap());
    }

    #[test]
    fn capped_status_admits_new_acked_native_source_while_history_is_still_pending() {
        let fixture = Fixture::new();
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let options =
            fixture.push_options(&format!("http://{}", server.server_addr().to_ip().unwrap()));
        let lock = Arc::new(StateLock::acquire(&options.state).unwrap());
        let stop = Stop::new();
        let mut client = Client::new(&options)
            .unwrap()
            .with_stop(stop.clone())
            .with_lock(Arc::clone(&lock))
            .with_chunk(64);
        for index in 0..wire::MAX_STATUS_TARGETS - 1 {
            let relative = format!("projects/-work/cold-{index:04}.jsonl");
            let path = fixture.write(&format!("claude/{relative}"), b"{}\n");
            fs::File::open(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
                .unwrap();
            let stat = FileStat::from_metadata(&fs::metadata(&path).unwrap());
            // Prior confirmed cursors make this bounded fixture cheap. Their
            // missing receiver markers still cannot prove a provisional source.
            let mut file = FileState {
                sent: 3,
                raw_head: sha256_hex(b"{}\n"),
                generation: "b".repeat(32),
                confirmed: true,
                redacted_head: head_sha256(b"{}\n"),
                ..FileState::default()
            };
            file.set_stat(stat);
            client
                .state
                .files
                .insert(format!("claude/{relative}"), file);
        }
        let history = fixture.write("claude/projects/-work/pending.jsonl", &b"{}\n".repeat(200));
        fs::File::open(&history)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();
        let recent = fixture.root.join("codex/sessions/fresh.jsonl");
        let fresh_bytes =
            b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"fresh-native\"}}\n".to_vec();
        let receiver_dir = fixture.root.join("receiver");
        fs::create_dir_all(&receiver_dir).unwrap();
        let receiver = Arc::new(receiver::Receiver::new(&receiver_dir).unwrap());
        let sink = Arc::clone(&receiver);
        let listener = Arc::clone(&server);
        let (waiting, first_pending) = mpsc::channel();
        let (proof, proven) = mpsc::channel();
        let blocked = Arc::new(Mutex::new(Vec::<tiny_http::Request>::new()));
        let held = Arc::clone(&blocked);
        let http =
            thread::spawn(move || {
                let mut initial: Option<(tiny_http::Request, Append)> = None;
                let mut history_acks = 0;
                let mut fresh_acked = false;
                let mut cold_after_fresh = 0;
                for mut request in listener.incoming_requests() {
                    if request.method() == &tiny_http::Method::Head {
                        assert_eq!(request.url(), "/v1/push/status");
                        request
                            .respond(
                                Response::empty(405)
                                    .with_header(Header::from_bytes("Allow", "POST").unwrap()),
                            )
                            .unwrap();
                        continue;
                    }
                    let mut body = Vec::new();
                    request.as_reader().read_to_end(&mut body).unwrap();
                    match request.url() {
                        "/v1/push/append" => {
                            let append: Append = serde_json::from_slice(&body).unwrap();
                            if append.path == "projects/-work/pending.jsonl"
                                && history_acks == 0
                                && initial.is_none()
                            {
                                initial = Some((request, append));
                                waiting.send(()).unwrap();
                                continue;
                            }
                            if append.path == "projects/-work/pending.jsonl" && history_acks >= 4 {
                                held.lock().unwrap().push(request);
                                continue;
                            }
                            let answer = sink.append("fixture", &append);
                            assert_eq!(answer.status, 200);
                            if append.path == "projects/-work/pending.jsonl" {
                                history_acks += 1;
                                if fresh_acked {
                                    cold_after_fresh += 1;
                                }
                            }
                            if append.path == "sessions/fresh.jsonl"
                                && base64_decode(&append.bytes).unwrap().last() == Some(&b'\n')
                            {
                                fresh_acked = true;
                            }
                            request
                                .respond(Response::from_string(answer.body.to_string()))
                                .unwrap();
                        }
                        "/v1/push/status" => {
                            let observation: wire::Status = serde_json::from_slice(&body).unwrap();
                            let answer = sink.handle("fixture", receiver::Endpoint::Status, &body);
                            assert_eq!(answer.status, 200);
                            if let Some((pending, append)) = initial.take() {
                                assert_eq!(
                                    observation.targets.len(),
                                    wire::MAX_STATUS_TARGETS,
                                    "initial manifest is already full before fresh discovery"
                                );
                                assert_eq!(history_acks, 0);
                                request
                                    .respond(Response::from_string(answer.body.to_string()))
                                    .unwrap();
                                fs::create_dir_all(recent.parent().unwrap()).unwrap();
                                fs::write(&recent, &fresh_bytes).unwrap();
                                thread::sleep(Duration::from_millis(2100));
                                let accepted = sink.append("fixture", &append);
                                assert_eq!(accepted.status, 200);
                                history_acks = 1;
                                pending
                                    .respond(Response::from_string(accepted.body.to_string()))
                                    .unwrap();
                            } else {
                                let verified =
                                    answer.body["confirmed"].as_array().unwrap().iter().any(
                                        |target| {
                                            target["root"] == "codex"
                                                && target["path"] == "sessions/fresh.jsonl"
                                        },
                                    );
                                request
                                    .respond(Response::from_string(answer.body.to_string()))
                                    .unwrap();
                                if verified {
                                    assert!(
                                        fresh_acked
                                            && cold_after_fresh >= 2
                                            && !held.lock().unwrap().is_empty()
                                    );
                                    let path = sink
                                        .machine_dir("fixture")
                                        .join("codex/sessions/fresh.jsonl");
                                    assert_eq!(fs::read(&path).unwrap(), fresh_bytes);
                                    assert_eq!(
                                        semon_sessions::codex_native_id_prefix(
                                            &path,
                                            fresh_bytes.len() as u64
                                        )
                                        .unwrap()
                                        .as_deref(),
                                        Some("fresh-native")
                                    );
                                    proof.send(observation).unwrap();
                                }
                            }
                        }
                        route => panic!("unexpected route before complete history: {route}"),
                    }
                }
            });
        let progress = Arc::clone(&client.progress);
        let sessions = fixture.options.clone();
        let sender = thread::spawn(move || client.pass(&sessions));
        first_pending.recv_timeout(Duration::from_secs(10)).unwrap();
        let heartbeat =
            status::Heartbeat::start(&options, &stop, Arc::clone(&lock), progress).unwrap();
        let observation = proven.recv_timeout(Duration::from_secs(25)).unwrap();
        assert_eq!(observation.targets.len(), wire::MAX_STATUS_TARGETS);
        assert!(!observation.inventory_complete);
        assert_eq!(observation.targets[0].path, "sessions/fresh.jsonl");
        assert!(
            observation.targets[0].acked_bytes > 0
                && wire::is_generation(&observation.targets[0].generation)
        );
        assert!(
            !receiver
                .machine_dir("fixture")
                .join(receiver::FACTS_FILE)
                .exists(),
            "backfill must not commit early full facts"
        );
        assert!(
            fs::metadata(
                receiver
                    .machine_dir("fixture")
                    .join("claude/projects/-work/pending.jsonl")
            )
            .unwrap()
            .len()
                < fs::metadata(history).unwrap().len()
        );
        stop.stop();
        sender.join().unwrap().unwrap();
        drop(heartbeat);
        blocked.lock().unwrap().clear();
        drop(lock);
        server.unblock();
        http.join().unwrap();
    }

    #[test]
    fn magpie_receipt_sender_remembers_only_acknowledged_fingerprints() {
        let fixture = Fixture::new();
        let server = Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let options = fixture.push_options(&format!("http://{address}"));
        let hold = Hold::new(StateLock::acquire(&options.state).unwrap());
        let worker = thread::spawn(move || {
            for (status, expected) in [
                (507, "one"),
                (503, "one"),
                (401, "one"),
                (403, "one"),
                (200, "one"),
                (200, "two"),
                (200, ""),
            ] {
                let mut request = server
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/v1/push/magpie-cache-receipts");
                let body: serde_json::Value = serde_json::from_reader(request.as_reader()).unwrap();
                let pairs = if expected.is_empty() {
                    json!({})
                } else {
                    json!({"session": [expected]})
                };
                assert_eq!(body, json!({"version": 1, "pairs": pairs}));
                let reply = if status == 503 {
                    json!({"code": wire::RECEIVER_REBUILDING})
                } else {
                    json!({})
                };
                request
                    .respond(Response::from_string(reply.to_string()).with_status_code(status))
                    .unwrap();
            }
        });
        let write_receipt = |id: &str| {
            let line = json!({"session":"session", "response_id":id, "cache_unknown":true});
            fixture.write("routing/usage.jsonl", line.to_string().as_bytes())
        };
        let mut client = Client::new(&options).unwrap();
        client.magpie_routing_dir = Some(fixture.root.join("routing"));
        assert!(!client.push_magpie_cache_receipts(&hold).unwrap());
        let path = write_receipt("one");
        let mut backoff = WatchBackoff::default();
        for expected in ["storage full", "receiver rebuilding"] {
            let error = client
                .push_pass(&options.sessions, true, &hold)
                .unwrap_err();
            backoff.observe(Some(&error));
            assert_eq!(backoff.state, Some(expected));
            assert!(client.state.last_magpie_cache_receipts_sha256.is_none());
        }
        for status in [401, 403] {
            let error = client
                .push_pass(&options.sessions, true, &hold)
                .unwrap_err();
            assert!(error.contains(&format!("refused the token ({status})")));
        }
        assert!(client.push_magpie_cache_receipts(&hold).unwrap());

        // An in-place, same-size edit with the original mtime is invisible
        // to the metadata check. Re-parsing here would send the new pair.
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        write_receipt("two");
        let file = fs::File::open(&path).unwrap();
        file.set_modified(modified).unwrap();
        assert!(!client.push_magpie_cache_receipts(&hold).unwrap());

        file.set_modified(UNIX_EPOCH).unwrap();
        assert!(client.push_magpie_cache_receipts(&hold).unwrap());

        let mut restarted = Client::new(&options).unwrap();
        restarted.magpie_routing_dir = client.magpie_routing_dir;
        assert!(!restarted.push_magpie_cache_receipts(&hold).unwrap());
        fs::remove_file(path).unwrap();
        assert!(restarted.push_magpie_cache_receipts(&hold).unwrap());
        assert!(!restarted.push_magpie_cache_receipts(&hold).unwrap());
        worker.join().unwrap();
    }

    #[test]
    fn rejected_magpie_receipts_still_send_facts_and_t3_telemetry() {
        let fixture = Fixture::new();
        fixture.write(
            "routing/usage.jsonl",
            br#"{"session":"session","response_id":"one","cache_unknown":true}"#,
        );
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut options =
            fixture.push_options(&format!("http://{}", server.server_addr().to_ip().unwrap()));
        let db_path = fixture.root.join("t3.sqlite");
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(include_str!(
                "../../../tests/fixtures/compatibility/t3-telemetry.sql"
            ))
            .unwrap();
        options.t3_db = Some(db_path);
        let hold = Hold::new(StateLock::acquire(&options.state).unwrap());
        let stop = Stop::new();
        let mut client = Client::new(&options).unwrap().with_stop(stop.clone());
        client.magpie_routing_dir = Some(fixture.root.join("routing"));
        let worker = thread::spawn(move || {
            for (route, status) in [
                ("magpie-cache-receipts", 404),
                ("facts", 200),
                ("t3-telemetry", 200),
                ("magpie-cache-receipts", 404),
                ("facts", 200),
                ("magpie-cache-receipts", 400),
                ("facts", 200),
                ("magpie-cache-receipts", 200),
                ("facts", 200),
            ] {
                let mut request = server
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), format!("/v1/push/{route}"));
                io::copy(request.as_reader(), &mut io::sink()).unwrap();
                request
                    .respond(Response::from_string("{}").with_status_code(status))
                    .unwrap();
            }
        });
        for _ in 0..3 {
            push_running(&options, false, &stop, &hold, &mut client, None).unwrap();
            assert!(client.warned_missing_magpie_endpoint);
            assert!(client.state.last_magpie_cache_receipts_sha256.is_none());
        }
        assert!(client.state.last_t3_sha256.is_some());
        push_running(&options, false, &stop, &hold, &mut client, None).unwrap();
        assert!(client.state.last_magpie_cache_receipts_sha256.is_some());
        worker.join().unwrap();
    }

    #[test]
    fn oversized_magpie_receipts_preserve_watch_progress() {
        let fixture = Fixture::new();
        let receiver = receiver();
        let options = fixture.push_options(&receiver.url);
        let hold = Hold::new(StateLock::acquire(&options.state).unwrap());
        let mut client = Client::new(&options).unwrap().with_chunk(3);
        client.magpie_routing_dir = Some(fixture.root.join("routing"));
        let line = json!({
            "session":"session",
            "response_id":"a".repeat(semon_sessions::MAGPIE_CACHE_RECEIPTS_MAX_BYTES),
            "cache_unknown":true
        });
        fixture.write("routing/usage.jsonl", line.to_string().as_bytes());
        fixture.write(
            "claude/projects/-work/pending.jsonl",
            &b"{}\n".repeat(WATCH_BATCHES + 1),
        );

        let (report, acknowledged) = client.push_pass(&options.sessions, true, &hold).unwrap();
        assert_eq!(report.files, 1);
        assert_eq!(report.bytes, (3 * WATCH_BATCHES) as u64);
        assert!(client.catchup_pending);
        assert!(!acknowledged);
        assert!(client.state.last_magpie_cache_receipts_sha256.is_none());
    }

    #[test]
    fn transient_http_failures_retry_with_bounded_backoff() {
        fn run(
            responses: Vec<Option<u16>>,
        ) -> (
            std::result::Result<(u16, String), Failure>,
            Vec<Duration>,
            usize,
        ) {
            use std::net::TcpListener;
            let fixture = Fixture::new();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let expected = responses.len();
            let worker = thread::spawn(move || {
                use std::io::{Read, Write};
                for status in responses {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    loop {
                        let count = stream.read(&mut buffer).unwrap();
                        if count == 0 {
                            break;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        if let Some(body_start) = request
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .map(|offset| offset + 4)
                        {
                            let headers = String::from_utf8_lossy(&request[..body_start]);
                            let length = headers
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length: ")
                                        .and_then(|v| v.trim().parse::<usize>().ok())
                                })
                                .unwrap();
                            if request.len() >= body_start + length {
                                break;
                            }
                        }
                    }
                    if let Some(status) = status {
                        let body = "{}";
                        write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        stream.flush().unwrap();
                    }
                }
                expected
            });
            let client = Client::new(&fixture.push_options(&format!("http://{address}"))).unwrap();
            let mut waits = Vec::new();
            let result = client.post_wait("append", "{}".into(), |delay| {
                waits.push(delay);
                false
            });
            let count = worker.join().unwrap();
            (result, waits, count)
        }

        let (result, waits, count) = run(vec![Some(502), Some(200)]);
        assert_eq!(result.unwrap().0, 200);
        assert_eq!(count, 2);
        assert_eq!(waits, vec![Duration::from_millis(500)]);

        let (result, waits, count) = run(vec![None, Some(200)]);
        assert_eq!(result.unwrap().0, 200);
        assert_eq!(count, 2);
        assert_eq!(waits, vec![Duration::from_millis(500)]);

        let (result, waits, count) = run(vec![Some(502), Some(502), Some(502), Some(502)]);
        assert_eq!(result.unwrap().0, 502);
        assert_eq!(count, 4);
        assert_eq!(
            waits,
            vec![
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2)
            ]
        );
    }

    fn gzip(body: &[u8]) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn response_decoding_requires_an_advertised_success_and_checks_both_caps() {
        let ack = r#"{"confirmed":[]}"#;
        let mut encoded = gzip(ack.as_bytes());
        encoded.extend(gzip(b""));
        assert_eq!(
            decode_response_body(true, "gzip", encoded.clone()).unwrap(),
            ack
        );
        assert!(decode_response_body(false, "gzip", encoded.clone()).is_err());
        assert_eq!(
            decode_response_body(false, "identity", ack.as_bytes().to_vec()).unwrap(),
            ack
        );
        assert!(decode_response_body(true, "br", ack.as_bytes().to_vec()).is_err());
        assert!(decode_response_body(true, "gzip", gzip(b"")).is_err());
        assert!(decode_response_body(true, "identity", Vec::new()).is_err());
        assert!(decode_response_body(true, "identity", b"[[]]".to_vec()).is_err());
        assert!(decode_response_body(true, "identity", b"{}".to_vec()).is_err());
        encoded.extend(b"trailing garbage");
        assert!(decode_response_body(true, "gzip", encoded).is_err());

        let cap = receiver::MAX_BODY_BYTES;
        let mut oversized = ack.as_bytes().to_vec();
        oversized.resize(cap + 1, b' ');
        let encoded = gzip(&oversized);
        assert!(encoded.len() < cap);
        assert!(
            decode_response_body(true, "gzip", encoded)
                .unwrap_err()
                .contains("decoded response exceeds")
        );
        assert_eq!(
            decode_response_body(true, "gzip", gzip(&oversized[..cap]))
                .unwrap()
                .len(),
            cap
        );
        assert!(
            decode_response_body(true, "gzip", oversized)
                .unwrap_err()
                .starts_with("response exceeds")
        );
    }

    #[test]
    fn damaged_gzip_status_acks_retry_the_same_stored_observation() {
        const PATH: &str = "projects/-work/status.jsonl";
        const BYTES: &[u8] = b"{}\n";
        for damage in [
            "invalid header",
            "truncated",
            "truncated second member",
            "invalid checksum",
            "invalid acknowledgment",
            "non-200 gzip",
        ] {
            let fixture = Fixture::new();
            fixture.write(&format!("claude/{PATH}"), BYTES);
            let server = Server::http("127.0.0.1:0").unwrap();
            let options = fixture.push_options(&format!("http://{}", server.server_addr()));
            let receive_dir = fixture.root.join("receiver");
            fs::create_dir(&receive_dir).unwrap();
            let receiver = receiver::Receiver::new(&receive_dir).unwrap();
            let worker = thread::spawn(move || {
                let next_request = || {
                    server
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap()
                        .unwrap()
                };
                let mut request = next_request();
                assert_eq!(request.url(), "/v1/push/append");
                assert!(!request.headers().iter().any(|header| {
                    header.field.equiv("Accept-Encoding") || header.field.equiv("Content-Encoding")
                }));
                let mut body = Vec::new();
                request.as_reader().read_to_end(&mut body).unwrap();
                let append: Append = serde_json::from_slice(&body).unwrap();
                let expected = Append {
                    generation: append.generation.clone(),
                    relocation: None,
                    root: "claude".into(),
                    path: PATH.into(),
                    redactor_version: redact::VERSION,
                    offset: 0,
                    head_sha256: head_sha256(BYTES),
                    bytes: base64_encode(BYTES),
                    replace: false,
                };
                assert_eq!(body, serde_json::to_vec(&expected).unwrap());
                let appended = receiver.append("fixture", &append);
                assert_eq!(appended.status, 200);
                request
                    .respond(Response::from_string(appended.body.to_string()))
                    .unwrap();

                let mut receive_status = || {
                    let mut request = next_request();
                    assert_eq!(request.url(), "/v1/push/status");
                    assert!(request.headers().iter().any(|header| {
                        header.field.equiv("Accept-Encoding") && header.value.as_str() == "gzip"
                    }));
                    body.clear();
                    request.as_reader().read_to_end(&mut body).unwrap();
                    let reply = receiver.handle("fixture", receiver::Endpoint::Status, &body);
                    (request, body.clone(), reply)
                };
                let (request, first_body, stored) = receive_status();
                assert_eq!(stored.status, 200);
                assert_eq!(stored.body["confirmed"].as_array().unwrap().len(), 1);
                assert_eq!(stored.body["confirmed"][0]["path"], PATH);
                let ack = stored.body.to_string();
                let mut encoded = gzip(ack.as_bytes());
                match damage {
                    "invalid header" => encoded[0] = 0,
                    "truncated" => encoded.truncate(encoded.len() - 4),
                    "truncated second member" => {
                        let mut trailing = gzip(b"");
                        trailing.truncate(trailing.len() - 4);
                        encoded.extend(trailing);
                    }
                    "invalid checksum" => {
                        let checksum = encoded.len() - 8;
                        encoded[checksum] ^= 1;
                    }
                    "invalid acknowledgment" => encoded = gzip(br#"{"confirmed":["#),
                    _ => {}
                }
                request
                    .respond(
                        Response::from_data(encoded)
                            .with_status_code(if damage == "non-200 gzip" { 201 } else { 200 })
                            .with_header(Header::from_bytes("Content-Encoding", "gzip").unwrap()),
                    )
                    .unwrap();

                let (request, retry_body, conflict) = receive_status();
                assert_eq!(retry_body, first_body);
                assert_eq!(conflict.status, 409);
                request
                    .respond(Response::from_string(conflict.body.to_string()).with_status_code(409))
                    .unwrap();
            });

            let mut client = Client::new(&options).unwrap();
            assert_eq!(
                client.pass(&fixture.options).unwrap().bytes,
                BYTES.len() as u64
            );
            let persisted = fs::read(&options.state).unwrap();
            let key = format!("claude/{PATH}");
            let checkpoint = &client.state.files[&key];
            assert_eq!(checkpoint.sent, BYTES.len() as u64);
            assert!(wire::is_generation(&checkpoint.generation));
            assert!(checkpoint.confirmed);
            let generation = checkpoint.generation.clone();
            let observation = {
                let mut progress = client.progress.lock().unwrap();
                progress.sequence += 1;
                wire::Status {
                    version: 1,
                    observation_id: progress.observation_id.clone(),
                    sequence: progress.sequence,
                    observed_at_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64,
                    phase: progress.phase,
                    runtime: Facts {
                        version: semon_sessions::FACTS_VERSION,
                        ..Facts::default()
                    },
                    inventory_complete: progress.inventory_complete,
                    targets: progress.ordered_targets(),
                }
            };
            let mut waits = Vec::new();
            let result = client.post_wait(
                "status",
                serde_json::to_string(&observation).unwrap(),
                |delay| {
                    waits.push(delay);
                    false
                },
            );
            assert_eq!(
                result.unwrap(),
                (409, r#"{"error":"stale_observation"}"#.into()),
                "{damage}"
            );
            assert_eq!(waits, [Duration::from_millis(500)], "{damage}");
            assert_eq!(fs::read(&options.state).unwrap(), persisted);
            let checkpoint = &client.state.files[&key];
            assert_eq!(checkpoint.sent, BYTES.len() as u64);
            assert_eq!(checkpoint.generation, generation);
            assert!(checkpoint.confirmed);
            let progress = client.progress.lock().unwrap();
            assert_eq!(progress.sequence, observation.sequence);
            assert_eq!(progress.observation_id, observation.observation_id);
            assert_eq!(progress.ordered_targets(), observation.targets);
            worker.join().unwrap();
        }
    }

    #[test]
    fn limits_have_clear_messages_and_rate_limit_retries_the_same_body() {
        let fixture = Fixture::new();
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let worker = thread::spawn(move || {
            let mut bodies = Vec::new();
            for (status, body) in [
                (413, r#"{"error":"storage_limit","used":12,"limit":20}"#),
                (423, r#"{"error":"paused"}"#),
                (
                    507,
                    r#"{"error":"receiver volume full","code":"receiver_storage_full"}"#,
                ),
                (
                    507,
                    r#"{"error":"machine cap reached","code":"machine_storage_full"}"#,
                ),
                (429, r#"{"error":"rate_limited"}"#),
                (429, r#"{"error":"rate_limited"}"#),
                (200, "{}"),
                (413, r#"{"error":"body_too_large"}"#),
            ] {
                let mut request = server.recv().unwrap();
                let mut input = String::new();
                request.as_reader().read_to_string(&mut input).unwrap();
                bodies.push(input);
                request
                    .respond(
                        Response::from_string(body)
                            .with_status_code(status)
                            .with_header(Header::from_bytes("Retry-After", "17").unwrap()),
                    )
                    .unwrap();
            }
            bodies
        });
        let client = Client::new(&fixture.push_options(&url)).unwrap();
        let mut waits = Vec::new();
        let mut request = || {
            client.post_wait("append", "same request".into(), |duration| {
                waits.push(duration);
                false
            })
        };
        assert!(
            request()
                .err()
                .unwrap()
                .message()
                .contains("storage is full (used 12 of 20)")
        );
        assert!(
            request()
                .err()
                .unwrap()
                .message()
                .contains("paused by the owner")
        );
        assert!(
            request()
                .unwrap_err()
                .message()
                .starts_with("storage is full: receiver volume full")
        );
        assert!(
            request()
                .unwrap_err()
                .message()
                .starts_with("storage is full: machine cap reached")
        );
        assert_eq!(request().unwrap().0, 200);
        assert_eq!(
            request().unwrap().0,
            413,
            "oversized body is distinct from storage full"
        );
        assert_eq!(waits, vec![Duration::from_secs(17); 2]);
        assert!(
            worker
                .join()
                .unwrap()
                .iter()
                .all(|body| body == "same request")
        );
    }

    #[test]
    fn watch_does_not_exit_on_the_first_restricted_pass() {
        for (status, body) in [
            (423, r#"{"error":"paused"}"#),
            (
                503,
                r#"{"error":"pushes are paused while the receiver rebuilds history","code":"receiver_rebuilding"}"#,
            ),
            (413, r#"{"error":"storage_limit","used":12,"limit":20}"#),
            (
                507,
                r#"{"error":"receiver volume full","code":"receiver_storage_full"}"#,
            ),
            (
                507,
                r#"{"error":"machine cap reached","code":"machine_storage_full"}"#,
            ),
        ] {
            let fixture = Fixture::new();
            fixture.write("claude/projects/-work/transcript.jsonl", b"hello\n");
            let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
            let url = format!("http://{}", server.server_addr());
            let options = fixture.push_options(&url);
            let stop = Stop::new();
            let stopped = stop.clone();
            let (ended, result) = mpsc::channel();
            let push = thread::spawn(move || {
                ended.send(push_until(&options, true, &stopped)).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let mut request = server
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .expect("initial append or optional status");
                if request.method() == &tiny_http::Method::Head {
                    assert_eq!(request.url(), "/v1/push/status");
                    request
                        .respond(
                            Response::empty(405)
                                .with_header(Header::from_bytes("Allow", "POST").unwrap()),
                        )
                        .unwrap();
                    continue;
                }
                match request.url() {
                    "/v1/push/append" => {
                        request
                            .respond(Response::from_string(body).with_status_code(status))
                            .unwrap();
                        break;
                    }
                    "/v1/push/status" => {
                        let mut input = String::new();
                        request.as_reader().read_to_string(&mut input).unwrap();
                        let observation: wire::Status = serde_json::from_str(&input).unwrap();
                        assert!(observation.runtime.codex_rollouts.is_none());
                        request
                            .respond(Response::from_string("{\"confirmed\":[]}"))
                            .unwrap();
                    }
                    route => panic!("unexpected initial route: {route}"),
                }
            }
            // Restricted appends retain retry backoff while lightweight fresh
            // status continues. A partial pass must not publish full inventory.
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let mut request = server
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .expect("restricted-pass status heartbeat");
                if request.method() == &tiny_http::Method::Head {
                    assert_eq!(request.url(), "/v1/push/status");
                    request
                        .respond(
                            Response::empty(405)
                                .with_header(Header::from_bytes("Allow", "POST").unwrap()),
                        )
                        .unwrap();
                    continue;
                }
                assert_eq!(
                    request.url(),
                    "/v1/push/status",
                    "no append retry or premature full facts while restricted"
                );
                let mut input = String::new();
                request.as_reader().read_to_string(&mut input).unwrap();
                let observation: wire::Status = serde_json::from_str(&input).unwrap();
                assert!(observation.runtime.codex_rollouts.is_none());
                assert!(
                    observation
                        .targets
                        .iter()
                        .all(|target| target.acked_bytes == 0)
                );
                request
                    .respond(Response::from_string("{\"confirmed\":[]}"))
                    .unwrap();
                let expected = match status {
                    413 | 507 => wire::SyncPhase::StorageFull,
                    503 => wire::SyncPhase::WaitingToRetry,
                    _ => wire::SyncPhase::Paused,
                };
                if observation.phase == expected {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "restriction was not reflected in fresh status"
                );
            }
            assert!(
                server
                    .recv_timeout(Duration::from_millis(100))
                    .unwrap()
                    .is_none(),
                "a successful status must not clear append backoff"
            );
            assert!(matches!(
                result.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            stop.stop();
            assert!(result.recv_timeout(Duration::from_secs(2)).unwrap().is_ok());
            push.join().unwrap();
        }
    }

    #[test]
    fn drained_watch_bounds_a_stalled_request_and_drains_a_fast_one() {
        let fixture = Fixture::new();
        fixture.write("claude/projects/-work/transcript.jsonl", b"hello\n");
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let options = fixture.push_options(&url);
        let stop = Stop::new();
        let stopped = stop.clone();
        let (ended, result) = mpsc::channel();
        let drain_timeout = Duration::from_millis(200);
        let push = thread::spawn(move || {
            ended
                .send(push_until_drained_for(
                    &options,
                    true,
                    &stopped,
                    drain_timeout,
                ))
                .unwrap();
        });

        let mut request = loop {
            let request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("push request");
            if request.method() == &tiny_http::Method::Head {
                assert_eq!(request.url(), "/v1/push/status");
                request.respond(Response::empty(405)).unwrap();
                continue;
            }
            if request.url() == "/v1/push/append" {
                break request;
            }
            panic!("unexpected request: {}", request.url());
        };
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        let _: Append = serde_json::from_str(&body).unwrap();

        let started = Instant::now();
        stop.stop();
        assert!(matches!(
            result.recv_timeout(drain_timeout / 2),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(
            matches!(result.recv_timeout(Duration::from_secs(2)), Ok(Ok(()))),
            "push should return after its drain budget"
        );
        assert!(started.elapsed() >= drain_timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
        let state_path = fixture.root.join("state/push.json");
        if state_path.exists() {
            let state: State = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
            assert!(
                state.files.is_empty(),
                "an unacknowledged request must not advance the durable cursor"
            );
        }
        request.respond(Response::from_string("{}")).unwrap();
        push.join().unwrap();

        let fixture = Fixture::new();
        fixture.write("claude/projects/-work/transcript.jsonl", b"hello\n");
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let options = fixture.push_options(&url);
        let stop = Stop::new();
        let stopped = stop.clone();
        let (ended, result) = mpsc::channel();
        let push = thread::spawn(move || {
            ended
                .send(push_until_drained_for(
                    &options,
                    true,
                    &stopped,
                    Duration::from_secs(2),
                ))
                .unwrap();
        });
        let mut request = loop {
            let request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("push request");
            if request.method() == &tiny_http::Method::Head {
                assert_eq!(request.url(), "/v1/push/status");
                request.respond(Response::empty(405)).unwrap();
                continue;
            }
            if request.url() == "/v1/push/append" {
                break request;
            }
            panic!("unexpected request: {}", request.url());
        };
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        let append: Append = serde_json::from_str(&body).unwrap();
        stop.stop();
        let response_started = Instant::now();
        let receiver_dir = fixture.root.join("receiver");
        fs::create_dir_all(&receiver_dir).unwrap();
        let answer = receiver::Receiver::new(receiver_dir)
            .unwrap()
            .append("fixture", &append);
        request
            .respond(Response::from_string(answer.body.to_string()).with_status_code(answer.status))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match result.recv_timeout(Duration::from_millis(10)) {
                Ok(Ok(())) => break,
                Ok(Err(error)) => panic!("push failed: {error}"),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("push result channel closed"),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(heartbeat) = server.recv_timeout(Duration::from_millis(10)).unwrap()
                    {
                        assert_eq!(heartbeat.method(), &tiny_http::Method::Head);
                        assert_eq!(heartbeat.url(), "/v1/push/status");
                        heartbeat.respond(Response::empty(405)).unwrap();
                    }
                    assert!(
                        Instant::now() < deadline,
                        "push should return after its drain budget"
                    );
                }
            }
        }
        assert!(response_started.elapsed() < Duration::from_secs(1));
        push.join().unwrap();
        let state: State =
            serde_json::from_slice(&fs::read(fixture.root.join("state/push.json")).unwrap())
                .unwrap();
        assert_eq!(
            state
                .files
                .get("claude/projects/-work/transcript.jsonl")
                .map(|file| file.sent),
            Some(b"hello\n".len() as u64),
            "an acknowledged append must advance the durable cursor"
        );
    }

    #[test]
    fn watch_limit_backoff_logs_only_transitions_and_recovers() {
        let mut state = WatchBackoff::default();
        let full = "storage is full (used 12 of 20)";
        assert_eq!(state.observe(Some(full)), vec![full]);
        assert_eq!(state.delay(), Duration::from_secs(60));
        for expected in [120, 240, 480, 600, 600] {
            assert!(state.observe(Some(full)).is_empty());
            assert_eq!(state.delay(), Duration::from_secs(expected));
        }
        assert_eq!(state.observe(None), vec!["sending again"]);
        assert_eq!(state.delay(), PASS_EVERY);
        assert_eq!(state.observe(Some(full)), vec![full]);
        assert_eq!(state.delay(), Duration::from_secs(60), "new episode resets");
        assert!(state.observe(Some("append: unrelated failure")).is_empty());
        assert_eq!(state.delay(), Duration::from_secs(120));
        state.observe(None);
        let paused = "pushes are paused by the owner";
        assert_eq!(state.observe(Some(paused)), vec![paused]);
        assert!(state.observe(Some(paused)).is_empty());
        assert_eq!(state.observe(None), vec!["resumed"]);
        assert!(state.observe(None).is_empty());
        let rebuilding = "receiver is rebuilding history: pushes are paused";
        assert_eq!(state.observe(Some(rebuilding)), vec![rebuilding]);
        assert_eq!(state.delay(), Duration::from_secs(60));
        assert!(state.observe(Some(rebuilding)).is_empty());
        assert_eq!(state.delay(), Duration::from_secs(120));
        assert_eq!(state.observe(None), vec!["sending again"]);
    }

    fn decode(append: &Append) -> Vec<u8> {
        base64_decode(&append.bytes).unwrap()
    }

    #[test]
    fn unchanged_logs_are_not_opened_and_growth_uses_the_cached_head() {
        let fixture = Fixture::new();
        let receiver = receiver();
        let mut paths = Vec::new();
        for index in 0..50 {
            let contents = if index == 0 {
                let mut contents = vec![b'x'; LARGE_LINE_BYTES];
                contents.push(b'\n');
                contents
            } else {
                format!("file-{index:02}\n").into_bytes()
            };
            paths.push(fixture.write(
                &format!("claude/projects/-work/transcript-{index:02}.jsonl"),
                &contents,
            ));
        }

        let mut client = Client::new(&fixture.push_options(&receiver.url)).unwrap();
        reset_input_opens();
        let report = client.pass(&fixture.options).unwrap();
        assert_eq!(report.files, 50);
        assert!(receiver.len() >= 50);

        let after_initial = receiver.len();
        reset_input_opens();
        assert_eq!(client.pass(&fixture.options).unwrap().files, 0);
        assert!(input_opens().is_empty(), "an idle pass opened a transcript");
        assert_eq!(receiver.len(), after_initial, "an idle pass sent data");

        let appended = b"new line\n";
        fixture.append(&paths[0], appended);
        reset_input_opens();
        let report = client.pass(&fixture.options).unwrap();
        assert_eq!(report.files, 1);
        assert_eq!(report.bytes, appended.len() as u64);
        let opens = input_opens();
        assert_eq!(opens.len(), 1, "only the growing transcript should open");
        assert!(
            matches!(opens.get(&paths[0]).copied(), Some(1..=4)),
            "the cached head must avoid a fifth open: {opens:?}"
        );
        let sent = receiver.from(after_initial);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].offset, (LARGE_LINE_BYTES + 1) as u64);
        assert_eq!(decode(&sent[0]), appended);
        assert!(!sent[0].replace);

        let rewrite_path = &paths[18];
        let before = fs::metadata(rewrite_path).unwrap().modified().unwrap();
        let rewritten = b"edit-18\n";
        assert_eq!(rewritten.len(), b"file-18\n".len());
        fs::write(rewrite_path, rewritten).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while fs::metadata(rewrite_path).unwrap().modified().unwrap() == before
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        let after = fs::metadata(rewrite_path).unwrap().modified().unwrap();
        assert_ne!(after, before, "the fixture rewrite must change mtime");

        let before_rewrite = receiver.len();
        reset_input_opens();
        let report = client.pass(&fixture.options).unwrap();
        assert_eq!(report.replaced, 1);
        assert_eq!(report.bytes, rewritten.len() as u64);
        let sent = receiver.from(before_rewrite);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].replace);
        assert_eq!(decode(&sent[0]), rewritten);
        let opens = input_opens();
        assert_eq!(opens.len(), 1, "only the rewritten transcript should open");
        assert!(opens.contains_key(rewrite_path));

        reset_input_opens();
        assert_eq!(client.pass(&fixture.options).unwrap().files, 0);
        assert!(input_opens().is_empty());
    }

    #[test]
    fn state_without_stat_fields_loads_and_gets_one_full_check() {
        let fixture = Fixture::new();
        let path = fixture.write("claude/projects/-work/old.jsonl", b"already sent\n");
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let reference_dir = fixture.root.join("reference");
        fs::create_dir_all(&reference_dir).unwrap();
        let reference = receiver::Receiver::new(&reference_dir).unwrap();
        let bytes = b"already sent\n";
        let existing = Append {
            redactor_version: redact::VERSION,
            relocation: None,
            root: "claude".into(),
            path: "projects/-work/old.jsonl".into(),
            offset: 0,
            head_sha256: head_sha256(bytes),
            bytes: base64_encode(bytes),
            replace: false,
            generation: None,
        };
        assert_eq!(reference.append("legacy", &existing).status, 200);
        let worker = thread::spawn(move || {
            let mut request = server
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .expect("legacy generation negotiation");
            assert_eq!(request.url(), "/v1/push/append");
            let mut input = String::new();
            request.as_reader().read_to_string(&mut input).unwrap();
            let append: Append = serde_json::from_str(&input).unwrap();
            assert_eq!(append.offset, bytes.len() as u64);
            assert!(
                decode(&append).is_empty(),
                "an unchanged legacy cursor must not reupload history"
            );
            assert!(!append.replace);
            assert_eq!(append.head_sha256, head_sha256(bytes));
            assert!(
                append
                    .generation
                    .as_deref()
                    .is_some_and(wire::is_generation)
            );
            let answer = reference.append("legacy", &append);
            assert_eq!(answer.status, 200);
            assert_eq!(
                answer.body["generation"],
                append.generation.as_deref().unwrap()
            );
            request
                .respond(
                    Response::from_string(answer.body.to_string()).with_status_code(answer.status),
                )
                .unwrap();
            assert_eq!(
                fs::read(
                    reference
                        .machine_dir("legacy")
                        .join("claude/projects/-work/old.jsonl")
                )
                .unwrap(),
                bytes.as_slice()
            );
        });
        let key = "claude/projects/-work/old.jsonl";
        let files = BTreeMap::from([(
            key.to_owned(),
            json!({
                "sent": b"already sent\n".len(),
                "raw_head": sha256_hex(b"already sent\n")
            }),
        )]);
        let old_state = json!({
            "version": 1,
            "url": url,
            "files": files
        });
        let options = fixture.push_options(&url);
        fs::create_dir_all(options.state.parent().unwrap()).unwrap();
        fs::write(&options.state, old_state.to_string()).unwrap();

        let mut client = Client::new(&options).unwrap();
        assert_eq!(client.state.files[key].sent, b"already sent\n".len() as u64);
        assert!(!client.state.files[key].has_stat());
        reset_input_opens();
        assert_eq!(client.pass(&fixture.options).unwrap().files, 0);
        assert!(input_opens().get(&path).copied().unwrap_or_default() > 0);
        assert!(client.state.files[key].has_stat());
        assert!(client.state.files[key].confirmed);
        assert_eq!(client.state.files[key].sent, bytes.len() as u64);
        worker.join().unwrap();
        reset_input_opens();
        assert_eq!(client.pass(&fixture.options).unwrap().files, 0);
        assert!(
            input_opens().is_empty(),
            "qualified legacy cursors should use the stat cache on the next pass"
        );
    }

    #[test]
    fn a_refused_token_ends_the_watch_as_an_error_even_with_a_stop() {
        fn refused<T>() -> Result<T> {
            Err("append: the receiver refused the token (401)".to_owned())
        }
        fn failed() -> Result<Report> {
            Err("append: 500 down".to_owned())
        }
        let sent = || {
            Ok(Report {
                files: 1,
                bytes: 5,
                replaced: 0,
            })
        };

        let stopped = Stop::new();
        stopped.stop();
        assert_eq!(after_pass(refused(), &stopped), Some(refused()));
        assert_eq!(after_pass(failed(), &stopped), Some(Ok(())));
        assert_eq!(after_pass(sent(), &stopped), Some(Ok(())));

        let running = Stop::new();
        assert_eq!(after_pass(refused(), &running), Some(refused()));
        assert_eq!(after_pass(failed(), &running), None);
        assert_eq!(after_pass(sent(), &running), None);
    }
}

#[cfg(test)]
mod sync_status_tests {
    use super::*;
    use tiny_http::{Response, Server};

    fn answer_status_head(request: tiny_http::Request) -> Option<tiny_http::Request> {
        if request.method() == &tiny_http::Method::Head {
            assert_eq!(request.url(), "/v1/push/status");
            request
                .respond(
                    Response::empty(405)
                        .with_header(tiny_http::Header::from_bytes("Allow", "POST").unwrap()),
                )
                .unwrap();
            None
        } else {
            Some(request)
        }
    }

    #[test]
    fn blocked_full_facts_does_not_block_fresh_heartbeat_or_release_its_lock() {
        let root =
            std::env::temp_dir().join(format!("semon-heartbeat-facts-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let observations = Arc::new(Mutex::new(Vec::<wire::Status>::new()));
        let observed = Arc::clone(&observations);
        let listener = Arc::clone(&server);
        let http = thread::spawn(move || {
            for request in listener.incoming_requests() {
                let Some(mut request) = answer_status_head(request) else {
                    continue;
                };
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                observed
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str(&body).unwrap());
                request
                    .respond(Response::from_string(r#"{"confirmed":[]}"#))
                    .unwrap();
            }
        });
        let options = PushOptions {
            url,
            credential: Credential::Memory(Token::new("test-status-token").unwrap()),
            sessions: Options {
                claude_home: root.join("claude"),
                codex_home: root.join("codex"),
                copilot_home: root.join("copilot"),
                proc_root: root.join("proc"),
                cache: root.join("cache"),
                ..Options::default()
            },
            stream_cards: false,
            t3_db: None,
            antigravity: None,
            owner_log_targets: None,
            push_memory: false,
            push_memory_projects: std::collections::BTreeSet::new(),
            since: None,
            max_rate: None,
            state: root.join("push.json"),
        };
        let lock = Arc::new(StateLock::acquire(&options.state).unwrap());
        let stop = Stop::new();
        let (release, blocked) = mpsc::channel();
        let (entered, waiting) = mpsc::channel();
        let worker = FactsWorker::start_with(Arc::clone(&lock), move || {
            move || {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(Facts::default())
            }
        })
        .unwrap();
        worker.ask.send(()).unwrap();
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let heartbeat = status::Heartbeat::start(
            &options,
            &stop,
            Arc::clone(&lock),
            Arc::new(Mutex::new(status::Progress::default())),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(25);
        while observations.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let records = observations.lock().unwrap();
        assert!(records[1].observed_at_ms > records[0].observed_at_ms);
        assert!(records.iter().all(|s| s.runtime.codex_rollouts.is_none()));
        drop(records);
        stop.stop();
        drop(heartbeat);
        drop(worker);
        drop(lock);
        assert!(StateLock::acquire(&options.state).is_err());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if StateLock::acquire(&options.state).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        server.unblock();
        http.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ending_heartbeat_cancels_rate_limit_wait_and_releases_only_its_ownership() {
        let root =
            std::env::temp_dir().join(format!("semon-status-rate-stop-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let listener = Arc::clone(&server);
        let (seen, received) = mpsc::channel();
        let http = thread::spawn(move || {
            for request in listener.incoming_requests() {
                let Some(request) = answer_status_head(request) else {
                    continue;
                };
                request
                    .respond(
                        Response::from_string("{\"error\":\"rate_limited\"}")
                            .with_status_code(429)
                            .with_header(
                                tiny_http::Header::from_bytes("Retry-After", "60").unwrap(),
                            ),
                    )
                    .unwrap();
                seen.send(()).unwrap();
            }
        });
        let options = PushOptions {
            url: format!("http://{}", server.server_addr().to_ip().unwrap()),
            credential: Credential::Memory(Token::new("test-status-token").unwrap()),
            sessions: Options {
                claude_home: root.join("claude"),
                codex_home: root.join("codex"),
                copilot_home: root.join("copilot"),
                proc_root: root.join("proc"),
                cache: root.join("cache"),
                ..Options::default()
            },
            stream_cards: false,
            t3_db: None,
            antigravity: None,
            owner_log_targets: None,
            push_memory: false,
            push_memory_projects: std::collections::BTreeSet::new(),
            since: None,
            max_rate: None,
            state: root.join("push.json"),
        };
        let stop = Stop::new();
        let lock = Arc::new(StateLock::acquire(&options.state).unwrap());
        let heartbeat = status::Heartbeat::start(
            &options,
            &stop,
            Arc::clone(&lock),
            Arc::new(Mutex::new(status::Progress::default())),
        )
        .unwrap();
        received.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(heartbeat);
        drop(lock);
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if StateLock::acquire(&options.state).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!stop.is_stopped());
        server.unblock();
        http.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn applied_status_with_lost_ack_advances_sequence_on_the_next_fresh_submission() {
        let root =
            std::env::temp_dir().join(format!("semon-status-lost-ack-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let listener = Arc::clone(&server);
        let (seen, received) = mpsc::channel();
        let http = thread::spawn(move || {
            let mut previous = 0;
            for request in listener.incoming_requests() {
                let Some(mut request) = answer_status_head(request) else {
                    continue;
                };
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let status: wire::Status = serde_json::from_str(&body).unwrap();
                assert!(status.sequence > previous);
                previous = status.sequence;
                seen.send(status).unwrap();
                if previous == 1 {
                    drop(request);
                } else {
                    request
                        .respond(Response::from_string(r#"{"confirmed":[]}"#))
                        .unwrap();
                }
            }
        });
        let options = PushOptions {
            url: format!("http://{}", server.server_addr().to_ip().unwrap()),
            credential: Credential::Memory(Token::new("test-status-token").unwrap()),
            sessions: Options {
                claude_home: root.join("claude"),
                codex_home: root.join("codex"),
                copilot_home: root.join("copilot"),
                proc_root: root.join("proc"),
                cache: root.join("cache"),
                ..Options::default()
            },
            stream_cards: false,
            t3_db: None,
            antigravity: None,
            owner_log_targets: None,
            push_memory: false,
            push_memory_projects: std::collections::BTreeSet::new(),
            since: None,
            max_rate: None,
            state: root.join("push.json"),
        };
        let stop = Stop::new();
        let lock = Arc::new(StateLock::acquire(&options.state).unwrap());
        let heartbeat = status::Heartbeat::start(
            &options,
            &stop,
            Arc::clone(&lock),
            Arc::new(Mutex::new(status::Progress::default())),
        )
        .unwrap();
        let first = received.recv_timeout(Duration::from_secs(3)).unwrap();
        let next = received.recv_timeout(Duration::from_secs(15)).unwrap();
        assert_eq!(first.observation_id, next.observation_id);
        assert_eq!(next.sequence, 2);
        assert!(next.observed_at_ms > first.observed_at_ms);
        stop.stop();
        drop(heartbeat);
        drop(lock);
        server.unblock();
        http.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_completion_uses_only_current_targets_and_survives_retained_legacy_cursors() {
        let options = PushOptions {
            url: "http://127.0.0.1:1".into(),
            credential: Credential::Memory(Token::new("test-status-token").unwrap()),
            sessions: Options::default(),
            stream_cards: false,
            t3_db: None,
            antigravity: None,
            owner_log_targets: None,
            push_memory: false,
            push_memory_projects: std::collections::BTreeSet::new(),
            since: None,
            max_rate: None,
            state: std::env::temp_dir().join("semon-phase-unwritten.json"),
        };
        let mut client = Client::new(&options).unwrap();
        client.completed_inventory = Some(BTreeSet::from(["sessions/current.jsonl".into()]));
        client.committed_inventory = client.completed_inventory.clone();
        client
            .state
            .files
            .insert("codex/sessions/deleted.jsonl".into(), FileState::default());
        client.state.files.insert(
            "codex/sessions/current.jsonl".into(),
            FileState {
                confirmed: true,
                sent: 3,
                ..FileState::default()
            },
        );
        client.progress.lock().unwrap().inventory_complete = true;
        client.progress.lock().unwrap().targets.insert(
            "codex/sessions/current.jsonl".into(),
            wire::SyncTarget {
                root: "codex".into(),
                path: "sessions/current.jsonl".into(),
                generation: "a".repeat(32),
                target_bytes: 3,
                acked_bytes: 3,
                head_sha256: head_sha256(b"{}\n"),
            },
        );
        client.refresh_phase();
        assert_eq!(
            client.progress.lock().unwrap().phase,
            wire::SyncPhase::UpToDate
        );
        client.progress.lock().unwrap().phase = wire::SyncPhase::Syncing;
        client.refresh_phase();
        assert_eq!(
            client.progress.lock().unwrap().phase,
            wire::SyncPhase::UpToDate
        );
        client
            .progress
            .lock()
            .unwrap()
            .targets
            .values_mut()
            .next()
            .unwrap()
            .target_bytes += 3;
        client.progress.lock().unwrap().phase = wire::SyncPhase::Syncing;
        client.refresh_phase();
        assert_eq!(
            client.progress.lock().unwrap().phase,
            wire::SyncPhase::Syncing
        );
    }
}
