//! The receiving side of the push protocol (docs/push-protocol.md): the
//! reference implementation, over a directory. [`Receiver::append`] and
//! [`Receiver::facts`] each take a parsed request and return the documented
//! answer; [`Receiver::handle`] parses a request body first. Who the machine
//! is comes from the caller (`semon receive` takes it from the token), and a
//! request writes under that machine's directory only:
//!
//! - `DIR/machines/<name>/claude/…` and `DIR/machines/<name>/codex/…`: the
//!   copies of the input files, at their paths under each root;
//! - `DIR/machines/<name>/facts.json`: the machine's last facts;
//! - `DIR/machines/<name>/archive/`: the raw archive ([`Archive`]). Before a
//!   replace is acknowledged, the bytes it replaces (sealed or plain) are
//!   copied into an immutable zstd chain there, with the redactor version
//!   they were appended under (`redactor-versions/`; `unknown` for bytes
//!   stored before that was recorded). Native archive chains are not counted
//!   toward the cap; memory archive chains are.
//!
//! Every answer of 200 is durable: the file's data is on disk (fsync) before
//! it is given. An append that fails partway is cut back off, so the copy is
//! as it was. A replace is a rename, so the copy is the old one or the new
//! one, never a mix; when only the directory's sync after the rename fails,
//! the answer is 500 with the new copy in place, and it is counted as such. Appends to one file are serialized; different files
//! proceed in parallel. Each machine's copy may hold at most
//! [`Receiver::with_max_bytes`] bytes (20 GiB by default): a request that
//! would grow it past that gets 507. The receiver never follows a symbolic link under `DIR`: it
//! creates the directories itself, and refuses a request whose path meets a
//! link.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use semon_sessions::{
    Facts, ReceivedCustody,
    archive::{self, Archive},
    is_input_path, is_machine_name,
    sealed::{LogFile, record_custody},
    with_received_file_lock,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::wire::{
    AntigravityTelemetryPush, Append, CHUNK_BYTES, HEAD_BYTES, MAX_STATUS_TARGETS,
    RECEIVER_REBUILDING, Status, T3TelemetryPush, base64_decode, is_generation, sha256_hex,
};

/// Where each machine's copy lives under the receiver's directory.
pub const MACHINES_DIR: &str = "machines";
/// A machine's facts, in its directory.
pub const FACTS_FILE: &str = "facts.json";
/// A machine's latest T3 metadata snapshot.
pub const T3_TELEMETRY_FILE: &str = "t3-telemetry.json";
pub use semon_sessions::MAGPIE_CACHE_RECEIPTS_FILE;
/// Advisory notification for the analytics writer, beside the machines directory.
pub const WAKE_FILE: &str = "materialize.wake";
/// Beside each machine's copy: what each pushed file's bytes were
/// redacted with, one small file per pushed file.
const VERSIONS_DIR: &str = "redactor-versions";
/// The largest request body accepted: one append's 4 MiB of file bytes is
/// 5.34 MiB as base64, plus the JSON around it, rounded up to 6 MiB.
pub const MAX_BODY_BYTES: usize = 6 * 1024 * 1024;
const MEMORY_MANIFEST_BYTES: usize = 1 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryManifest {
    version: u8,
    generated_at: String,
    redactor_version: u8,
    entries: Vec<MemoryManifestEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryManifestEntry {
    path: String,
    sha256: String,
    bytes: u64,
    mtime_ms: u64,
}

fn is_memory_markdown_path(path: &str) -> bool {
    if path.len() > 1024
        || path.starts_with('/')
        || path.chars().any(|c| c == '\\' || c.is_control())
    {
        return false;
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || *p == ".seal")
        || parts
            .iter()
            .any(|p| p.ends_with(".seal") || p.ends_with(".key"))
    {
        return false;
    }
    let ["claude", project, file] = parts.as_slice() else {
        return false;
    };
    !project.is_empty()
        && file.strip_suffix(".md").is_some_and(|stem| {
            !stem.is_empty()
                && stem != "."
                && stem != ".."
                && !stem.ends_with(".seal")
                && !stem.ends_with(".key")
        })
}

fn validate_memory_manifest(bytes: &[u8]) -> Result<(), Refusal> {
    if bytes.len() > MEMORY_MANIFEST_BYTES {
        return Err(Refusal::TooLarge("memory manifest exceeds 1 MiB".into()));
    }
    let manifest: MemoryManifest = serde_json::from_slice(bytes)
        .map_err(|_| Refusal::Invalid("invalid memory manifest".into()))?;
    if manifest.version != 1
        || manifest.redactor_version != 1
        || chrono::DateTime::parse_from_rfc3339(&manifest.generated_at).is_err()
    {
        return Err(Refusal::Invalid("invalid memory manifest metadata".into()));
    }
    let mut paths = std::collections::HashSet::new();
    for entry in &manifest.entries {
        let _nonnegative_fields = (entry.bytes, entry.mtime_ms);
        if !is_memory_markdown_path(&entry.path)
            || !paths.insert(&entry.path)
            || !is_sha256_hex(&entry.sha256)
        {
            return Err(Refusal::Invalid("invalid memory manifest entry".into()));
        }
    }
    Ok(())
}

/// The most bytes one machine's copy may hold unless told otherwise.
pub const DEFAULT_MAX_BYTES: u64 = 20 * 1024 * 1024 * 1024;

static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WakeSignal {
    pub epoch: u64,
    pub sessions: u64,
    pub t3: u64,
}

pub(crate) struct WakeWriter {
    boot_ns: u64,
    sessions: AtomicU64,
    t3: AtomicU64,
    write_lock: Mutex<()>,
    warned: AtomicBool,
}

impl WakeWriter {
    pub(crate) fn new() -> Self {
        Self {
            boot_ns: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64,
            sessions: AtomicU64::new(0),
            t3: AtomicU64::new(0),
            write_lock: Mutex::new(()),
            warned: AtomicBool::new(false),
        }
    }

    pub(crate) fn bump_sessions(&self, dir: &Path) {
        self.bump(dir, &self.sessions);
    }

    pub(crate) fn bump_t3(&self, dir: &Path) {
        self.bump(dir, &self.t3);
    }

    fn bump(&self, dir: &Path, counter: &AtomicU64) {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        counter.fetch_add(1, Ordering::Relaxed);
        let signal = WakeSignal {
            epoch: self.boot_ns,
            sessions: self.sessions.load(Ordering::Relaxed),
            t3: self.t3.load(Ordering::Relaxed),
        };
        if let Err(error) = write_wake(dir, &signal)
            && !self.warned.swap(true, Ordering::Relaxed)
        {
            eprintln!("semon receive: writing {WAKE_FILE}: {error}");
        }
    }
}

fn write_wake(dir: &Path, signal: &WakeSignal) -> io::Result<()> {
    let temporary = dir.join(".materialize.wake.tmp");
    if let Err(error) = fs::remove_file(&temporary)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let mut file = create_new(&temporary)?;
    serde_json::to_writer(&mut file, signal)?;
    drop(file);
    fs::rename(temporary, dir.join(WAKE_FILE))
}

#[path = "receiver_antigravity.rs"]
mod antigravity;

/// The push protocol request routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// `POST <url>/v1/push/append`
    Append,
    /// `POST <url>/v1/push/facts`
    Facts,
    /// `POST <url>/v1/push/t3-telemetry`
    T3Telemetry,
    /// `POST <url>/v1/push/antigravity-telemetry`
    AntigravityTelemetry,
    /// `POST <url>/v1/push/owner-log`
    PushOwnerLog,
    /// `POST <url>/v1/push/magpie-cache-receipts`
    MagpieCacheReceipts,
    /// Optional partial observation; never commits full facts.
    Status,
}

impl Endpoint {
    /// The endpoint an HTTP request path names, exactly.
    pub fn from_path(path: &str) -> Option<Self> {
        match path {
            "/v1/push/append" => Some(Self::Append),
            "/v1/push/facts" => Some(Self::Facts),
            "/v1/push/t3-telemetry" => Some(Self::T3Telemetry),
            "/v1/push/antigravity-telemetry" => Some(Self::AntigravityTelemetry),
            "/v1/push/owner-log" => Some(Self::PushOwnerLog),
            "/v1/push/magpie-cache-receipts" => Some(Self::MagpieCacheReceipts),
            "/v1/push/status" => Some(Self::Status),
            _ => None,
        }
    }
}

/// An answer: its HTTP status and JSON body.
#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub(crate) fn new(status: u16, body: Value) -> Self {
        Self { status, body }
    }

    pub(crate) fn error(status: u16, message: impl Into<String>) -> Self {
        Self::new(status, json!({"error": message.into()}))
    }
}

/// Why a request wasn't applied, other than a 409.
#[derive(Debug)]
enum Refusal {
    /// 400: the body or the path is invalid.
    Invalid(String),
    /// 413: more file bytes than one request may carry.
    TooLarge(String),
    /// 503: a received Index rebuild has paused custody writes.
    Rebuilding,
    /// 507: the machine's copy would grow past its cap.
    Full(String),
    /// 500: the receiver's own storage failed.
    Storage(io::Error),
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self::Storage(error)
    }
}

/// A write that failed, and whether it changed the copy anyway.
#[derive(Debug)]
struct Failed {
    refusal: Refusal,
    changed: bool,
}

impl From<io::Error> for Failed {
    fn from(error: io::Error) -> Self {
        Self {
            refusal: Refusal::Storage(error),
            changed: false,
        }
    }
}

impl From<Refusal> for Failed {
    fn from(refusal: Refusal) -> Self {
        Self {
            refusal,
            changed: false,
        }
    }
}

impl Refusal {
    fn reply(self) -> Reply {
        match self {
            Self::Invalid(message) => Reply::error(400, message),
            Self::TooLarge(message) => Reply::error(413, message),
            Self::Rebuilding => Reply::new(
                503,
                json!({
                    "error": "pushes are paused while the receiver rebuilds history",
                    "code": RECEIVER_REBUILDING,
                }),
            ),
            Self::Full(message) => Reply::new(
                507,
                json!({"error": message, "code": "machine_storage_full"}),
            ),
            Self::Storage(error) if error.kind() == io::ErrorKind::StorageFull => Reply::new(
                507,
                json!({
                    "error": format!("the receiver's storage is full: {error}"),
                    "code": "receiver_storage_full",
                }),
            ),
            Self::Storage(error) => Reply::error(500, format!("the receiver's storage: {error}")),
        }
    }
}

/// A receiver's directory, the per-file locks that give each file one
/// writer at a time, and how many bytes each machine's copy holds.
pub struct Receiver {
    dir: PathBuf,
    locks: Locks,
    custody: Arc<ReceivedCustody>,
    max_bytes: u64,
    usage: Mutex<HashMap<String, u64>>,
    pub(crate) owner_log: Option<crate::owner_log_store::Store>,
    // The open directory holds the exclusive OS lock for this receiver's lifetime.
    _store_lock: fs::File,
}

impl Receiver {
    /// A receiver writing under `dir`, which must exist. What each machine's
    /// copy already holds is counted now, by a walk of `DIR/machines/`.
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        let store_lock = fs::File::open(&dir)?;
        store_lock.try_lock().map_err(|error| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "cannot start receiver for {}: store is locked by another receiver ({error})",
                    dir.display()
                ),
            )
        })?;
        let usage = measure(&dir.join(MACHINES_DIR));
        Ok(Self {
            dir,
            locks: Locks::default(),
            custody: Arc::default(),
            max_bytes: DEFAULT_MAX_BYTES,
            usage: Mutex::new(usage),
            owner_log: None,
            _store_lock: store_lock,
        })
    }

    /// Caps each machine's copy at `bytes`.
    pub fn with_max_bytes(mut self, bytes: u64) -> Self {
        self.max_bytes = bytes;
        self
    }

    /// The bytes `machine`'s copy holds, as counted.
    pub fn used_bytes(&self, machine: &str) -> u64 {
        self.usage().get(machine).copied().unwrap_or(0)
    }

    fn usage(&self) -> MutexGuard<'_, HashMap<String, u64>> {
        self.usage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts `growth` more bytes for `machine`, or refuses (507) when that
    /// would pass the cap.
    fn reserve(&self, machine: &str, growth: u64) -> Result<(), Refusal> {
        if growth == 0 {
            return Ok(());
        }
        let mut usage = self.usage();
        let used = usage.entry(machine.to_owned()).or_default();
        if used.saturating_add(growth) > self.max_bytes {
            return Err(Refusal::Full(format!(
                "{machine}'s copy holds {used} bytes; {growth} more would pass its {}-byte cap",
                self.max_bytes
            )));
        }
        *used += growth;
        Ok(())
    }

    /// Counts `bytes` fewer for `machine`.
    fn release(&self, machine: &str, bytes: u64) {
        if let Some(used) = self.usage().get_mut(machine) {
            *used = used.saturating_sub(bytes);
        }
    }

    /// Settles a reservation against the bytes actually retained. Growth
    /// beyond the reservation is counted even when the write has already
    /// passed the configured cap.
    fn settle_reserved(&self, machine: &str, reserved: u64, retained: u64) {
        if retained > reserved {
            let mut usage = self.usage();
            let used = usage.entry(machine.to_owned()).or_default();
            *used = used.saturating_add(retained - reserved);
        } else {
            self.release(machine, reserved - retained);
        }
    }

    /// Runs `write` with `grow` bytes reserved for `machine`: they stay
    /// counted, and `shrink` bytes are released, only if it changed the copy.
    ///
    /// A write that fails having changed the copy anyway (a replace renamed
    /// before its directory sync failed) counts as having succeeded.
    fn counted<T>(
        &self,
        machine: &str,
        grow: u64,
        shrink: u64,
        write: impl FnOnce() -> Result<T, Failed>,
    ) -> Result<T, Refusal> {
        self.reserve(machine, grow)?;
        match write() {
            Ok(value) => {
                self.release(machine, shrink);
                Ok(value)
            }
            Err(Failed { refusal, changed }) => {
                self.release(machine, if changed { shrink } else { grow });
                Err(refusal)
            }
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn received_custody(&self) -> Arc<ReceivedCustody> {
        Arc::clone(&self.custody)
    }

    /// `DIR/machines/<machine>`.
    pub fn machine_dir(&self, machine: &str) -> PathBuf {
        self.dir.join(MACHINES_DIR).join(machine)
    }

    /// Parses `body` as `endpoint`'s request and answers it for `machine`.
    /// A body that isn't the request's JSON is a 400.
    pub fn handle(&self, machine: &str, endpoint: Endpoint, body: &[u8]) -> Reply {
        if endpoint != Endpoint::MagpieCacheReceipts && body.len() > MAX_BODY_BYTES {
            return Reply::error(
                413,
                format!("the body is over the {MAX_BODY_BYTES}-byte limit"),
            );
        }
        match endpoint {
            Endpoint::Append => match serde_json::from_slice::<Append>(body) {
                Ok(append) => self.append(machine, &append),
                Err(error) => Reply::error(400, format!("the body is not an append: {error}")),
            },
            Endpoint::Status => match serde_json::from_slice::<Status>(body) {
                Ok(status) => self.status(machine, &status),
                Err(error) => Reply::error(400, format!("the body is not status: {error}")),
            },
            Endpoint::T3Telemetry => match serde_json::from_slice::<T3TelemetryPush>(body) {
                Ok(payload) => self
                    .try_t3_telemetry(machine, &payload)
                    .unwrap_or_else(Refusal::reply),
                Err(error) => Reply::error(400, format!("the body is not T3 telemetry: {error}")),
            },
            Endpoint::AntigravityTelemetry => {
                match serde_json::from_slice::<AntigravityTelemetryPush>(body) {
                    Ok(payload) if payload.is_valid() => self
                        .try_antigravity_telemetry(machine, payload)
                        .unwrap_or_else(Refusal::reply),
                    _ => Reply::error(400, "invalid Antigravity telemetry metadata"),
                }
            }
            Endpoint::PushOwnerLog => match &self.owner_log {
                Some(store) => store.push(machine, body),
                None => Reply::error(404, "unknown endpoint"),
            },
            Endpoint::MagpieCacheReceipts => self
                .try_magpie_cache_receipts(machine, body)
                .unwrap_or_else(Refusal::reply),
            Endpoint::Facts => match serde_json::from_slice::<Facts>(body) {
                Ok(facts) => self.facts(machine, &facts),
                Err(error) => Reply::error(400, format!("the body is not facts: {error}")),
            },
        }
    }

    /// `POST /v1/push/append` for `machine`: 200 `{length}` when applied,
    /// 409 `{length, head_sha256}` with this copy's length and head when
    /// `offset` isn't its length or the head doesn't match, 400 for an
    /// invalid body or path, 413 for more than 4 MiB of file bytes.
    pub fn append(&self, machine: &str, request: &Append) -> Reply {
        self.try_append(machine, request)
            .unwrap_or_else(Refusal::reply)
    }

    /// `POST /v1/push/facts` for `machine`: stores them atomically, and
    /// answers 200 `{}`.
    pub fn facts(&self, machine: &str, facts: &Facts) -> Reply {
        self.try_facts(machine, facts)
            .unwrap_or_else(Refusal::reply)
    }

    fn try_append(&self, machine: &str, request: &Append) -> Result<Reply, Refusal> {
        let _write = self.custody.admit_write().ok_or(Refusal::Rebuilding)?;
        check_machine(machine)?;
        let (root, path) = (request.root.as_str(), request.path.as_str());
        let memory = root == "memory";
        let manifest = memory && path == "manifest.json";
        let bytes = base64_decode(&request.bytes)
            .ok_or_else(|| Refusal::Invalid("bytes is not standard base64".into()))?;
        let memory_probe =
            memory && !request.replace && bytes.is_empty() && request.redactor_version == 1;
        if memory {
            if !manifest && !is_memory_markdown_path(path) {
                return Err(Refusal::Invalid("unsupported memory append path".into()));
            }
            if !memory_probe
                && (!request.replace || request.offset != 0 || request.redactor_version != 1)
            {
                return Err(Refusal::Invalid(
                    "memory appends require replace, offset 0 and redactor version 1".into(),
                ));
            }
        } else if !is_input_path(root, path) {
            return Err(Refusal::Invalid(format!(
                "{root}/{path} is not a supported push input path"
            )));
        }
        if bytes.len() > CHUNK_BYTES {
            return Err(Refusal::TooLarge(format!(
                "{} file bytes; one request carries at most {CHUNK_BYTES}",
                bytes.len()
            )));
        }
        if manifest && !memory_probe {
            validate_memory_manifest(&bytes)?;
        }
        if !is_sha256_hex(&request.head_sha256) {
            return Err(Refusal::Invalid(
                "head_sha256 is not a lowercase hex SHA-256".into(),
            ));
        }
        if request
            .generation
            .as_ref()
            .is_some_and(|g| !is_generation(g))
        {
            return Err(Refusal::Invalid("invalid transfer generation".into()));
        }
        if request.replace && request.offset != 0 {
            return Err(Refusal::Invalid("a replace starts at offset 0".into()));
        }
        if request.offset.checked_add(bytes.len() as u64).is_none() {
            return Err(Refusal::Invalid("offset is out of range".into()));
        }

        let target = self.machine_dir(machine).join(root).join(path);
        with_received_file_lock(&target, || {
            if memory_probe {
                self.probe_memory(machine, request)
            } else {
                self.write_append(machine, request, &bytes, manifest)
            }
        })
    }

    fn probe_memory(&self, machine: &str, request: &Append) -> Result<Reply, Refusal> {
        let mut parts = vec![MACHINES_DIR, machine, "memory"];
        let path_parts: Vec<_> = request.path.split('/').collect();
        parts.extend(path_parts.iter().take(path_parts.len() - 1).copied());
        let Some(parent) = self.walk_directories(&parts, false)? else {
            return Ok(memory_probe_conflict(0, &[]));
        };
        let name = path_parts.last().expect("validated memory path");
        let target = parent.join(name);
        let metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(memory_probe_conflict(0, &[]));
            }
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            return Err(Refusal::Invalid(format!(
                "{name} is a symbolic link on the receiver"
            )));
        }
        if !metadata.is_file() {
            return Err(Refusal::Invalid(format!(
                "{name} is not a regular file on the receiver"
            )));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let file = options.open(&target)?;
        if !same_file(&file.metadata()?, &fs::symlink_metadata(&target)?) {
            return Err(Refusal::Invalid(format!(
                "{name} changed while it was opened"
            )));
        }
        let length = file.metadata()?.len();
        let head = read_head(&file)?;
        let digest = sha256_hex(&head);
        if request.offset == length && digest == request.head_sha256 {
            Ok(Reply::new(
                200,
                serde_json::to_value(crate::wire::Length {
                    length,
                    head_sha256: None,
                    generation: None,
                })
                .expect("length serializes"),
            ))
        } else {
            Ok(memory_probe_conflict(length, &head))
        }
    }

    /// Applies a checked append, holding its file's lock.
    fn write_append(
        &self,
        machine: &str,
        request: &Append,
        bytes: &[u8],
        manifest: bool,
    ) -> Result<Reply, Refusal> {
        let mut parts = vec![MACHINES_DIR, machine, request.root.as_str()];
        parts.extend(request.path.split('/'));
        let (name, directories) = parts.split_last().expect("a path has a file name");
        let parent = self.directories(directories)?;
        let target = parent.join(name);

        let existing = open_existing(&target)?;
        let (length, head) = match &existing {
            Some(file) => (file.metadata()?.len(), read_head(file)?),
            None => (0, Vec::new()),
        };
        let native_marker = request.root != "memory";
        let marker_base = self.machine_dir(machine).join("sync-generations");
        let marker_dir = if native_marker
            && (request.generation.is_some() || fs::symlink_metadata(&marker_base).is_ok())
        {
            self.directories(&[MACHINES_DIR, machine, "sync-generations"])?
        } else {
            marker_base
        };
        let marker_name = format!(
            "{}.json",
            sha256_hex(format!("{}/{}", request.root, request.path).as_bytes())
        );
        let marker_path = marker_dir.join(&marker_name);
        let marker_present = native_marker && fs::symlink_metadata(&marker_path).is_ok();
        let previous = if native_marker {
            read_generation(&marker_path)?
        } else {
            None
        };
        let current_generation = previous
            .filter(|g| {
                g.length == length
                    && g.head_sha256 == sha256_hex(&head)
                    && existing
                        .as_ref()
                        .and_then(|f| f.metadata().ok())
                        .is_some_and(|m| crate::FileStat::from_metadata(&m) == g.identity)
            })
            .map(|g| g.generation);
        let conflict = || {
            Reply::new(
                409,
                serde_json::to_value(crate::wire::Length {
                    length,
                    head_sha256: if marker_present && current_generation.is_none() {
                        None
                    } else {
                        Some(sha256_hex(&head))
                    },
                    generation: current_generation.clone(),
                })
                .expect("length serializes"),
            )
        };
        if !request.replace
            && (request.offset != length || (marker_present && current_generation.is_none()))
        {
            return Ok(conflict());
        }
        if !request.replace
            && current_generation.is_some()
            && request.generation.is_some()
            && request.generation != current_generation
        {
            return Ok(conflict());
        }
        // The head of the copy as it will be: the first min(4096, offset +
        // len) bytes of what it holds up to `offset`, then `bytes`.
        let mut next = if request.replace {
            Vec::new()
        } else {
            head.clone()
        };
        let take = bytes.len().min(HEAD_BYTES - next.len());
        next.extend_from_slice(&bytes[..take]);
        if sha256_hex(&next) != request.head_sha256 {
            return Ok(conflict());
        }

        // Custody comes before anything is changed: a failed preservation
        // leaves the copy as it was. Provenance follows the bytes that land:
        // a write of no bytes contributes no version.
        let versions = self.versions_directory(machine)?;
        let version_path = versions.join(&marker_name);
        let stored = read_redactor_version(&version_path)?;
        let incoming = request.redactor_version.to_string();
        let held = match (length > 0, &stored) {
            (false, _) => None,
            (true, Some(version)) => Some(version.clone()),
            (true, None) => Some(archive::UNKNOWN_REDACTOR.to_owned()),
        };
        let contributes = !bytes.is_empty();
        // Until a replace lands, the file may hold either version's bytes.
        let interim = match &held {
            Some(held) if contributes && *held != incoming => archive::MIXED_REDACTOR.to_owned(),
            _ => incoming.clone(),
        };
        let write_interim = contributes && stored.as_deref() != Some(interim.as_str());
        let memory_archive = request.root == "memory";
        let archive_source = format!("{}/{}", request.root, request.path);
        let archive_before = if memory_archive {
            archive::memory_source_storage_size(
                &self.machine_dir(machine).join(archive::DIR),
                &archive_source,
            )
        } else {
            0
        };
        let archive_reservation = if memory_archive && request.replace && length > 0 {
            length.saturating_add(length / 128).saturating_add(4096)
        } else {
            0
        };
        let new_length = bytes.len() as u64 + if request.replace { 0 } else { request.offset };
        let old_marker = if native_marker {
            fs::symlink_metadata(&marker_path).map_or(0, |m| m.len())
        } else {
            0
        };
        let old_total = length.saturating_add(old_marker);
        let reserved_total = new_length.saturating_add(if request.generation.is_some() {
            1024
        } else {
            0
        });
        let reservation = reserved_total.saturating_sub(old_total);
        self.reserve(machine, reservation.saturating_add(archive_reservation))?;
        if request.replace && length > 0 {
            let key = format!("{}/{}", request.root, request.path);
            let version = held.as_deref().unwrap_or(archive::UNKNOWN_REDACTOR);
            if let Err(error) = self.preserve(machine, &target, &key, version) {
                let retained = if memory_archive {
                    archive::memory_source_storage_size(
                        &self.machine_dir(machine).join(archive::DIR),
                        &archive_source,
                    )
                    .saturating_sub(archive_before)
                } else {
                    0
                };
                self.release(machine, reservation);
                self.settle_reserved(machine, archive_reservation, retained);
                return Err(error);
            }
        }
        let archive_growth = if memory_archive {
            archive::memory_source_storage_size(
                &self.machine_dir(machine).join(archive::DIR),
                &archive_source,
            )
            .saturating_sub(archive_before)
        } else {
            0
        };
        self.settle_reserved(machine, archive_reservation, archive_growth);
        let mut mutated = false;
        let outcome = (|| -> Result<(), Refusal> {
            if write_interim {
                write_redactor_version(&versions, &marker_name, &interim)?;
            }
            // Invalidate durably before admitted data mutation.
            match if native_marker {
                fs::remove_file(&marker_path)
            } else {
                Err(io::Error::from(io::ErrorKind::NotFound))
            } {
                Ok(()) => sync_dir(&marker_dir)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if request.replace {
                let write = if manifest {
                    replace_manifest(&parent, name, bytes)
                } else {
                    replace_file(&parent, name, bytes)
                };
                write.map_err(|e| {
                    mutated = e.changed;
                    e.refusal
                })?;
                mutated = true;
            } else {
                let created = existing.is_none();
                let mut file = match existing {
                    Some(file) => file,
                    None => create_new(&target)?,
                };
                append_durably(
                    &mut file,
                    request.offset,
                    bytes,
                    created.then_some(parent.as_path()),
                )
                .map_err(|e| {
                    mutated = e.changed;
                    e.refusal
                })?;
                mutated = true;
            }
            if native_marker && let Some(generation) = &request.generation {
                let marker = Generation {
                    generation: generation.clone(),
                    length: new_length,
                    head_sha256: sha256_hex(&next),
                    identity: crate::FileStat::from_metadata(&fs::metadata(&target)?),
                };
                let bytes =
                    serde_json::to_vec(&marker).map_err(|e| Refusal::Invalid(e.to_string()))?;
                if bytes.len() > 1024 {
                    return Err(Refusal::TooLarge("generation metadata too large".into()));
                }
                replace_file(&marker_dir, &marker_name, &bytes).map_err(|e| e.refusal)?;
            }
            Ok(())
        })();
        // Settle from bounded owned-path metadata even after a partial failure.
        let actual = fs::symlink_metadata(&target)
            .map_or(0, |m| m.len())
            .saturating_add(if native_marker {
                fs::symlink_metadata(&marker_path).map_or(0, |m| m.len())
            } else {
                0
            });
        let release = if actual >= old_total {
            reservation.saturating_sub(actual - old_total)
        } else {
            reservation.saturating_add(old_total - actual)
        };
        self.release(machine, release);
        if outcome.is_err() && !mutated && write_interim {
            // The copy is as it was, and so is its provenance. A restore that
            // fails leaves `mixed`, which claims nothing false.
            let _ = match &stored {
                Some(version) => write_redactor_version(&versions, &marker_name, version),
                None => fs::remove_file(&version_path).map_err(Refusal::from),
            };
        }
        outcome?;
        if request.replace && interim != incoming {
            write_redactor_version(&versions, &marker_name, &incoming)?;
        }
        Ok(Reply::new(
            200,
            serde_json::to_value(crate::wire::Length {
                length: new_length,
                head_sha256: None,
                generation: request.generation.clone(),
            })
            .expect("length serializes"),
        ))
    }

    /// Copies the logical bytes of `target`, as [`LogFile`] reads them
    /// (plain or sealed), into a new chain of `key`, and tells its seal that
    /// a chain now holds them, so that retiring the seal can remove its
    /// segments. `version` is the redactor version of those bytes.
    fn preserve(
        &self,
        machine: &str,
        target: &Path,
        key: &str,
        version: &str,
    ) -> Result<(), Refusal> {
        let mut log = LogFile::open(target)?;
        let raw = Archive::new(self.machine_dir(machine).join(archive::DIR));
        if let Some(chain) = raw.preserve(key, &mut log, version)? {
            // A seal left by other content is not certified, and keeps its segments.
            record_custody(target, &raw, key, &chain)?;
        }
        Ok(())
    }

    /// `DIR/machines/<machine>/redactor-versions`, made if it is new.
    fn versions_directory(&self, machine: &str) -> Result<PathBuf, Refusal> {
        let machine_dir = self.machine_dir(machine);
        let dir = machine_dir.join(VERSIONS_DIR);
        match fs::symlink_metadata(&dir) {
            Ok(meta) => check_directory(&meta, VERSIONS_DIR)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Err(error) = create_dir(&dir)
                    && error.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(error.into());
                }
                sync_dir_now(&machine_dir)?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(dir)
    }

    /// Stores partial observations separately. Returned confirmed targets have
    /// been checked under the same locks as append, including a durable marker.
    pub fn status(&self, machine: &str, status: &Status) -> Reply {
        self.try_status(machine, status)
            .unwrap_or_else(Refusal::reply)
    }

    fn try_status(&self, machine: &str, status: &Status) -> Result<Reply, Refusal> {
        check_machine(machine)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        if status.version != 1
            || !is_generation(&status.observation_id)
            || status.sequence == 0
            || status.targets.len() > MAX_STATUS_TARGETS
            || status.observed_at_ms > now.saturating_add(60_000)
            || status.observed_at_ms < now.saturating_sub(60_000)
            || status.runtime.push_observation_id.is_some()
            || status.runtime.push_sequence.is_some()
            || status.runtime.codex_rollouts.is_some()
            || status.runtime.codex_provisional_rollouts.is_some()
            || !status.runtime.repos.is_empty()
            || !status.runtime.repo_ids.is_empty()
            || !status.runtime.reported_runs.is_empty()
            || !status.runtime.stream_cards.is_empty()
        {
            return Err(Refusal::Invalid("invalid partial observation".into()));
        }
        let mut unique = std::collections::BTreeSet::new();
        for target in &status.targets {
            if !is_input_path(&target.root, &target.path)
                || !unique.insert((&target.root, &target.path))
                || target.acked_bytes > target.target_bytes
                || !is_sha256_hex(&target.head_sha256)
                || !(is_generation(&target.generation)
                    || (target.generation.is_empty() && target.acked_bytes == 0))
            {
                return Err(Refusal::Invalid("invalid sync target".into()));
            }
        }
        self.locks.with(&format!("{machine}/status.json"), || {
            let dir = self.directories(&[MACHINES_DIR, machine])?;
            let fence = read_stored_facts(&dir.join(FACTS_FILE))?;
            if fence.as_ref().is_some_and(|facts| facts.push_observation_id.as_ref() == Some(&status.observation_id) && facts.push_sequence.is_some_and(|seq| status.sequence <= seq)) {
                return Ok(Reply::new(409, json!({"error":"stale_observation"})));
            }
            let prior = read_stored_status(&dir.join("status.json"))?;
            let mut retired = prior.as_ref().map_or_else(Vec::new, |p| p.retired.clone());
            retired.retain(|(_, at)| *at >= now.saturating_sub(60_000));
            if retired.iter().any(|(id, _)| id == &status.observation_id) { return Ok(Reply::new(409, json!({"error":"stale_observation"}))); }
            if let Some(prior) = prior {
                if status.observed_at_ms <= prior.observation.observed_at_ms || (status.observation_id == prior.observation.observation_id && status.sequence <= prior.observation.sequence) {
                    return Ok(Reply::new(409, json!({"error":"stale_observation"})));
                }
                if status.observation_id != prior.observation.observation_id { retired.push((prior.observation.observation_id, prior.observation.observed_at_ms)); }
            }
            if retired.len() > 64 { return Err(Refusal::Invalid("too many recent observation epochs".into())); }
            let mut confirmed = Vec::new();
            for (index, target) in status.targets.iter().enumerate() {
                if target.acked_bytes == 0 {
                    continue;
                }
                let path = self.machine_dir(machine).join(&target.root).join(&target.path);
                let verified = with_received_file_lock(&path, || -> Result<bool, Refusal> {
                    let Some(marker_dir) = self.walk_directories(&[MACHINES_DIR, machine, "sync-generations"], false)? else {
                        return Ok(false);
                    };
                    let marker_path = marker_dir.join(format!(
                        "{}.json",
                        sha256_hex(format!("{}/{}", target.root, target.path).as_bytes())
                    ));
                    let Some(marker) = read_generation(&marker_path)? else {
                        return Ok(false);
                    };
                    if marker.generation != target.generation || marker.length < target.acked_bytes
                    {
                        return Ok(false);
                    }
                    let mut parts = vec![MACHINES_DIR, machine, target.root.as_str()];
                    parts.extend(target.path.split('/'));
                    let (name, dirs) = parts.split_last().expect("target path");
                    let Some(parent) = self.walk_directories(dirs, false)? else {
                        return Ok(false);
                    };
                    let path = parent.join(name);
                    let Some(file) = open_existing(&path)? else {
                        return Ok(false);
                    };
                    let metadata = file.metadata()?;
                    if metadata.len() != marker.length || crate::FileStat::from_metadata(&metadata) != marker.identity {
                        return Ok(false);
                    }
                    let head = read_head(&file)?;
                    if sha256_hex(&head) != marker.head_sha256
                        || sha256_hex(&head[..head.len().min(target.acked_bytes as usize)])
                            != target.head_sha256
                    {
                        return Ok(false);
                    }
                    if target.path.ends_with(".jsonl") {
                        let mut log = semon_sessions::sealed::LogFile::open(&path)?;
                        log.seek(SeekFrom::Start(target.acked_bytes - 1))?;
                        let mut last = [0];
                        log.read_exact(&mut last)?;
                        if last[0] != b'\n' {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                if verified {
                    confirmed.push(index);
                }
            }
            let stored = StoredStatus {
                observation: status.clone(),
                confirmed,
                retired,
            };
            let bytes = serde_json::to_vec(&stored).map_err(|e| Refusal::Invalid(e.to_string()))?;
            if bytes.len() > MAX_BODY_BYTES {
                return Err(Refusal::TooLarge("stored status too large".into()));
            }
            let old = fs::symlink_metadata(dir.join("status.json")).map_or(0, |m| m.len());
            let new = bytes.len() as u64;
            self.counted(machine, new.saturating_sub(old), old.saturating_sub(new), || replace_file(&dir, "status.json", &bytes))?;
            Ok(Reply::new(200, json!({"confirmed": stored.confirmed.iter().map(|index| &status.targets[*index]).collect::<Vec<_>>()})))
        })
    }

    fn try_facts(&self, machine: &str, facts: &Facts) -> Result<Reply, Refusal> {
        let _write = self.custody.admit_write().ok_or(Refusal::Rebuilding)?;
        check_machine(machine)?;
        if !facts.stream_cards.is_empty() && facts.version != semon_sessions::FACTS_VERSION {
            return Err(Refusal::Invalid(
                "unsupported stream card facts version".into(),
            ));
        }
        if facts.codex_provisional_rollouts.is_some() {
            return Err(Refusal::Invalid(
                "authoritative facts cannot carry a provisional overlay".into(),
            ));
        }
        let bytes =
            serde_json::to_vec(facts).map_err(|error| Refusal::Invalid(error.to_string()))?;
        let paired = match (&facts.push_observation_id, facts.push_sequence) {
            (None, None) => true,
            (Some(id), Some(sequence)) => is_generation(id) && sequence > 0,
            _ => false,
        };
        if !paired {
            return Err(Refusal::Invalid("invalid full-facts fence".into()));
        }
        self.locks.with(&format!("{machine}/status.json"), || {
            let dir = self.directories(&[MACHINES_DIR, machine])?;
            let prior = read_stored_status(&dir.join("status.json"))?;
            if let Some(id) = &facts.push_observation_id {
                if prior
                    .as_ref()
                    .is_some_and(|p| p.retired.iter().any(|(old, _)| old == id))
                {
                    return Ok(Reply::new(409, json!({"error":"stale_observation"})));
                }
                if read_stored_facts(&dir.join(FACTS_FILE))?.is_some_and(|p| {
                    p.push_observation_id.as_ref() == Some(id)
                        && p.push_sequence >= facts.push_sequence
                }) {
                    return Ok(Reply::new(409, json!({"error":"stale_observation"})));
                }
            }
            let reply = self.locks.with(&format!("{machine}/{FACTS_FILE}"), || {
                self.write_facts(machine, &bytes)
            })?;
            if let Some(mut prior) = prior {
                prior.confirmed.clear();
                let updated =
                    serde_json::to_vec(&prior).map_err(|e| Refusal::Invalid(e.to_string()))?;
                let old = fs::symlink_metadata(dir.join("status.json")).map_or(0, |m| m.len());
                let new = updated.len() as u64;
                self.counted(
                    machine,
                    new.saturating_sub(old),
                    old.saturating_sub(new),
                    || replace_file(&dir, "status.json", &updated),
                )?;
            }
            Ok(reply)
        })
    }

    fn try_t3_telemetry(&self, machine: &str, payload: &T3TelemetryPush) -> Result<Reply, Refusal> {
        let _write = self.custody.admit_write().ok_or(Refusal::Rebuilding)?;
        check_machine(machine)?;
        payload
            .validate()
            .map_err(|error| Refusal::Invalid(error.into()))?;
        let bytes =
            serde_json::to_vec(payload).map_err(|error| Refusal::Invalid(error.to_string()))?;
        if bytes.len() > MAX_BODY_BYTES {
            return Err(Refusal::TooLarge(format!(
                "T3 telemetry is over the {MAX_BODY_BYTES}-byte limit"
            )));
        }
        self.write_snapshot(machine, T3_TELEMETRY_FILE, &bytes)
    }

    fn try_magpie_cache_receipts(&self, machine: &str, bytes: &[u8]) -> Result<Reply, Refusal> {
        let _write = self.custody.admit_write().ok_or(Refusal::Rebuilding)?;
        check_machine(machine)?;
        semon_sessions::validate_magpie_cache_receipts(bytes).map_err(Refusal::Invalid)?;
        self.write_snapshot(machine, MAGPIE_CACHE_RECEIPTS_FILE, bytes)
    }

    fn write_snapshot(&self, machine: &str, name: &str, bytes: &[u8]) -> Result<Reply, Refusal> {
        self.locks.with(&format!("{machine}/{name}"), || {
            let dir = self.directories(&[MACHINES_DIR, machine])?;
            let old = match fs::symlink_metadata(dir.join(name)) {
                Ok(meta) if meta.is_file() => meta.len(),
                Ok(_) => {
                    return Err(Refusal::Invalid(format!("{name} is not a regular file")));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error.into()),
            };
            let new = bytes.len() as u64;
            self.counted(
                machine,
                new.saturating_sub(old),
                old.saturating_sub(new),
                || replace_file(&dir, name, bytes),
            )?;
            Ok(Reply::new(200, json!({})))
        })
    }

    fn write_facts(&self, machine: &str, bytes: &[u8]) -> Result<Reply, Refusal> {
        let dir = self.directories(&[MACHINES_DIR, machine])?;
        match fs::symlink_metadata(dir.join(FACTS_FILE)) {
            Ok(meta) if meta.is_dir() => {
                return Err(Refusal::Invalid(format!("{FACTS_FILE} is a directory")));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let old = fs::symlink_metadata(dir.join(FACTS_FILE)).map_or(0, |meta| meta.len());
        let new = bytes.len() as u64;
        // A rename replaces a link at the name; it never writes through one.
        self.counted(
            machine,
            new.saturating_sub(old),
            old.saturating_sub(new),
            || replace_file(&dir, FACTS_FILE, bytes),
        )?;
        Ok(Reply::new(200, json!({})))
    }

    fn directories(&self, parts: &[&str]) -> Result<PathBuf, Refusal> {
        Ok(self
            .walk_directories(parts, true)?
            .expect("creates missing directories"))
    }

    fn walk_directories(&self, parts: &[&str], create: bool) -> Result<Option<PathBuf>, Refusal> {
        // The receiver root is single-writer, enforced by Receiver's exclusive store lock.
        let mut dir = self.dir.clone();
        for part in parts {
            let parent = dir.clone();
            dir.push(part);
            match fs::symlink_metadata(&dir) {
                Ok(meta) => check_directory(&meta, part)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound && !create => {
                    return Ok(None);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => match create_dir(&dir) {
                    Ok(()) => sync_dir(&parent)?,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        check_directory(&fs::symlink_metadata(&dir)?, part)?;
                    }
                    Err(error) => return Err(error.into()),
                },
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Some(dir))
    }
}

fn memory_probe_conflict(length: u64, head: &[u8]) -> Reply {
    Reply::new(
        409,
        serde_json::to_value(crate::wire::Length {
            length,
            head_sha256: Some(sha256_hex(head)),
            generation: None,
        })
        .expect("length serializes"),
    )
}

fn replace_manifest(parent: &Path, name: &str, bytes: &[u8]) -> Result<(), Failed> {
    let old = match fs::read(parent.join(name)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    match replace_file(parent, name, bytes) {
        Err(failure) if failure.changed => {
            let restored = match old {
                Some(old) => replace_file(parent, name, &old).is_ok(),
                None => fs::remove_file(parent.join(name))
                    .and_then(|()| sync_dir(parent))
                    .is_ok(),
            };
            Err(Failed {
                refusal: failure.refusal,
                changed: !restored,
            })
        }
        result => result,
    }
}

#[derive(Serialize, Deserialize)]
struct Generation {
    identity: crate::FileStat,
    generation: String,
    length: u64,
    head_sha256: String,
}
#[derive(Serialize, Deserialize)]
struct StoredStatus {
    observation: Status,
    confirmed: Vec<usize>,
    #[serde(default)]
    retired: Vec<(String, i64)>,
}
fn read_stored_status(path: &Path) -> Result<Option<StoredStatus>, Refusal> {
    read_control(path)
}
fn read_stored_facts(path: &Path) -> Result<Option<Facts>, Refusal> {
    read_control(path)
}
fn read_control<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, Refusal> {
    let Some(file) = open_existing(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(Refusal::TooLarge("stored observation too large".into()));
    }
    let decoded = serde_json::from_slice(&bytes)
        .map_err(|_| Refusal::Invalid("stored observation unavailable".into()))?;
    Ok(Some(decoded))
}

/// What a pushed file's bytes were redacted with: a version, `unknown`,
/// or `mixed`. `None` when nothing was recorded.
#[derive(Serialize, Deserialize)]
struct StoredVersion {
    redactor_version: String,
}

fn read_redactor_version(path: &Path) -> Result<Option<String>, Refusal> {
    let Some(file) = open_existing(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    let version = match serde_json::from_slice::<StoredVersion>(&bytes) {
        Ok(stored) => stored.redactor_version,
        Err(_) => archive::UNKNOWN_REDACTOR.to_owned(),
    };
    Ok(Some(version))
}

/// Durably replaces the record in `dir`. Plain file operations: the fault
/// injection of the data writes does not apply to this record.
fn write_redactor_version(dir: &Path, name: &str, version: &str) -> Result<(), Refusal> {
    let temporary = dir.join(format!(".{name}.tmp"));
    let bytes = serde_json::to_vec(&StoredVersion {
        redactor_version: version.to_owned(),
    })
    .map_err(|e| Refusal::Invalid(e.to_string()))?;
    if let Err(error) = fs::remove_file(&temporary)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    let mut file = create_new(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, dir.join(name))?;
    sync_dir_now(dir)?;
    Ok(())
}

fn read_generation(path: &Path) -> Result<Option<Generation>, Refusal> {
    let Some(file) = open_existing(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice::<Generation>(&bytes).ok())
}

fn check_machine(machine: &str) -> Result<(), Refusal> {
    if is_machine_name(machine) {
        Ok(())
    } else {
        Err(Refusal::Invalid(format!(
            "{machine:?} is not a machine name"
        )))
    }
}

fn check_directory(meta: &fs::Metadata, part: &str) -> Result<(), Refusal> {
    if meta.file_type().is_symlink() {
        Err(Refusal::Invalid(format!(
            "{part} is a symbolic link on the receiver"
        )))
    } else if !meta.is_dir() {
        Err(Refusal::Invalid(format!(
            "{part} is not a directory on the receiver"
        )))
    } else {
        Ok(())
    }
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The copy at `path`, when there is one: a regular file, opened for
/// reading and writing. A symbolic link, or anything but a regular file,
/// refuses the request.
fn open_existing(path: &Path) -> Result<Option<File>, Refusal> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if meta.file_type().is_symlink() {
        return Err(Refusal::Invalid(format!(
            "{name} is a symbolic link on the receiver"
        )));
    }
    if !meta.is_file() {
        return Err(Refusal::Invalid(format!(
            "{name} is not a regular file on the receiver"
        )));
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    // The name must still be that file, not a link swapped in since.
    if !same_file(&file.metadata()?, &fs::symlink_metadata(path)?) {
        return Err(Refusal::Invalid(format!(
            "{name} changed while it was opened"
        )));
    }
    Ok(Some(file))
}

#[cfg(unix)]
fn same_file(opened: &fs::Metadata, named: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    named.is_file() && opened.dev() == named.dev() && opened.ino() == named.ino()
}

#[cfg(not(unix))]
fn same_file(_opened: &fs::Metadata, named: &fs::Metadata) -> bool {
    named.is_file()
}

/// A new file, 0600. `create_new` never follows a link at the name.
fn create_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn create_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// The file's first `min(4096, len)` bytes.
fn read_head(file: &File) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(HEAD_BYTES);
    let mut reader = file;
    reader.seek(SeekFrom::Start(0))?;
    reader.take(HEAD_BYTES as u64).read_to_end(&mut head)?;
    Ok(head)
}

/// Writes `bytes` at `offset` (the file's length) and syncs them, and the
/// directory `created_in` when the file is new. On any failure the file is
/// cut back to `offset` and synced, so a partial write never stays; only if
/// that fails too has the copy changed.
fn append_durably(
    file: &mut File,
    offset: u64,
    bytes: &[u8],
    created_in: Option<&Path>,
) -> Result<(), Failed> {
    let result = (|| -> io::Result<()> {
        file.seek(SeekFrom::Start(offset))?;
        write_bytes(file, bytes)?;
        sync_data(file)?;
        if let Some(parent) = created_in {
            sync_dir(parent)?;
        }
        Ok(())
    })();
    let Err(error) = result else {
        return Ok(());
    };
    let restored = file.set_len(offset).and_then(|()| file.sync_data()).is_ok();
    Err(Failed {
        refusal: Refusal::Storage(error),
        changed: !restored,
    })
}

/// A failure the tests inject into the next matching step.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// A write stops after this many bytes and fails.
    WriteAfter(usize),
    /// A write runs out of receiver storage.
    StorageFull,
    /// An append's data sync fails.
    SyncData,
    /// A directory sync fails.
    SyncDir,
}

#[cfg(test)]
thread_local! {
    static FAULT: std::cell::Cell<Option<Fault>> = const { std::cell::Cell::new(None) };
}

/// The injected fault, once, if it is of the kind `matches` accepts.
#[cfg(test)]
fn take_fault(matches: impl Fn(Fault) -> bool) -> Option<Fault> {
    FAULT.with(|cell| {
        let fault = cell.get().filter(|fault| matches(*fault))?;
        cell.set(None);
        Some(fault)
    })
}

fn write_bytes(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    {
        if take_fault(|fault| fault == Fault::StorageFull).is_some() {
            return Err(io::Error::from_raw_os_error(28));
        }
        if let Some(Fault::WriteAfter(limit)) =
            take_fault(|fault| matches!(fault, Fault::WriteAfter(_)))
        {
            file.write_all(&bytes[..limit.min(bytes.len())])?;
            return Err(io::Error::other("an injected write failure"));
        }
    }
    file.write_all(bytes)
}

fn sync_data(file: &File) -> io::Result<()> {
    #[cfg(test)]
    {
        if take_fault(|fault| fault == Fault::SyncData).is_some() {
            return Err(io::Error::other("an injected sync failure"));
        }
    }
    file.sync_data()
}

/// A replace's temporary file, `.<name>.<pid>.<n>.tmp`, which a crash can
/// leave behind. No input file's name has this shape.
fn is_leftover(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// Each machine's native trees and snapshots under `machines`, without
/// following links. Leftover temporary files are removed and excluded.
fn measure(machines: &Path) -> HashMap<String, u64> {
    let mut usage = HashMap::new();
    let Ok(entries) = fs::read_dir(machines) else {
        return usage;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_machine_name(&name) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let dir = entry.path();
        // A facts replace's leftovers sit beside facts.json.
        for inner in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let leftover = inner.file_name().to_str().is_some_and(is_leftover);
            if leftover && inner.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = fs::remove_file(inner.path());
            }
        }
        let bytes: u64 = [
            "claude",
            "codex",
            "memory",
            FACTS_FILE,
            T3_TELEMETRY_FILE,
            semon_sessions::ANTIGRAVITY_TELEMETRY_DIR,
            MAGPIE_CACHE_RECEIPTS_FILE,
            "status.json",
            "sync-generations",
        ]
        .iter()
        .map(|part| tree_size(&dir.join(part), 0))
        .sum::<u64>()
        .saturating_add(archive::memory_storage_size(&dir.join(archive::DIR)));
        usage.insert(name, bytes);
    }
    usage
}

fn tree_size(path: &Path, depth: usize) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        let name = path.file_name().and_then(|name| name.to_str());
        if name.is_some_and(is_leftover) {
            let _ = fs::remove_file(path);
            return 0;
        }
        return meta.len();
    }
    if !meta.is_dir() || depth > 32 {
        return 0;
    }
    fs::read_dir(path).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| tree_size(&entry.path(), depth + 1))
            .sum()
    })
}

/// Replaces `parent/name` with `bytes`: a new file beside it, synced, then
/// renamed over it, and the directory synced. A failure before the rename
/// leaves the copy as it was; one after it (the directory sync) has
/// changed it.
fn replace_file(parent: &Path, name: &str, bytes: &[u8]) -> Result<(), Failed> {
    let temporary = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    let mut renamed = false;
    let result = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::{
                ffi::CString,
                os::{
                    fd::{AsRawFd, FromRawFd},
                    unix::ffi::OsStrExt,
                },
            };
            let directory = open_directory_nofollow(parent)?;
            let temp_name = CString::new(temporary.file_name().unwrap_or_default().as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let final_name =
                CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    temp_name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_CLOEXEC
                        | libc::O_NOFOLLOW,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut file = unsafe { File::from_raw_fd(fd) };
            write_bytes(&mut file, bytes)?;
            file.sync_all()?;
            drop(file);
            if unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    temp_name.as_ptr(),
                    directory.as_raw_fd(),
                    final_name.as_ptr(),
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            renamed = true;
            sync_directory_fd(&directory)
        }
        #[cfg(not(unix))]
        {
            let mut file = create_new(&temporary)?;
            write_bytes(&mut file, bytes)?;
            file.sync_all()?;
            rename_nofollow_parent(parent, &temporary, name)?;
            renamed = true;
            sync_dir(parent)
        }
    })();
    let Err(error) = result else {
        return Ok(());
    };
    if !renamed {
        let _ = fs::remove_file(&temporary);
    }
    Err(Failed {
        refusal: Refusal::Storage(error),
        changed: renamed,
    })
}

#[cfg(unix)]
fn open_directory_nofollow(parent: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)
}

#[cfg(not(unix))]
fn rename_nofollow_parent(parent: &Path, temporary: &Path, name: &str) -> io::Result<()> {
    fs::rename(temporary, parent.join(name))
}

/// Makes a directory's entries durable.
fn sync_dir(dir: &Path) -> io::Result<()> {
    check_sync_dir_fault()?;
    sync_dir_now(dir)
}

#[cfg(unix)]
fn sync_directory_fd(directory: &File) -> io::Result<()> {
    check_sync_dir_fault()?;
    directory.sync_all()
}

fn check_sync_dir_fault() -> io::Result<()> {
    #[cfg(test)]
    if take_fault(|fault| fault == Fault::SyncDir).is_some() {
        return Err(io::Error::other("an injected directory sync failure"));
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir_now(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir_now(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// One lock per key, held while a file is written. An entry lives only
/// while someone holds or waits for it.
#[derive(Default)]
struct Locks {
    held: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl Locks {
    fn map(&self) -> MutexGuard<'_, HashMap<String, Arc<Mutex<()>>>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `write` holding `key`'s lock.
    fn with<T>(&self, key: &str, write: impl FnOnce() -> T) -> T {
        let entry = Arc::clone(self.map().entry(key.to_owned()).or_default());
        let result = {
            let _writer = entry.lock().unwrap_or_else(PoisonError::into_inner);
            write()
        };
        let mut map = self.map();
        // The map's reference and ours: nobody else holds or waits.
        if Arc::strong_count(&entry) == 2 {
            map.remove(key);
        }
        result
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::wire::{base64_encode, head_sha256};

    const LOG: &str = "projects/-work/lane.jsonl";

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn receiver() -> (Dir, Receiver) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "semon-receiver-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let receiver = Receiver::new(&dir).unwrap();
        (Dir(dir), receiver)
    }

    #[test]
    fn magpie_receipts_validate_and_replace_atomically_under_quota() {
        let first = br#"{"version":1,"pairs":{"session":["one"]}}"#;
        let second = br#"{"version":1,"pairs":{"session":["two"]}}"#;
        let (dir, receiver) = receiver();
        let receiver = receiver.with_max_bytes(first.len() as u64);
        let post = |body: &[u8]| receiver.handle("laptop", Endpoint::MagpieCacheReceipts, body);

        assert_eq!(post(first), Reply::new(200, json!({})));
        let path = receiver
            .machine_dir("laptop")
            .join(MAGPIE_CACHE_RECEIPTS_FILE);
        let mut previous = fs::File::open(&path).unwrap();
        assert_eq!(post(second), Reply::new(200, json!({})));
        let mut old = Vec::new();
        previous.read_to_end(&mut old).unwrap();
        assert_eq!(old, first);
        assert_eq!(fs::read(&path).unwrap(), second);
        assert_eq!(receiver.used_bytes("laptop"), second.len() as u64);

        for invalid in [
            b"{".as_slice(),
            br#"{"version":1,"pairs":{},"body":"private"}"#,
            br#"{"version":1,"pairs":{"session":[""]}}"#,
            br#"{"version":1,"pairs":{"":["response"]}}"#,
            br#"{"version":2,"pairs":{}}"#,
        ] {
            assert_eq!(post(invalid).status, 400);
        }
        let oversized = vec![b' '; semon_sessions::MAGPIE_CACHE_RECEIPTS_MAX_BYTES + 1];
        assert_eq!(post(&oversized).status, 400);
        let full = post(br#"{"version":1,"pairs":{"session":["one","two"]}}"#);
        assert_eq!(full.status, 507);
        assert_eq!(full.body["code"], "machine_storage_full");
        assert_eq!(fs::read(&path).unwrap(), second);

        drop(receiver);
        let receiver = Receiver::new(&dir.0)
            .unwrap()
            .with_max_bytes(first.len() as u64);
        assert_eq!(receiver.used_bytes("laptop"), second.len() as u64);
        let empty = br#"{"version":1,"pairs":{}}"#;
        assert_eq!(
            receiver
                .handle("laptop", Endpoint::MagpieCacheReceipts, empty)
                .status,
            200
        );
        assert_eq!(receiver.used_bytes("laptop"), empty.len() as u64);
    }

    pub(crate) fn antigravity_fixture() -> Value {
        json!({
            "version": 1,
            "watermark": "2026-01-01T00:01:00Z",
            "runs": [{
                "session_uid": "fixture/antigravity/conversation",
                "run_id": "fixture-run",
                "thread_id": "fixture-thread",
                "provider_instance_id": "fixture-provider",
                "started_at": "2026-01-01T00:00:00Z",
                "ended_at": null,
                "duration_ms": null,
                "selected_model": "fixture-model",
                "turn_uid": null,
                "executed_model": null,
                "updated_at": "2026-01-01T00:00:30Z"
            }],
            "transcript_steps": [{
                "session_uid": "fixture/antigravity/conversation",
                "step_index": 1,
                "observed_at": "2026-01-01T00:00:45Z",
                "step_kind": "planner_response",
                "executed_model": null,
                "input_tokens": 10,
                "cache_read_tokens": null,
                "output_tokens": null,
                "cache_write_tokens": null,
                "reasoning_tokens": null,
                "provider": "google",
                "model_alias": null,
                "speed": null,
                "service_tier": "standard",
                "prompt_size_tokens": null
            }]
        })
    }

    fn antigravity_post(receiver: &Receiver, machine: &str, value: &Value) -> Reply {
        receiver.handle(
            machine,
            Endpoint::AntigravityTelemetry,
            &serde_json::to_vec(value).unwrap(),
        )
    }

    fn antigravity_db(receiver: &Receiver, machine: &str) -> rusqlite::Connection {
        let path = receiver
            .machine_dir(machine)
            .join(semon_sessions::ANTIGRAVITY_TELEMETRY_DIR);
        rusqlite::Connection::open(path.join(semon_sessions::ANTIGRAVITY_TELEMETRY_DB)).unwrap()
    }

    fn stored_json(db: &rusqlite::Connection, sql: &str) -> Value {
        let serialized: String = db.query_row(sql, [], |row| row.get(0)).unwrap();
        serde_json::from_str(&serialized).unwrap()
    }

    #[test]
    fn antigravity_rejects_non_metadata_before_staging() {
        let (_dir, receiver) = receiver();
        for (target, field) in [
            ("/", "machine_id"),
            ("/runs/0", "thinking"),
            ("/transcript_steps/0", "tool_arguments"),
            ("/transcript_steps/0", "message"),
        ] {
            let mut value = antigravity_fixture();
            let target = if target == "/" {
                &mut value
            } else {
                value.pointer_mut(target).unwrap()
            };
            target[field] = json!("synthetic body");
            assert_eq!(antigravity_post(&receiver, "fixture", &value).status, 400);
        }
        for (target, invalid) in [
            ("/version", json!(2)),
            ("/watermark", json!("2026-01-01T00:01:00+02:00")),
            ("/runs/0/run_id", json!("")),
            ("/transcript_steps/0/input_tokens", json!(-1)),
            ("/transcript_steps/0/step_kind", json!("user_message")),
        ] {
            let mut value = antigravity_fixture();
            *value.pointer_mut(target).unwrap() = invalid;
            assert_eq!(antigravity_post(&receiver, "fixture", &value).status, 400);
        }
        let mut missing_nullable = antigravity_fixture();
        missing_nullable["runs"][0]
            .as_object_mut()
            .unwrap()
            .remove("ended_at");
        assert_eq!(
            antigravity_post(&receiver, "fixture", &missing_nullable).status,
            400
        );
        let oversized = vec![b' '; MAX_BODY_BYTES + 1];
        assert_eq!(
            receiver
                .handle("fixture", Endpoint::AntigravityTelemetry, &oversized)
                .status,
            413
        );
        assert!(!receiver.machine_dir("fixture").exists());
    }

    #[test]
    fn antigravity_acknowledges_retries_and_commits_siblings_of_conflicts() {
        let (dir, receiver) = receiver();
        let initial = antigravity_fixture();
        let ack = Reply::new(
            200,
            json!({"watermark": initial["watermark"], "rejected": []}),
        );
        assert_eq!(antigravity_post(&receiver, "fixture", &initial), ack);
        assert_eq!(antigravity_post(&receiver, "fixture", &initial), ack);

        let mut request = initial.clone();
        request["watermark"] = json!("2026-01-01T00:02:00Z");
        request["runs"][0]["selected_model"] = json!("conflicting-model");
        let mut older = request["runs"][0].clone();
        older["updated_at"] = json!("2026-01-01T00:00:29Z");
        let mut sibling = initial["runs"][0].clone();
        sibling["run_id"] = json!("sibling-run");
        request["runs"]
            .as_array_mut()
            .unwrap()
            .extend([older, sibling.clone()]);
        request["transcript_steps"][0]["input_tokens"] = json!(999);
        let mut next_step = initial["transcript_steps"][0].clone();
        next_step["step_index"] = json!(2);
        request["transcript_steps"]
            .as_array_mut()
            .unwrap()
            .push(next_step.clone());

        let reply = antigravity_post(&receiver, "fixture", &request);
        assert_eq!(
            reply,
            Reply::new(
                200,
                json!({
                    "watermark": request["watermark"],
                    "rejected": [
                        {"kind": "run", "run_id": "fixture-run"},
                        {"kind": "run", "run_id": "fixture-run"},
                        {"kind": "transcript_step", "session_uid": initial["runs"][0]["session_uid"], "step_index": 1}
                    ]
                })
            )
        );
        let db = antigravity_db(&receiver, "fixture");
        assert_eq!(
            stored_json(&db, "SELECT row FROM runs WHERE run_id = 'fixture-run'"),
            initial["runs"][0]
        );
        assert_eq!(
            stored_json(&db, "SELECT row FROM runs WHERE run_id = 'sibling-run'"),
            sibling
        );
        assert_eq!(
            stored_json(&db, "SELECT row FROM steps WHERE step_index = 1"),
            initial["transcript_steps"][0]
        );
        assert_eq!(
            stored_json(&db, "SELECT row FROM steps WHERE step_index = 2"),
            next_step
        );
        assert_eq!(
            stored_json(&db, "SELECT acknowledged FROM watermark"),
            request["watermark"]
        );

        let mut completed = initial.clone();
        completed["watermark"] = json!("2026-01-01T00:03:00Z");
        completed["runs"][0]["updated_at"] = json!("2026-01-01T00:02:30Z");
        completed["runs"][0]["ended_at"] = json!("2026-01-01T00:02:00Z");
        completed["runs"][0]["duration_ms"] = json!(120_000);
        assert_eq!(
            antigravity_post(&receiver, "fixture", &completed).body["rejected"],
            json!([])
        );
        assert_eq!(
            stored_json(&db, "SELECT row FROM runs WHERE run_id = 'fixture-run'"),
            completed["runs"][0]
        );
        let path = receiver
            .machine_dir("fixture")
            .join(semon_sessions::ANTIGRAVITY_TELEMETRY_DIR);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        let bytes = fs::metadata(path.join(semon_sessions::ANTIGRAVITY_TELEMETRY_DB))
            .unwrap()
            .len();
        assert_eq!(receiver.used_bytes("fixture"), bytes);

        drop(db);
        drop(receiver);
        let receiver = Receiver::new(&dir.0).unwrap().with_max_bytes(bytes);
        assert_eq!(receiver.used_bytes("fixture"), bytes);
        let mut too_large = initial;
        too_large["runs"][0] = completed["runs"][0].clone();
        too_large["runs"][0]["updated_at"] = json!("2026-01-01T00:03:30Z");
        too_large["runs"][0]["selected_model"] = json!("updated");
        let mut grow = serde_json::from_value::<crate::wire::AntigravityRun>(sibling).unwrap();
        grow.run_id = "oversized-sibling".into();
        grow.selected_model = Some("x".repeat(64 * 1024));
        too_large["runs"].as_array_mut().unwrap().push(json!(grow));
        assert_eq!(
            antigravity_post(&receiver, "fixture", &too_large).status,
            507
        );
        let db = antigravity_db(&receiver, "fixture");
        assert_eq!(
            stored_json(&db, "SELECT row FROM runs WHERE run_id = 'fixture-run'"),
            completed["runs"][0]
        );
        assert_eq!(fs::read_dir(path).unwrap().count(), 1);
    }

    #[test]
    fn t3_telemetry_replaces_a_bounded_machine_snapshot() {
        use crate::wire::T3_TELEMETRY_VERSION;

        let payload = T3TelemetryPush {
            version: T3_TELEMETRY_VERSION,
            observed_at_ms: 1,
            snapshot: Default::default(),
        };
        let body = serde_json::to_vec(&payload).unwrap();
        let (dir, receiver) = receiver();
        let receiver = receiver.with_max_bytes(body.len() as u64);
        let endpoint = Endpoint::from_path("/v1/push/t3-telemetry").unwrap();
        let post = |body: &[u8]| receiver.handle("laptop", endpoint, body);
        let reply = post(&body);
        assert_eq!(reply, Reply::new(200, json!({})));
        let path = receiver.machine_dir("laptop").join(T3_TELEMETRY_FILE);
        let mut old = fs::File::open(&path).unwrap();
        let later = serde_json::to_vec(&T3TelemetryPush {
            observed_at_ms: 2,
            ..payload
        })
        .unwrap();
        assert_eq!(post(&later).status, 200);
        assert_eq!(fs::read(&path).unwrap(), later);
        let mut old_body = Vec::new();
        old.read_to_end(&mut old_body).unwrap();
        assert_eq!(old_body, body);

        let mut value = serde_json::from_slice::<Value>(&body).unwrap();
        value["observed_at_ms"] = json!(123);
        assert_eq!(post(&serde_json::to_vec(&value).unwrap()).status, 507);
        value["version"] = json!(1);
        assert_eq!(post(&serde_json::to_vec(&value).unwrap()).status, 400);
        value["version"] = json!(T3_TELEMETRY_VERSION);
        value["unexpected"] = json!(true);
        assert_eq!(post(&serde_json::to_vec(&value).unwrap()).status, 400);
        value.as_object_mut().unwrap().remove("unexpected");
        value["snapshot"]["messages"] = json!(["fixture text"]);
        assert_eq!(post(&serde_json::to_vec(&value).unwrap()).status, 400);
        value["snapshot"]
            .as_object_mut()
            .unwrap()
            .remove("messages");
        value["snapshot"]["waits"] = json!([{
            "request_id": "", "thread_id": "thread-1", "run_id": null,
            "kind": "user_input", "status": "pending", "has_answers": false,
            "issued_at": 1, "resolved_at": null
        }]);
        assert_eq!(post(&serde_json::to_vec(&value).unwrap()).status, 400);
        assert_eq!(post(&vec![b' '; MAX_BODY_BYTES + 1]).status, 413);
        assert_eq!(fs::read(&path).unwrap(), later);
        assert_eq!(receiver.used_bytes("laptop"), later.len() as u64);
        drop(receiver);

        let reopened = Receiver::new(&dir.0).unwrap();
        assert_eq!(reopened.used_bytes("laptop"), later.len() as u64);
    }

    #[test]
    fn t3_telemetry_validates_new_metadata_and_its_row_caps() {
        use semon_asi::projection::t3::{MAX_WB_MESSAGES, Snapshot};

        let (_dir, receiver) = receiver();
        let endpoint = Endpoint::from_path("/v1/push/t3-telemetry").unwrap();
        let post = |snapshot| {
            let payload = T3TelemetryPush {
                version: crate::wire::T3_TELEMETRY_VERSION,
                observed_at_ms: 1,
                snapshot,
            };
            receiver
                .handle("laptop", endpoint, &serde_json::to_vec(&payload).unwrap())
                .status
        };
        let mut valid = json!({
            "message_id":"message", "thread_id":"thread", "observed_at":1, "kind":"task"
        });
        let snapshot = |rows| Snapshot {
            wb_messages: rows,
            ..Snapshot::default()
        };
        assert_eq!(
            post(snapshot(vec![
                serde_json::from_value(valid.clone()).unwrap()
            ])),
            200
        );
        assert_eq!(
            post(snapshot(vec![
                serde_json::from_value(valid.clone()).unwrap();
                MAX_WB_MESSAGES + 1
            ])),
            400
        );
        for (key, value) in [
            ("message_id", json!("")),
            ("thread_id", json!("a".repeat(161))),
            ("sender_thread_id", json!("a\nb")),
            ("kind", json!("Invalid")),
        ] {
            let old = valid.as_object_mut().unwrap().insert(key.into(), value);
            assert_eq!(
                post(snapshot(vec![
                    serde_json::from_value(valid.clone()).unwrap()
                ])),
                400
            );
            if let Some(old) = old {
                valid[key] = old;
            } else {
                valid.as_object_mut().unwrap().remove(key);
            }
        }
        let invalid = json!({
            "threads":[], "interactions":[], "waits":[], "runs":[],
            "runs_truncated":false,
            "lineage":semon_asi::projection::t3::Lineage::default(),
            "eta_extracts":[{"message_id":"x","thread_id":"y","observed_at":0,
                "method":"absolute_utc","confidence":"certain"}]
        });
        assert_eq!(post(serde_json::from_value(invalid).unwrap()), 400);
        let invalid = json!({
            "threads":[], "interactions":[], "waits":[], "runs":[],
            "runs_truncated":false,
            "lineage":semon_asi::projection::t3::Lineage::default(),
            "prompt_triage":[{"observed_at":0,"action":"drop"}]
        });
        assert_eq!(post(serde_json::from_value(invalid).unwrap()), 400);
    }

    #[cfg(unix)]
    #[test]
    fn t3_telemetry_refuses_symlinks_and_directories() {
        let (dir, receiver) = receiver();
        let path = receiver.machine_dir("laptop").join(T3_TELEMETRY_FILE);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let target = dir.0.join("unrelated");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let body = serde_json::to_vec(&T3TelemetryPush {
            version: crate::wire::T3_TELEMETRY_VERSION,
            observed_at_ms: 1,
            snapshot: Default::default(),
        })
        .unwrap();
        let post = || receiver.handle("laptop", Endpoint::T3Telemetry, &body);
        assert_eq!(post().status, 400);
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(post().status, 400);
    }

    #[test]
    fn a_second_receiver_on_the_same_store_is_refused_until_drop() {
        let (dir, first) = receiver();
        let error = Receiver::new(&dir.0)
            .err()
            .expect("overlapping receiver accepted");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(
            error
                .to_string()
                .contains("store is locked by another receiver")
        );
        drop(first);
        assert!(Receiver::new(&dir.0).is_ok());
    }

    /// An append of `bytes` at `offset` onto a copy whose first bytes are
    /// `before`.
    fn append(path: &str, before: &[u8], offset: u64, bytes: &[u8], replace: bool) -> Append {
        let mut head = if replace { Vec::new() } else { before.to_vec() };
        head.extend_from_slice(bytes);
        Append {
            redactor_version: crate::redact::VERSION,
            relocation: None,
            generation: None,
            root: "claude".into(),
            path: path.into(),
            offset,
            head_sha256: head_sha256(&head),
            bytes: base64_encode(bytes),
            replace,
        }
    }

    fn memory_append(path: &str, bytes: &[u8]) -> Append {
        let mut request = append(path, b"", 0, bytes, true);
        request.root = "memory".into();
        request.redactor_version = 1;
        request
    }

    fn memory_probe(path: &str, offset: u64, head: &[u8]) -> Append {
        Append {
            redactor_version: 1,
            relocation: None,
            generation: None,
            root: "memory".into(),
            path: path.into(),
            offset,
            head_sha256: sha256_hex(head),
            bytes: String::new(),
            replace: false,
        }
    }

    #[test]
    fn memory_read_only_probes_match_conflict_and_leave_missing_paths_untouched() {
        let (_dir, receiver) = receiver();
        let machine = receiver.machine_dir("laptop");
        for path in ["claude/project-a/MEMORY.md", "manifest.json"] {
            let reply = receiver.append("laptop", &memory_probe(path, 0, b""));
            assert_eq!(reply.status, 409);
            assert!(!machine.join("memory").exists());
        }

        let markdown = b"saved memory";
        let manifest = br#"{"version":1,"generated_at":"2026-01-01T00:00:00Z","redactor_version":1,"entries":[]}"#;
        for (path, bytes) in [
            ("claude/project-a/MEMORY.md", markdown.as_slice()),
            ("manifest.json", manifest.as_slice()),
        ] {
            assert_eq!(
                receiver
                    .append("laptop", &memory_append(path, bytes))
                    .status,
                200
            );
            assert_eq!(
                receiver
                    .append("laptop", &memory_probe(path, bytes.len() as u64, bytes))
                    .status,
                200
            );
            assert_eq!(
                receiver
                    .append("laptop", &memory_probe(path, bytes.len() as u64 + 1, bytes))
                    .status,
                409
            );
            assert_eq!(
                receiver
                    .append(
                        "laptop",
                        &memory_probe(path, bytes.len() as u64, b"different")
                    )
                    .status,
                409
            );
            assert!(chains(&receiver, &format!("memory/{path}")).is_empty());
        }
        let mut invalid = append("claude/project-a/MEMORY.md", b"", 1, b"nonempty", false);
        invalid.root = "memory".into();
        invalid.redactor_version = 1;
        assert_eq!(receiver.append("laptop", &invalid).status, 400);
    }

    #[cfg(unix)]
    #[test]
    fn memory_read_only_probe_refuses_parent_and_leaf_symlinks() {
        let (dir, receiver) = receiver();
        let memory = receiver.machine_dir("laptop").join("memory");
        fs::create_dir_all(&memory).unwrap();
        let outside = dir.0.join("outside");
        fs::write(&outside, b"outside").unwrap();
        fs::create_dir_all(memory.join("claude/project-a")).unwrap();
        std::os::unix::fs::symlink(&outside, memory.join("claude/project-a/MEMORY.md")).unwrap();
        assert_eq!(
            receiver
                .append(
                    "laptop",
                    &memory_probe("claude/project-a/MEMORY.md", 7, b"outside")
                )
                .status,
            400
        );
        fs::remove_file(memory.join("claude/project-a/MEMORY.md")).unwrap();
        fs::remove_dir_all(memory.join("claude/project-a")).unwrap();
        std::os::unix::fs::symlink(&outside, memory.join("claude/project-a")).unwrap();
        assert_eq!(
            receiver
                .append(
                    "laptop",
                    &memory_probe("claude/project-a/MEMORY.md", 0, b"")
                )
                .status,
            400
        );
    }

    #[test]
    fn memory_path_allowlist_is_separate_from_native_inputs() {
        for path in ["claude/project-a/MEMORY.md", "claude/p/a.md"] {
            assert!(is_memory_markdown_path(path), "{path}");
        }
        for path in [
            "../claude/p/a.md",
            "/claude/p/a.md",
            "claude//a.md",
            "claude/../a.md",
            "claude/p\\a.md",
            "claude/p/a.txt",
            "claude/p/a.md/extra",
            "claude/p/a.key",
            "claude/p/a.seal",
            "claude/p/.seal/a.md",
            "claude/p/memories_1.sqlite",
        ] {
            assert!(!is_memory_markdown_path(path), "{path}");
        }
        assert!(!is_memory_markdown_path("claude/p/a\u{0085}.md"));
        assert!(!is_input_path("memory", "claude/p/a.md"));
        assert!(semon_sessions::InputRoot::parse("memory").is_none());
    }

    #[test]
    fn memory_replacement_preserves_old_markdown_and_rejects_symlink() {
        let (_dir, receiver) = receiver();
        let first = memory_append("claude/project-a/MEMORY.md", b"old memory");
        assert_eq!(receiver.append("laptop", &first).status, 200);
        assert_eq!(
            receiver
                .append(
                    "laptop",
                    &memory_append("claude/project-a/MEMORY.md", b"new memory")
                )
                .status,
            200
        );
        let key = "memory/claude/project-a/MEMORY.md";
        let held = chains(&receiver, key);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].1, b"old memory");
        FAULT.with(|fault| fault.set(Some(Fault::WriteAfter(2))));
        assert_eq!(
            receiver
                .append(
                    "laptop",
                    &memory_append("claude/project-a/MEMORY.md", b"failed replacement")
                )
                .status,
            500
        );
        assert_eq!(
            copy(&receiver, "laptop", "memory/claude/project-a/MEMORY.md"),
            b"new memory"
        );
        let target = receiver
            .machine_dir("laptop")
            .join("memory/claude/project-b/NOTE.md");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../project-a/MEMORY.md", &target).unwrap();
        #[cfg(unix)]
        assert_eq!(
            receiver
                .append("laptop", &memory_append("claude/project-b/NOTE.md", b"bad"))
                .status,
            400
        );
    }

    #[test]
    fn memory_manifest_is_strict_and_invalid_replacement_keeps_previous() {
        let valid = br#"{"version":1,"generated_at":"2026-12-08T12:00:00Z","redactor_version":1,"entries":[{"path":"claude/project-a/MEMORY.md","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bytes":7,"mtime_ms":12}]}"#;
        validate_memory_manifest(valid).unwrap();
        for invalid in [
            br#"{"version":1,"generated_at":"2026-12-08T12:00:00Z","redactor_version":1,"entries":[],"extra":true}"#.as_slice(),
            br#"{"version":1,"generated_at":"2026-12-08T12:00:00Z","redactor_version":1,"entries":[{"path":"claude/p/a.md","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bytes":1,"mtime_ms":1},{"path":"claude/p/a.md","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bytes":1,"mtime_ms":1}]}"#,
            br#"{"version":1,"generated_at":"2026-12-08T12:00:00Z","redactor_version":1,"entries":[{"path":"claude/p/a.md","sha256":"ABC","bytes":1,"mtime_ms":1}]}"#,
        ] {
            assert!(validate_memory_manifest(invalid).is_err());
        }
        assert!(validate_memory_manifest(&vec![b' '; MEMORY_MANIFEST_BYTES + 1]).is_err());
        let (_dir, receiver) = receiver();
        assert_eq!(
            receiver
                .append("laptop", &memory_append("manifest.json", valid))
                .status,
            200
        );
        assert_eq!(
            receiver
                .append(
                    "laptop",
                    &memory_append("manifest.json", &vec![b' '; MEMORY_MANIFEST_BYTES + 1])
                )
                .status,
            413
        );
        let invalid = br#"{"version":1,"generated_at":"bad","redactor_version":1,"entries":[]}"#;
        assert_eq!(
            receiver
                .append("laptop", &memory_append("manifest.json", invalid))
                .status,
            400
        );
        assert_eq!(copy(&receiver, "laptop", "memory/manifest.json"), valid);
        let replacement = br#"{"version":1,"generated_at":"2026-12-08T12:01:00Z","redactor_version":1,"entries":[]}"#;
        FAULT.with(|fault| fault.set(Some(Fault::WriteAfter(2))));
        assert_eq!(
            receiver
                .append("laptop", &memory_append("manifest.json", replacement))
                .status,
            500
        );
        assert_eq!(copy(&receiver, "laptop", "memory/manifest.json"), valid);
    }

    #[test]
    fn memory_manifest_sync_dir_failure_restores_the_prior_manifest() {
        let (_dir, receiver) = receiver();
        let prior = br#"{"version":1,"generated_at":"2026-12-08T12:00:00Z","redactor_version":1,"entries":[]}"#;
        let replacement = br#"{"version":1,"generated_at":"2026-12-08T12:01:00Z","redactor_version":1,"entries":[]}"#;
        assert_eq!(
            receiver
                .append("laptop", &memory_append("manifest.json", prior))
                .status,
            200
        );

        FAULT.with(|fault| fault.set(Some(Fault::SyncDir)));
        let reply = receiver.append("laptop", &memory_append("manifest.json", replacement));
        assert_eq!(reply.status, 500, "{reply:?}");
        assert_eq!(copy(&receiver, "laptop", "memory/manifest.json"), prior);
    }

    #[test]
    fn memory_quota_counts_memory_files_and_memory_archive_chains() {
        let (dir, receiver) = receiver();
        assert_eq!(
            receiver
                .append("laptop", &memory_append("claude/p/a.md", b"old content"))
                .status,
            200
        );
        assert_eq!(
            receiver
                .append(
                    "laptop",
                    &memory_append("claude/p/a.md", b"replacement content")
                )
                .status,
            200
        );
        fs::write(
            receiver.machine_dir("laptop").join("memory/manifest.json"),
            b"manifest",
        )
        .unwrap();
        let measured = measure(&dir.0.join(MACHINES_DIR))["laptop"];
        assert!(measured >= b"replacement content".len() as u64 + b"manifest".len() as u64);
        assert!(measured > b"replacement content".len() as u64 + b"manifest".len() as u64);
        drop(receiver);
        let receiver = Receiver::new(&dir.0).unwrap().with_max_bytes(measured);
        assert_eq!(receiver.used_bytes("laptop"), measured);
        assert_eq!(
            receiver
                .append("laptop", &memory_append("claude/p/b.md", b"more"))
                .status,
            507
        );
        drop(receiver);
        let receiver = Receiver::new(&dir.0)
            .unwrap()
            .with_max_bytes(measured + b"replacement content".len() as u64);
        assert_eq!(
            receiver
                .append("laptop", &memory_append("claude/p/a.md", b"next content"))
                .status,
            507
        );
        assert_eq!(
            copy(&receiver, "laptop", "memory/claude/p/a.md"),
            b"replacement content"
        );
    }

    #[test]
    fn memory_replace_does_not_create_native_generation_markers() {
        let (_dir, receiver) = receiver();
        let mut first = memory_append("claude/p/a.md", b"first");
        first.generation = Some("a".repeat(32));
        assert_eq!(receiver.append("laptop", &first).status, 200);
        let mut second = memory_append("claude/p/a.md", b"second");
        second.generation = Some("b".repeat(32));
        assert_eq!(receiver.append("laptop", &second).status, 200);
        assert!(
            !receiver
                .machine_dir("laptop")
                .join("sync-generations")
                .exists()
        );
    }

    fn copy(receiver: &Receiver, machine: &str, relative: &str) -> Vec<u8> {
        fs::read(receiver.machine_dir(machine).join(relative)).unwrap_or_default()
    }

    fn length(reply: &Reply) -> u64 {
        reply.body["length"].as_u64().unwrap()
    }

    #[test]
    fn appends_and_replaces_are_applied_with_200() {
        let (_dir, receiver) = receiver();
        let first = b"{\"a\":1}\n";
        let reply = receiver.append("laptop", &append(LOG, b"", 0, first, false));
        assert_eq!(reply, Reply::new(200, json!({"length": first.len()})));
        let second = b"{\"b\":2}\n";
        let reply = receiver.append(
            "laptop",
            &append(LOG, first, first.len() as u64, second, false),
        );
        assert_eq!(reply.status, 200);
        assert_eq!(length(&reply), (first.len() + second.len()) as u64);
        let path = format!("claude/{LOG}");
        assert_eq!(
            copy(&receiver, "laptop", &path),
            [&first[..], &second[..]].concat()
        );

        // A replace empties the copy first, even a longer one.
        let shorter = b"{}\n";
        let reply = receiver.append("laptop", &append(LOG, b"", 0, shorter, true));
        assert_eq!(reply, Reply::new(200, json!({"length": shorter.len()})));
        assert_eq!(copy(&receiver, "laptop", &path), shorter);
        // An empty replace empties it.
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"", true));
        assert_eq!(reply, Reply::new(200, json!({"length": 0})));
        assert_eq!(copy(&receiver, "laptop", &path), b"");
        // A whole-file input, and a Codex rollout.
        let pid = b"{\"pid\":12}";
        let reply = receiver.append("laptop", &append("sessions/12.json", b"", 0, pid, true));
        assert_eq!(reply.status, 200);
        assert_eq!(copy(&receiver, "laptop", "claude/sessions/12.json"), pid);
        let mut rollout = append(
            "sessions/2026/09/29/rollout-x.jsonl",
            b"",
            0,
            b"{}\n",
            false,
        );
        rollout.root = "codex".into();
        assert_eq!(receiver.append("laptop", &rollout).status, 200);
        assert_eq!(
            copy(
                &receiver,
                "laptop",
                "codex/sessions/2026/09/29/rollout-x.jsonl"
            ),
            b"{}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(receiver.machine_dir("laptop").join(&path)), 0o600);
            assert_eq!(
                mode(receiver.machine_dir("laptop").join("claude/projects")),
                0o700
            );
        }
    }

    #[test]
    fn a_wrong_offset_or_head_is_409_with_the_copys_length_and_head() {
        let (_dir, receiver) = receiver();
        let text: Vec<u8> = (0..500)
            .flat_map(|n| format!("{{\"line\":{n}}}\n").into_bytes())
            .collect();
        assert!(text.len() > HEAD_BYTES);
        assert_eq!(
            receiver
                .append("laptop", &append(LOG, b"", 0, &text, false))
                .status,
            200
        );
        let expected = json!({"length": text.len(), "head_sha256": head_sha256(&text)});

        // Behind, ahead, and at 0 without replace.
        for offset in [0, 10, text.len() as u64 - 1, text.len() as u64 + 1] {
            let reply = receiver.append("laptop", &append(LOG, &text, offset, b"x\n", false));
            assert_eq!(reply, Reply::new(409, expected.clone()), "offset {offset}");
        }
        // The right offset, but a head that isn't this copy's.
        let mut other = text.clone();
        other[0] = b'[';
        let reply = receiver.append(
            "laptop",
            &append(LOG, &other, text.len() as u64, b"x\n", false),
        );
        assert_eq!(reply, Reply::new(409, expected.clone()));
        // A replace whose hash doesn't cover its own bytes.
        let mut bad = append(LOG, b"", 0, b"new\n", true);
        bad.head_sha256 = head_sha256(b"old\n");
        assert_eq!(receiver.append("laptop", &bad), Reply::new(409, expected));
        assert_eq!(copy(&receiver, "laptop", &format!("claude/{LOG}")), text);

        // A missing copy has length 0 and the empty hash.
        let reply = receiver.append(
            "laptop",
            &append("projects/-w/new.jsonl", b"", 5, b"x\n", false),
        );
        assert_eq!(
            reply,
            Reply::new(409, json!({"length": 0, "head_sha256": head_sha256(b"")}))
        );
        assert!(
            !receiver
                .machine_dir("laptop")
                .join("claude/projects/-w/new.jsonl")
                .exists()
        );
    }

    #[test]
    fn bad_roots_paths_and_bodies_are_400() {
        let (dir, receiver) = receiver();
        let good = append(LOG, b"", 0, b"{}\n", false);
        let with = |change: &dyn Fn(&mut Append)| {
            let mut request = good.clone();
            change(&mut request);
            receiver.append("laptop", &request).status
        };
        assert_eq!(with(&|a| a.root = "home".into()), 400);
        assert_eq!(with(&|a| a.root = "../claude".into()), 400);
        for path in [
            "projects/../../../etc/passwd.jsonl",
            "../projects/x.jsonl",
            "/etc/x.jsonl",
            "projects\\x.jsonl",
            "projects//x.jsonl",
            "projects/./x.jsonl",
            "settings.json",
            "sessions/12.key",
            "projects/x.txt",
        ] {
            assert_eq!(with(&|a| a.path = path.into()), 400, "{path}");
        }
        assert_eq!(with(&|a| a.bytes = "not base64!".into()), 400);
        assert_eq!(with(&|a| a.head_sha256 = "ABC".into()), 400);
        assert_eq!(with(&|a| a.head_sha256 = a.head_sha256.to_uppercase()), 400);
        let mut late = append(LOG, b"", 3, b"{}\n", true);
        late.head_sha256 = head_sha256(b"{}\n");
        assert_eq!(
            receiver.append("laptop", &late).status,
            400,
            "a replace starts at 0"
        );
        assert_eq!(with(&|a| a.offset = u64::MAX), 400);
        assert_eq!(
            receiver.append("../x", &good).status,
            400,
            "a bad machine name"
        );
        // Nothing was written outside the machine's directory.
        let entries: Vec<_> = fs::read_dir(&dir.0).unwrap().collect();
        assert!(entries.is_empty(), "{entries:?}");

        let bodies: [&[u8]; 7] = [
            b"",
            b"{",
            b"[]",
            b"null",
            b"{\"root\":\"claude\"}",
            b"{\"root\":\"claude\",\"path\":\"projects/x.jsonl\",\"offset\":-1,\"head_sha256\":\"\",\"bytes\":\"\"}",
            b"\xff\xfe",
        ];
        for body in bodies {
            let reply = receiver.handle("laptop", Endpoint::Append, body);
            assert_eq!(reply.status, 400, "{}", String::from_utf8_lossy(body));
            assert!(reply.body["error"].is_string());
            assert_eq!(receiver.handle("laptop", Endpoint::Facts, body).status, 400);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_never_followed() {
        use std::os::unix::fs::symlink;
        let (dir, receiver) = receiver();
        let outside = dir.0.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("lane.jsonl"), b"theirs\n").unwrap();
        let machine = receiver.machine_dir("laptop");
        fs::create_dir_all(machine.join("claude")).unwrap();

        // A directory on the way that is a link.
        symlink(&outside, machine.join("claude/projects")).unwrap();
        let reply = receiver.append(
            "laptop",
            &append("projects/lane.jsonl", b"", 0, b"x\n", false),
        );
        assert_eq!(reply.status, 400, "{reply:?}");
        fs::remove_file(machine.join("claude/projects")).unwrap();

        // The file itself a link, to an existing file or to none.
        fs::create_dir_all(machine.join("claude/projects/-w")).unwrap();
        symlink(
            outside.join("lane.jsonl"),
            machine.join("claude/projects/-w/a.jsonl"),
        )
        .unwrap();
        symlink(
            outside.join("new.jsonl"),
            machine.join("claude/projects/-w/b.jsonl"),
        )
        .unwrap();
        for (name, offset) in [("a", 7), ("a", 0), ("b", 0)] {
            let path = format!("projects/-w/{name}.jsonl");
            for replace in [false, true] {
                let offset = if replace { 0 } else { offset };
                let before: &[u8] = if offset == 7 { b"theirs\n" } else { b"" };
                let reply =
                    receiver.append("laptop", &append(&path, before, offset, b"x\n", replace));
                assert_eq!(reply.status, 400, "{path} replace={replace}: {reply:?}");
            }
        }
        assert_eq!(fs::read(outside.join("lane.jsonl")).unwrap(), b"theirs\n");
        assert!(!outside.join("new.jsonl").exists());

        // The machine's own directory a link.
        symlink(&outside, receiver.machine_dir("desk")).unwrap();
        let reply = receiver.append("desk", &append(LOG, b"", 0, b"x\n", false));
        assert_eq!(reply.status, 400);
        let facts = Facts {
            version: 2,
            hostname: "desk".into(),
            ..Facts::default()
        };
        assert_eq!(receiver.facts("desk", &facts).status, 400);
        assert!(!outside.join(FACTS_FILE).exists());
    }

    #[test]
    fn more_than_4_mib_of_file_bytes_is_413() {
        let (_dir, receiver) = receiver();
        let bytes = vec![b'x'; CHUNK_BYTES + 1];
        let reply = receiver.append("laptop", &append(LOG, b"", 0, &bytes, false));
        assert_eq!(reply.status, 413);
        let reply = receiver.handle("laptop", Endpoint::Append, &vec![b' '; MAX_BODY_BYTES + 1]);
        assert_eq!(reply.status, 413);
        // Exactly 4 MiB fits in the body cap.
        let bytes = vec![b'x'; CHUNK_BYTES];
        let body = serde_json::to_vec(&append(LOG, b"", 0, &bytes, false)).unwrap();
        assert!(body.len() <= MAX_BODY_BYTES);
        let reply = receiver.handle("laptop", Endpoint::Append, &body);
        assert_eq!(reply, Reply::new(200, json!({"length": CHUNK_BYTES})));
    }

    #[test]
    fn a_machine_writes_only_its_own_copy() {
        let (_dir, receiver) = receiver();
        assert_eq!(
            receiver
                .append("desk", &append(LOG, b"", 0, b"desk\n", false))
                .status,
            200
        );
        // The same path from another machine is another file.
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"laptop\n", false));
        assert_eq!(reply, Reply::new(200, json!({"length": 7})));
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"x\n", true));
        assert_eq!(reply.status, 200);
        let path = format!("claude/{LOG}");
        assert_eq!(copy(&receiver, "desk", &path), b"desk\n");
        assert_eq!(copy(&receiver, "laptop", &path), b"x\n");
    }

    #[test]
    fn facts_round_trip_and_are_replaced_whole() {
        let (_dir, receiver) = receiver();
        let facts = Facts {
            version: 2,
            hostname: "laptop".into(),
            home: Some("/home/me".into()),
            proc_starts: [(4242, 7788)].into(),
            codex_locks: [("thread".to_owned(), 4250)].into(),
            repos: [
                ("/home/me/work/app".to_owned(), Some("app".to_owned())),
                ("/tmp".to_owned(), None),
            ]
            .into(),
            repo_ids: [
                (
                    "/home/me/work/app".to_owned(),
                    semon_sessions::RepoId::Remote("github.com/me/app".into()),
                ),
                (
                    "/home/me/work/local".to_owned(),
                    semon_sessions::RepoId::Path("/srv/git/local.git".into()),
                ),
                (
                    "/home/me/work/bare".to_owned(),
                    semon_sessions::RepoId::Unknown,
                ),
            ]
            .into(),
            ..Facts::default()
        };
        let body = serde_json::to_vec(&facts).unwrap();
        let reply = receiver.handle("laptop", Endpoint::Facts, &body);
        assert_eq!(reply, Reply::new(200, json!({})));
        let path = receiver.machine_dir("laptop").join(FACTS_FILE);
        assert_eq!(semon_sessions::read_facts(&path).unwrap(), facts);

        let later = Facts {
            proc_starts: Default::default(),
            ..facts
        };
        assert_eq!(receiver.facts("laptop", &later).status, 200);
        assert_eq!(semon_sessions::read_facts(&path).unwrap(), later);
        let mut leftovers: Vec<_> = fs::read_dir(receiver.machine_dir("laptop"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        leftovers.sort();
        #[cfg(unix)]
        let expected = [FACTS_FILE, "facts.json.sources.sqlite"].as_slice();
        #[cfg(not(unix))]
        let expected = [FACTS_FILE].as_slice();
        assert_eq!(
            leftovers, expected,
            "only the original and derived projection remain"
        );
    }

    #[test]
    fn facts_refuse_oversized_and_unknown_card_fields() {
        let (_dir, receiver) = receiver();
        let mut body = serde_json::to_value(Facts {
            version: semon_sessions::FACTS_VERSION,
            hostname: "laptop".into(),
            ..Facts::default()
        })
        .unwrap();
        let card = json!({
            "session_uid": "origin-test/claude/lane", "title": "Manager", "state": "idle",
            "card_posted_at": 123, "last_message_at": 456, "stream": "Warehouse",
            "lane_goal": "Ship the query", "number": "数".repeat(300), "now": "review",
            "next_owner_decision": "none"
        });
        body["stream_cards"] = json!([card]);
        let post = |body: &Value| {
            receiver.handle(
                "laptop",
                Endpoint::Facts,
                &serde_json::to_vec(body).unwrap(),
            )
        };
        assert_eq!(post(&body).status, 200);
        let path = receiver.machine_dir("laptop").join(FACTS_FILE);
        let stored = fs::read(&path).unwrap();
        body["stream_cards"][0]["number"] = json!("数".repeat(301));
        assert_eq!(post(&body).status, 400);
        body["stream_cards"] = json!([card]);
        body["stream_cards"][0]["body"] = json!("extra text");
        assert_eq!(post(&body).status, 400);
        assert_eq!(fs::read(&path).unwrap(), stored);
    }

    #[test]
    fn a_write_that_fails_partway_leaves_the_copy_as_it_was() {
        let (_dir, receiver) = receiver();
        let path = format!("claude/{LOG}");
        assert_eq!(
            receiver
                .append("laptop", &append(LOG, b"", 0, b"one\n", false))
                .status,
            200
        );
        // The next write stops after two bytes and fails.
        FAULT.with(|fault| fault.set(Some(Fault::WriteAfter(2))));
        let reply = receiver.append("laptop", &append(LOG, b"one\n", 4, b"two\n", false));
        assert_eq!(reply.status, 500, "{reply:?}");
        assert_eq!(copy(&receiver, "laptop", &path), b"one\n", "cut back");
        assert_eq!(receiver.used_bytes("laptop"), 4, "not counted");
        // A new file that fails is left empty, which is length 0.
        FAULT.with(|fault| fault.set(Some(Fault::WriteAfter(1))));
        let reply = receiver.append(
            "laptop",
            &append("projects/-w/new.jsonl", b"", 0, b"x\n", false),
        );
        assert_eq!(reply.status, 500);
        assert_eq!(
            copy(&receiver, "laptop", "claude/projects/-w/new.jsonl"),
            b""
        );
        // The retry applies.
        let reply = receiver.append("laptop", &append(LOG, b"one\n", 4, b"two\n", false));
        assert_eq!(reply, Reply::new(200, json!({"length": 8})));
        assert_eq!(copy(&receiver, "laptop", &path), b"one\ntwo\n");
    }

    #[test]
    fn an_enospc_write_gets_507_without_changing_the_copy() {
        let (_dir, receiver) = receiver();
        let path = format!("claude/{LOG}");
        assert_eq!(
            receiver
                .append("laptop", &append(LOG, b"", 0, b"one\n", false))
                .status,
            200
        );
        FAULT.with(|fault| fault.set(Some(Fault::StorageFull)));
        let reply = receiver.append("laptop", &append(LOG, b"one\n", 4, b"two\n", false));
        assert_eq!(reply.status, 507, "{reply:?}");
        assert_eq!(reply.body["code"], "receiver_storage_full");
        assert!(
            reply.body["error"]
                .as_str()
                .unwrap()
                .contains("storage is full")
        );
        assert_eq!(copy(&receiver, "laptop", &path), b"one\n");
        assert_eq!(receiver.used_bytes("laptop"), 4);
        assert_eq!(
            receiver
                .append("laptop", &append(LOG, b"one\n", 4, b"two\n", false))
                .status,
            200
        );
    }

    #[test]
    fn a_failed_sync_is_cut_back_and_a_renamed_replace_counts_as_the_new_copy() {
        let (_dir, receiver) = receiver();
        let path = format!("claude/{LOG}");
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"one\n", false));
        assert_eq!(reply.status, 200);
        // The data sync fails: the append is cut back off.
        FAULT.with(|fault| fault.set(Some(Fault::SyncData)));
        let reply = receiver.append("laptop", &append(LOG, b"one\n", 4, b"two\n", false));
        assert_eq!(reply.status, 500, "{reply:?}");
        assert_eq!(copy(&receiver, "laptop", &path), b"one\n");
        assert_eq!(receiver.used_bytes("laptop"), 4);
        // The directory sync after a replace's rename fails: 500, but the
        // new copy is in place and counted.
        FAULT.with(|fault| fault.set(Some(Fault::SyncDir)));
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"replaced!\n", true));
        assert_eq!(reply.status, 500, "{reply:?}");
        assert_eq!(copy(&receiver, "laptop", &path), b"replaced!\n");
        assert_eq!(receiver.used_bytes("laptop"), 10);
        FAULT.with(|fault| fault.set(Some(Fault::SyncDir)));
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"x\n", true));
        assert_eq!(reply.status, 500);
        assert_eq!(copy(&receiver, "laptop", &path), b"x\n");
        assert_eq!(receiver.used_bytes("laptop"), 2);
        // A replace whose write fails before the rename leaves the copy,
        // its count, and no temporary file.
        FAULT.with(|fault| fault.set(Some(Fault::WriteAfter(3))));
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"longer\n", true));
        assert_eq!(reply.status, 500);
        assert_eq!(copy(&receiver, "laptop", &path), b"x\n");
        assert_eq!(receiver.used_bytes("laptop"), 2);
        let parent = receiver.machine_dir("laptop").join("claude/projects/-work");
        let names: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["lane.jsonl"]);
    }

    #[test]
    fn leftover_temporary_files_are_removed_at_start_and_not_counted() {
        let (dir, receiver) = receiver();
        assert_eq!(
            receiver
                .append("laptop", &append(LOG, b"", 0, b"one\n", false))
                .status,
            200
        );
        let machine = receiver.machine_dir("laptop");
        let facts = Facts {
            version: 2,
            hostname: "laptop".into(),
            ..Facts::default()
        };
        assert_eq!(receiver.facts("laptop", &facts).status, 200);
        let facts_bytes = fs::metadata(machine.join(FACTS_FILE)).unwrap().len();
        // What a crash mid-replace leaves.
        let leftovers = [
            machine.join("claude/projects/-work/.lane.jsonl.77.0.tmp"),
            machine.join(".facts.json.77.1.tmp"),
        ];
        for leftover in &leftovers {
            fs::write(leftover, vec![b'x'; 1000]).unwrap();
        }
        drop(receiver);
        let again = Receiver::new(&dir.0).unwrap();
        assert_eq!(again.used_bytes("laptop"), 4 + facts_bytes);
        for leftover in &leftovers {
            assert!(!leftover.exists(), "{}", leftover.display());
        }
        assert_eq!(copy(&again, "laptop", &format!("claude/{LOG}")), b"one\n");
    }

    #[test]
    fn a_machine_past_its_cap_gets_507() {
        let (dir, receiver) = receiver();
        let receiver = receiver.with_max_bytes(10);
        let path = format!("claude/{LOG}");
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"12345678", false));
        assert_eq!(reply.status, 200);
        let reply = receiver.append("laptop", &append(LOG, b"12345678", 8, b"abcd", false));
        assert_eq!(reply.status, 507, "{reply:?}");
        assert!(reply.body["error"].as_str().unwrap().contains("cap"));
        assert_eq!(copy(&receiver, "laptop", &path), b"12345678");
        // Another machine has its own cap.
        assert_eq!(
            receiver
                .append("desk", &append(LOG, b"", 0, b"12345678", false))
                .status,
            200
        );
        // A replace that shrinks the copy is always taken, and frees room.
        let reply = receiver.append("laptop", &append(LOG, b"", 0, b"12", true));
        assert_eq!(reply.status, 200);
        assert_eq!(receiver.used_bytes("laptop"), 2);
        let reply = receiver.append("laptop", &append(LOG, b"12", 2, b"abcdefgh", false));
        assert_eq!(reply, Reply::new(200, json!({"length": 10})));
        // A new receiver counts what is already there.
        drop(receiver);
        let again = Receiver::new(&dir.0).unwrap().with_max_bytes(10);
        assert_eq!(again.used_bytes("laptop"), 10);
        assert_eq!(again.used_bytes("desk"), 8);
        let reply = again.append("laptop", &append(LOG, b"12abcdefgh", 10, b"!", false));
        assert_eq!(reply.status, 507);
        // Facts count too.
        let facts = Facts {
            version: 2,
            hostname: "x".repeat(64),
            ..Facts::default()
        };
        assert_eq!(again.facts("desk", &facts).status, 507);
    }

    #[test]
    fn appends_to_one_file_are_serialized() {
        let (_dir, receiver) = receiver();
        let receiver = Arc::new(receiver);
        let workers: Vec<_> = (0..8)
            .map(|worker| {
                let receiver = Arc::clone(&receiver);
                std::thread::spawn(move || {
                    let line = format!("{{\"w\":{worker}}}\n").into_bytes();
                    let mut applied = 0;
                    while applied < 20 {
                        let path = receiver.machine_dir("laptop").join(format!("claude/{LOG}"));
                        let current = fs::read(&path).unwrap_or_default();
                        let request = append(LOG, &current, current.len() as u64, &line, false);
                        let reply = receiver.append("laptop", &request);
                        match reply.status {
                            200 => applied += 1,
                            409 => {}
                            status => panic!("{status}: {reply:?}"),
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let copy = copy(&receiver, "laptop", &format!("claude/{LOG}"));
        let lines: Vec<&[u8]> = copy.split_inclusive(|byte| *byte == b'\n').collect();
        assert_eq!(
            lines.len(),
            8 * 20,
            "every applied append is whole, none lost"
        );
        assert!(
            receiver.locks.map().is_empty(),
            "no lock outlives its writers"
        );
    }

    /// `laptop`'s chains of `key`, verified, each with its bytes.
    fn chains(receiver: &Receiver, key: &str) -> Vec<(archive::Chain, Vec<u8>)> {
        let raw = Archive::new(receiver.machine_dir("laptop").join(archive::DIR));
        raw.verify(key).unwrap();
        let mut held = Vec::new();
        for chain in raw.chains(key).unwrap() {
            let mut bytes = Vec::new();
            let mut reader = raw.open_chain(key, &chain).unwrap();
            reader.read_to_end(&mut bytes).unwrap();
            held.push((chain, bytes));
        }
        held
    }

    fn replaced(version: u32, bytes: &[u8]) -> Append {
        let mut request = append(LOG, b"", 0, bytes, true);
        request.redactor_version = version;
        request
    }

    #[test]
    fn a_replace_keeps_the_bytes_it_replaces_in_a_chain() {
        let (_dir, receiver) = receiver();
        let key = format!("claude/{LOG}");
        let (first, second) = (b"{\"a\":1}\n", b"{\"b\":2}\n");
        receiver.append("laptop", &append(LOG, b"", 0, first, false));
        let at = first.len() as u64;
        receiver.append("laptop", &append(LOG, first, at, second, false));
        let whole = [&first[..], &second[..]].concat();
        assert!(chains(&receiver, &key).is_empty(), "appends keep nothing");

        let reply = receiver.append("laptop", &replaced(1, b"{}\n"));
        assert_eq!(reply.status, 200);
        assert_eq!(copy(&receiver, "laptop", &key), b"{}\n");
        let held = chains(&receiver, &key);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].1, whole);
        assert_eq!(held[0].0.sha256, sha256_hex(&whole));

        // The next replace adds a chain; the first stays.
        receiver.append("laptop", &replaced(1, b"{\"c\":3}\n"));
        let held = chains(&receiver, &key);
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].1, whole);
        assert_eq!(held[1].1, b"{}\n");
        // A replace of an empty or missing file has nothing to keep.
        receiver.append("laptop", &replaced(1, b""));
        receiver.append("laptop", &replaced(1, b"x\n"));
        assert_eq!(chains(&receiver, &key).len(), 3);
        let other = "projects/-work/new.jsonl";
        receiver.append("laptop", &append(other, b"", 0, b"first\n", true));
        assert!(chains(&receiver, &format!("claude/{other}")).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replace_keeps_the_bytes_of_a_sealed_log_and_lets_its_seal_retire() {
        let (_dir, receiver) = receiver();
        let key = format!("claude/{LOG}");
        let mut log = Vec::new();
        for line in 0..4000 {
            let text = format!("{{\"line\":{line},\"pad\":\"{:040}\"}}\n", 0);
            log.extend_from_slice(text.as_bytes());
        }
        assert_eq!(
            receiver
                .append("laptop", &append(LOG, b"", 0, &log, false))
                .status,
            200
        );
        let path = receiver.machine_dir("laptop").join(&key);
        let sealed = semon_sessions::sealed::seal(&path, 1, u64::MAX).unwrap();
        assert!(sealed.punched, "the plain file holds a hole");
        assert_ne!(fs::read(&path).unwrap(), log);

        assert_eq!(receiver.append("laptop", &replaced(1, b"{}\n")).status, 200);
        let held = chains(&receiver, &key);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].1, log, "read through the seal");

        // The old seal belongs to bytes a chain holds: it retires.
        let sealed = semon_sessions::sealed::seal(&path, 1, u64::MAX).unwrap();
        assert!(sealed.retired);
        assert_eq!(chains(&receiver, &key)[0].1, log);
    }

    #[test]
    fn a_chain_records_the_version_the_replaced_bytes_were_appended_under() {
        let (_dir, receiver) = receiver();
        let key = format!("claude/{LOG}");
        receiver.append("laptop", &append(LOG, b"", 0, b"one\n", false));
        // The replacement was redacted by version 2; the chain holds the
        // bytes of version 1.
        receiver.append("laptop", &replaced(2, b"two\n"));
        receiver.append("laptop", &replaced(3, b"three\n"));
        // Appends of another version make the file's bytes a mix.
        let mixed = append(LOG, b"three\n", 6, b"more\n", false);
        assert_eq!(receiver.append("laptop", &mixed).status, 200);
        receiver.append("laptop", &replaced(4, b"four\n"));
        let versions: Vec<_> = chains(&receiver, &key)
            .into_iter()
            .map(|(chain, _)| chain.redactor_version)
            .collect();
        assert_eq!(versions, ["1", "2", "mixed"]);

        // Bytes stored with no recorded version are unknown.
        let path = receiver
            .machine_dir("laptop")
            .join("claude/projects/-work/old.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"old\n").unwrap();
        let request = append("projects/-work/old.jsonl", b"", 0, b"new\n", true);
        assert_eq!(receiver.append("laptop", &request).status, 200);
        let held = chains(&receiver, "claude/projects/-work/old.jsonl");
        assert_eq!(held[0].0.redactor_version, "unknown");
        assert_eq!(held[0].1, b"old\n");
    }

    fn versions(receiver: &Receiver, key: &str) -> Vec<String> {
        let mut found = Vec::new();
        for (chain, _) in chains(receiver, key) {
            found.push(chain.redactor_version);
        }
        found
    }

    #[test]
    fn a_failed_write_leaves_the_provenance_of_the_bytes_it_did_not_change() {
        let (_dir, receiver) = receiver();
        let key = format!("claude/{LOG}");
        receiver.append("laptop", &append(LOG, b"", 0, b"one\n", false));
        FAULT.with(|fault| fault.set(Some(Fault::WriteAfter(2))));
        let mut failing = append(LOG, b"one\n", 4, b"two\n", false);
        failing.redactor_version = 2;
        assert_eq!(receiver.append("laptop", &failing).status, 500);
        assert_eq!(copy(&receiver, "laptop", &key), b"one\n");
        receiver.append("laptop", &replaced(3, b"x\n"));
        assert_eq!(versions(&receiver, &key), ["1"]);
    }

    #[test]
    fn a_refused_quota_leaves_the_provenance_of_the_bytes_it_did_not_change() {
        let (dir, unused) = receiver();
        drop(unused);
        let receiver = Receiver::new(&dir.0).unwrap().with_max_bytes(6);
        let key = format!("claude/{LOG}");
        receiver.append("laptop", &append(LOG, b"", 0, b"one\n", false));
        let mut over = append(LOG, b"one\n", 4, b"two\n", false);
        over.redactor_version = 2;
        assert_eq!(receiver.append("laptop", &over).status, 507);
        receiver.append("laptop", &replaced(3, b"x\n"));
        assert_eq!(versions(&receiver, &key), ["1"]);
    }

    #[test]
    fn an_append_of_no_bytes_brings_no_version() {
        let (_dir, receiver) = receiver();
        let key = format!("claude/{LOG}");
        receiver.append("laptop", &append(LOG, b"", 0, b"one\n", false));
        let mut empty = append(LOG, b"one\n", 4, b"", false);
        empty.redactor_version = 2;
        assert_eq!(receiver.append("laptop", &empty).status, 200);
        receiver.append("laptop", &replaced(3, b"x\n"));
        assert_eq!(versions(&receiver, &key), ["1"]);
    }

    /// The file holding `chain`, wherever its source's directory is.
    fn chain_file(receiver: &Receiver, chain: &archive::Chain) -> PathBuf {
        let root = receiver.machine_dir("laptop").join(archive::DIR);
        let name = format!("{}.zst", chain.chain_id);
        fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().path().join(&name))
            .find(|path| path.exists())
            .unwrap()
    }

    #[test]
    fn a_damaged_or_missing_chain_is_not_taken_for_the_bytes_it_should_hold() {
        for corrupt in [true, false] {
            let (_dir, receiver) = receiver();
            let key = format!("claude/{LOG}");
            let raw = Archive::new(receiver.machine_dir("laptop").join(archive::DIR));
            receiver.append("laptop", &append(LOG, b"", 0, b"same\n", false));
            receiver.append("laptop", &replaced(1, b"other\n"));
            let first = raw.chains(&key).unwrap().remove(0);
            let file = chain_file(&receiver, &first);
            let evidence = zstd::bulk::compress(b"not the same\n", 3).unwrap();
            if corrupt {
                fs::write(&file, &evidence).unwrap();
            } else {
                fs::remove_file(&file).unwrap();
            }

            // The same bytes are replaced again: they get a good chain.
            receiver.append("laptop", &replaced(1, b"same\n"));
            receiver.append("laptop", &replaced(1, b"third\n"));
            let held = raw.chains(&key).unwrap();
            assert_eq!(held.len(), 3, "the damaged chain stays listed");
            assert_eq!(held[0], first);
            let mut bytes = Vec::new();
            let mut reader = raw.open_chain(&key, &held[2]).unwrap();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"same\n");
            assert_eq!(file.exists(), corrupt, "nothing is deleted");
            if corrupt {
                assert_eq!(fs::read(&file).unwrap(), evidence);
            }
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use crate::wire::{Status, SyncPhase, SyncTarget, base64_encode, head_sha256};

    fn fixture() -> (PathBuf, Receiver) {
        let dir = std::env::temp_dir().join(format!(
            "semon-status-{}-{}",
            std::process::id(),
            NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let receiver = Receiver::new(&dir).unwrap();
        (dir, receiver)
    }
    fn observation(bytes: &[u8], generation: &str) -> Status {
        Status {
            version: 1,
            observation_id: "a".repeat(32),
            sequence: 1,
            observed_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
            phase: SyncPhase::Syncing,
            runtime: Facts {
                version: semon_sessions::FACTS_VERSION,
                ..Facts::default()
            },
            inventory_complete: true,
            targets: vec![SyncTarget {
                root: "codex".into(),
                path: "sessions/native.jsonl".into(),
                generation: generation.into(),
                target_bytes: bytes.len() as u64,
                acked_bytes: bytes.len() as u64,
                head_sha256: head_sha256(bytes),
            }],
        }
    }
    fn request(bytes: &[u8], generation: &str) -> Append {
        Append {
            redactor_version: crate::redact::VERSION,
            relocation: None,
            root: "codex".into(),
            path: "sessions/native.jsonl".into(),
            generation: Some(generation.into()),
            offset: 0,
            replace: true,
            bytes: base64_encode(bytes),
            head_sha256: head_sha256(bytes),
        }
    }
    #[test]
    fn proof_is_generation_bound_and_durable_and_never_commits_facts() {
        let (dir, receiver) = fixture();
        let bytes = b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"native-id\"}}\n";
        let generation = "b".repeat(32);
        let append = request(bytes, &generation);
        assert_eq!(
            receiver.append("laptop", &append).body["generation"],
            generation
        );
        let status = observation(bytes, &generation);
        assert_eq!(
            receiver.status("laptop", &status).body["confirmed"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(!receiver.machine_dir("laptop").join(FACTS_FILE).exists());
        drop(receiver);
        let resumed = Receiver::new(&dir).unwrap();
        let mut next = status.clone();
        next.sequence += 1;
        next.observed_at_ms += 1;
        assert_eq!(
            resumed.status("laptop", &next).body["confirmed"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        next.sequence += 1;
        next.observed_at_ms += 1;
        next.targets[0].generation = "c".repeat(32);
        assert!(
            resumed.status("laptop", &next).body["confirmed"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn interrupted_metadata_commit_and_same_head_rewrite_fail_closed() {
        let (dir, receiver) = fixture();
        let bytes = b"{}\n";
        let generation = "b".repeat(32);
        receiver.append("laptop", &request(bytes, &generation));
        // Simulate a crash after durable bytes but before the generation marker.
        let marker = receiver
            .machine_dir("laptop")
            .join("sync-generations")
            .join(format!(
                "{}.json",
                sha256_hex(b"codex/sessions/native.jsonl")
            ));
        fs::remove_file(&marker).unwrap();
        let status = observation(bytes, &generation);
        drop(receiver);
        let receiver = Receiver::new(&dir).unwrap();
        assert!(
            receiver.status("laptop", &status).body["confirmed"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        receiver.append("laptop", &request(bytes, &generation));
        // Replacing a copy with identical bytes still changes its identity.
        let path = receiver
            .machine_dir("laptop")
            .join("codex/sessions/native.jsonl");
        fs::rename(&path, path.with_extension("retained")).unwrap();
        fs::write(&path, bytes).unwrap();
        let mut next = status;
        next.sequence += 1;
        next.observed_at_ms += 1;
        assert!(
            receiver.status("laptop", &next).body["confirmed"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn stale_heartbeats_cannot_restore_old_run_liveness_or_unknown_inventory() {
        let (dir, receiver) = fixture();
        let mut status = observation(b"{}\n", &"b".repeat(32));
        assert_eq!(receiver.status("laptop", &status).status, 200);
        assert_eq!(receiver.status("laptop", &status).status, 409);
        status.observation_id = "d".repeat(32);
        status.observed_at_ms += 1;
        assert_eq!(receiver.status("laptop", &status).status, 200);
        status.observation_id = "a".repeat(32);
        status.sequence += 1;
        status.observed_at_ms += 1;
        assert_eq!(receiver.status("laptop", &status).status, 409);
        status.observation_id = "d".repeat(32);
        status.runtime.codex_rollouts = Some(Default::default());
        assert_eq!(receiver.status("laptop", &status).status, 400);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn full_facts_fences_delayed_status_and_permits_later_verified_source_changes() {
        let (dir, receiver) = fixture();
        let bytes = b"{}\n";
        let generation = "b".repeat(32);
        receiver.append("laptop", &request(bytes, &generation));
        let status = observation(bytes, &generation);
        assert_eq!(receiver.status("laptop", &status).status, 200);
        let facts = Facts {
            version: semon_sessions::FACTS_VERSION,
            codex_rollouts: Some(Default::default()),
            push_observation_id: Some(status.observation_id.clone()),
            push_sequence: Some(2),
            ..Facts::default()
        };
        assert_eq!(receiver.facts("laptop", &facts).status, 200);
        let persisted: StoredStatus = serde_json::from_slice(
            &fs::read(receiver.machine_dir("laptop").join("status.json")).unwrap(),
        )
        .unwrap();
        assert!(persisted.confirmed.is_empty());
        let mut delayed = status.clone();
        delayed.observed_at_ms += 1;
        assert_eq!(receiver.status("laptop", &delayed).status, 409);
        let mut archive = request(bytes, &"c".repeat(32));
        archive.path = "archived_sessions/native.jsonl".into();
        assert_eq!(receiver.append("laptop", &archive).status, 200);
        let mut later = status;
        later.sequence = 3;
        later.observed_at_ms += 2;
        later.targets[0].path = archive.path;
        later.targets[0].generation = archive.generation.unwrap();
        assert_eq!(
            receiver.status("laptop", &later).body["confirmed"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let committed: Facts = serde_json::from_slice(
            &fs::read(receiver.machine_dir("laptop").join(FACTS_FILE)).unwrap(),
        )
        .unwrap();
        assert!(committed.codex_rollouts.unwrap().is_empty());
        let orphan = Facts {
            push_observation_id: Some(later.observation_id.clone()),
            ..Facts::default()
        };
        assert_eq!(receiver.facts("laptop", &orphan).status, 400);
        later.sequence = 4;
        later.runtime.push_sequence = Some(1);
        assert_eq!(receiver.status("laptop", &later).status, 400);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn generation_and_status_metadata_obey_quota_and_refused_growth_keeps_proof() {
        let (dir, receiver) = fixture();
        let receiver = receiver.with_max_bytes(4096);
        let generation = "b".repeat(32);
        let bytes = b"{}\n";
        assert_eq!(
            receiver
                .append("laptop", &request(bytes, &generation))
                .status,
            200
        );
        let before = receiver.used_bytes("laptop");
        assert!(before > bytes.len() as u64);
        drop(receiver);
        let receiver = Receiver::new(&dir).unwrap().with_max_bytes(4096);
        assert_eq!(receiver.used_bytes("laptop"), before);
        let mut grow = request(&vec![b'x'; 4096], &generation);
        grow.offset = 3;
        grow.replace = false;
        grow.head_sha256 = head_sha256(&[bytes.as_slice(), &vec![b'x'; 4096]].concat());
        assert_eq!(receiver.append("laptop", &grow).status, 507);
        assert_eq!(receiver.used_bytes("laptop"), before);
        assert_eq!(
            receiver
                .status("laptop", &observation(bytes, &generation))
                .body["confirmed"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let before = receiver.used_bytes("laptop");
        drop(receiver);
        let receiver = Receiver::new(&dir).unwrap();
        assert_eq!(receiver.used_bytes("laptop"), before);
        let zero = receiver.with_max_bytes(0);
        assert_eq!(zero.append("empty", &request(b"", &generation)).status, 507);
        let mut status = observation(b"", &generation);
        status.targets.clear();
        assert_eq!(zero.status("empty", &status).status, 507);
        assert_eq!(zero.used_bytes("empty"), 0);
        assert!(!zero.machine_dir("empty").join("status.json").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn split_line_intermediate_bytes_and_duplicate_targets_are_unproved() {
        let (dir, receiver) = fixture();
        let bytes = b"{\"partial\":";
        let generation = "b".repeat(32);
        receiver.append("laptop", &request(bytes, &generation));
        let mut status = observation(bytes, &generation);
        assert!(
            receiver.status("laptop", &status).body["confirmed"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        status.targets.push(status.targets[0].clone());
        assert_eq!(receiver.status("laptop", &status).status, 400);
        fs::remove_dir_all(dir).unwrap();
    }
}
