//! The generation store: a single writer, immutable Parquet files and an atomically
//! renamed manifest (asi-store.md, Generations, publication and versions).
//!
//! ```text
//! {root}/analytics.lock                    single-writer file lock
//! {root}/analytics/manifest.json           the current generation
//! {root}/analytics/{table}/dt={dt}/g{gen}.parquet  rows with a `_gen` column
//! {root}/analytics/live/dt={dt}/g{gen}.parquet     date-local generations
//! {root}/analytics/manifests/dt={dt}/v{ver}.json    date-local file references
//! ```
//!
//! Event rows bind to their UTC date's event generation. Session-grain rows
//! bind to a separate generation for the same session in its home date.
//! Unchanged event slices keep their data files and existing generation.
//!
//! Once the manifest rename has happened the generation is published, whatever
//! follows: the writer adopts it in memory before the directory fsync, so a failure
//! there is reported but never lets the next publish reuse a visible generation.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arrow::array::{Array, Int64Array, StringArray, TimestampMillisecondArray, UInt32Array};
use arrow::compute::take_record_batch;
use arrow::record_batch::RecordBatch;
use arrow::row::{RowConverter, SortField};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::parquet_io::{int_column, read_batches, string_column, with_generation, write_file};
use crate::schema::{
    AGG_TASK_USAGE, ASI_SCHEMA_VERSION, EVENT_DIGEST_COLUMN, GEN_COLUMN, Kind, PartitionKind,
    SESSION_COLUMN, SESSION_GEN_COLUMN, TABLES, Table, UNKNOWN_DT, dt_from_ms, is_valid_dt,
    live_map_schema, table,
};

pub(crate) const ANALYTICS_DIR: &str = "analytics";
const LOCK_FILE: &str = "analytics.lock";
const MANIFEST_FILE: &str = "manifest.json";
const MANIFEST_TMP: &str = "manifest.json.tmp";
const WATERMARK_FILE: &str = "materialize-watermark.json";
const WATERMARK_TMP: &str = "materialize-watermark.json.tmp";
const RECEIVED_STATUS_FILE: &str = "received-status.json";
const RECEIVED_STATUS_TMP: &str = "received-status.json.tmp";
const RECEIVED_ROTATION_FILE: &str = "received-rotation";
const RECEIVED_ROTATION_TMP: &str = "received-rotation.tmp";
const LIVE_DIR: &str = "live";

/// A file leaves the store this long after the first generation that no longer names it.
pub const RETIREMENT_DELAY_MS: i64 = 10 * 60 * 1000;

/// Source of the time used to stamp unpublication and source loss; injectable for tests.
pub trait Clock {
    fn now_ms(&self) -> i64;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64)
    }
}

impl<T: Clock + ?Sized> Clock for Arc<T> {
    fn now_ms(&self) -> i64 {
        (**self).now_ms()
    }
}

/// Time through which a complete materialization checked the current store.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MaterializeWatermark {
    schema_version: u32,
    pub manifest_generation: u64,
    pub as_of_ms: i64,
    pub as_of: String,
    /// A session drain ended with work remaining after this complete cutoff.
    #[serde(default)]
    pub partial_drain_deferred: bool,
}

impl MaterializeWatermark {
    fn timestamp(ms: i64) -> Option<String> {
        Some(
            chrono::DateTime::from_timestamp_millis(ms)?
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
    }

    /// Read the current complete-pass record if one has been published.
    pub fn read(root: &Path) -> Result<Option<Self>> {
        let path = root.join(ANALYTICS_DIR).join(WATERMARK_FILE);
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match options.open(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let metadata = file.metadata()?;
        const LIMIT: u64 = 4096;
        if !metadata.is_file() || metadata.len() > LIMIT {
            return Err(Error::invalid("invalid materialization watermark file"));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(Error::invalid("materialization watermark too large"));
        }
        let watermark: Self = serde_json::from_slice(&bytes)?;
        if watermark.schema_version != 1
            || Self::timestamp(watermark.as_of_ms).as_deref() != Some(watermark.as_of.as_str())
        {
            return Err(Error::invalid("invalid materialization watermark record"));
        }
        Ok(Some(watermark))
    }

    /// Read a valid watermark only when it belongs to the supplied manifest.
    pub fn matched(root: &Path, manifest: &Manifest) -> Result<Option<Self>> {
        Ok(Self::read(root)?
            .filter(|watermark| watermark.manifest_generation == manifest.generation))
    }
}

/// Writer targets for future publications; retained rows keep their recorded
/// per-session versions and may therefore differ from these targets.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Versions {
    pub transform: u32,
    pub rules: u32,
}

/// A session whose native source is gone. Its rows and versions are kept.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceMissing {
    /// When the writer first found the source missing, in UTC milliseconds.
    pub detected_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    pub table: String,
    /// Relative to the `analytics/` directory.
    pub path: String,
    /// 0 for a cycle file, 1 for a compacted file.
    pub level: u8,
    /// The generation that wrote the file.
    pub generation: u64,
    /// Smallest and largest `_gen` among the rows of the file.
    pub min_row_gen: u64,
    pub max_row_gen: u64,
    pub rows: u64,
    pub bytes: u64,
    /// Decoded size of the rows; compaction bounds its input by it.
    pub memory: u64,
    /// Rows no longer live. `None` means unknown: a publication may have killed rows
    /// of the file, and compaction counts them again before it decides.
    pub dead: Option<u64>,
}

/// At least one validated, stable identifier for a machine.
#[derive(Clone, Debug)]
pub struct MachineIdentity {
    analytics_namespace: Option<String>,
    host_id: Option<String>,
}

impl MachineIdentity {
    pub fn new(analytics_namespace: Option<&str>, host_id: Option<&str>) -> Option<Self> {
        let analytics_namespace = analytics_namespace
            .filter(|value| valid_identity(value, "origin-"))
            .map(str::to_owned);
        let host_id = host_id
            .filter(|value| valid_identity(value, "host-id:"))
            .map(str::to_owned);
        (analytics_namespace.is_some() || host_id.is_some()).then_some(Self {
            analytics_namespace,
            host_id,
        })
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.shares_namespace(other) || self.host_id.is_some() && self.host_id == other.host_id
    }

    pub fn shares_namespace(&self, other: &Self) -> bool {
        self.analytics_namespace.is_some() && self.analytics_namespace == other.analytics_namespace
    }

    pub fn host_conflicts(&self, other: &Self) -> bool {
        self.host_id.is_some() && other.host_id.is_some() && self.host_id != other.host_id
    }

    pub fn received(self, enrollment_id: String) -> OriginIdentity {
        OriginIdentity {
            enrollment_id: Some(enrollment_id),
            analytics_namespace: self.analytics_namespace,
            host_id: self.host_id,
        }
    }
}

pub fn valid_identity(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

/// Machine identity observed by the producer of a published origin.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OriginIdentity {
    #[serde(default)]
    pub enrollment_id: Option<String>,
    #[serde(default)]
    pub analytics_namespace: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
}

impl OriginIdentity {
    pub fn machine_identity(&self) -> Option<MachineIdentity> {
        MachineIdentity::new(self.analytics_namespace.as_deref(), self.host_id.as_deref())
    }
}

/// A T3 publication's input and the receiver enrollment that owns its machine key.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct T3SnapshotCheckpoint {
    pub enrollment_id: Option<String>,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    #[default]
    Healthy,
    ThermalPaused,
    Error,
}

/// Body-free freshness data for one producer and source.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceCheckpoint {
    pub last_event_at_ms: Option<i64>,
    pub last_ingested_at_ms: Option<i64>,
    pub pending_backlog: u64,
    pub state: SourceState,
}

impl SourceCheckpoint {
    pub fn observe(&mut self, event_at_ms: Option<i64>, now_ms: i64, pending_backlog: u64) {
        self.last_event_at_ms = self.last_event_at_ms.max(event_at_ms);
        self.last_ingested_at_ms = self.last_ingested_at_ms.max(Some(now_ms));
        self.pending_backlog = pending_backlog;
        self.state = SourceState::Healthy;
    }
}

/// Group first by producer namespace (T3 machine key for T3), then by source.
pub type SourceCheckpoints = BTreeMap<String, BTreeMap<String, SourceCheckpoint>>;

/// What readers see: the files, the live map and the checkpoints of one generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct FlatManifest {
    pub generation: u64,
    pub schema_version: u32,
    pub versions: Versions,
    pub files: Vec<FileEntry>,
    /// Relative path of the live map; absent before the first publish.
    pub live_map: Option<String>,
    /// Opaque per-namespace input checkpoint (incarnation, snapshot and cursor).
    pub checkpoints: BTreeMap<String, String>,
    /// Durable producer identities, independent of native index rebuilds.
    #[serde(default)]
    pub origin_incarnations: BTreeMap<String, String>,
    /// Stable machine identifiers and receiver enrollments by published namespace.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub origin_identities: BTreeMap<String, OriginIdentity>,
    /// The T3 snapshots published under each machine key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub t3_snapshots: BTreeMap<String, T3SnapshotCheckpoint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_checkpoints: SourceCheckpoints,
    /// Last durable revision exported to `fact_label`.
    pub durable_revision: u64,
    /// Live sessions whose native source is gone, by `session_uid`.
    pub source_missing: BTreeMap<String, SourceMissing>,
}

impl FlatManifest {
    pub(crate) fn files_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a FileEntry> {
        self.files.iter().filter(move |file| file.table == name)
    }

    pub(crate) fn read_live(&self, analytics: &Path) -> Result<HashMap<String, i64>> {
        let mut live = HashMap::new();
        if let Some(path) = &self.live_map {
            let path = checked_path(analytics, path)?;
            for batch in read_batches(&path, Some(&[SESSION_COLUMN, GEN_COLUMN]))? {
                let sessions = string_column(&batch, SESSION_COLUMN)?;
                let generations = int_column(&batch, GEN_COLUMN)?;
                for (uid, generation) in sessions.iter().zip(generations.iter()) {
                    let (Some(uid), Some(generation)) = (uid, generation) else {
                        return Err(Error::invalid("null v9/v5 live row"));
                    };
                    if generation <= 0
                        || generation as u64 > self.generation
                        || live.insert(uid.to_owned(), generation).is_some()
                    {
                        return Err(Error::invalid("invalid v9/v5 live generation"));
                    }
                }
            }
        }
        Ok(live)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PartitionRef {
    pub partition_version: u64,
    pub live_map: String,
    pub manifest_path: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PartitionManifest {
    pub dt: String,
    pub partition_version: u64,
    pub files: Vec<FileEntry>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LiveEntry {
    pub event_gen: Option<i64>,
    pub session_gen: Option<i64>,
    pub event_digest: Option<String>,
}

pub(crate) type LivePartition = BTreeMap<String, LiveEntry>;

#[derive(Default)]
pub(crate) struct LiveIndex {
    pub(crate) by_dt: BTreeMap<String, LivePartition>,
    pub(crate) session_dt: HashMap<String, String>,
    pub(crate) event_dts: HashMap<String, BTreeSet<String>>,
    pub(crate) session_live: HashMap<String, i64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub generation: u64,
    pub schema_version: u32,
    pub versions: Versions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_price_version: Option<String>,
    #[serde(default)]
    pub midday_price_dts: Vec<String>,
    #[serde(default)]
    pub midday_price_boundaries: BTreeMap<String, Vec<i64>>,
    /// Absent only before the first refresh of a v10 snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_prompt_thresholds: Option<Vec<i64>>,
    #[serde(default)]
    pub rollup_days: BTreeMap<String, crate::RollupDay>,
    /// Rollup input generation for dates whose live map advanced only for metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) rollup_input_generations: BTreeMap<String, u64>,
    pub global_files: Vec<FileEntry>,
    pub partitions: BTreeMap<String, PartitionRef>,
    /// Opaque per-namespace input checkpoint (incarnation, snapshot and cursor).
    pub checkpoints: BTreeMap<String, String>,
    /// Durable producer identities, independent of native index rebuilds.
    pub origin_incarnations: BTreeMap<String, String>,
    /// Stable machine identifiers and receiver enrollments by published namespace.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub origin_identities: BTreeMap<String, OriginIdentity>,
    /// The T3 snapshots published under each machine key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub t3_snapshots: BTreeMap<String, T3SnapshotCheckpoint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_checkpoints: SourceCheckpoints,
    /// Last durable revision exported to `fact_label`.
    pub durable_revision: u64,
    /// Live sessions whose native source is gone, by `session_uid`.
    pub source_missing: BTreeMap<String, SourceMissing>,
    /// Files no longer named by the current generation, with a UTC timestamp
    /// in milliseconds taken after unpublication. `None` (JSON `null`) means
    /// the grace period has yet to start.
    pub unpublished: BTreeMap<String, Option<i64>>,
}

impl Manifest {
    pub fn empty() -> Self {
        Self {
            generation: 0,
            schema_version: ASI_SCHEMA_VERSION,
            versions: Versions::default(),
            active_price_version: None,
            midday_price_dts: Vec::new(),
            midday_price_boundaries: BTreeMap::new(),
            price_prompt_thresholds: None,
            rollup_days: BTreeMap::new(),
            rollup_input_generations: BTreeMap::new(),
            global_files: Vec::new(),
            partitions: BTreeMap::new(),
            checkpoints: BTreeMap::new(),
            origin_incarnations: BTreeMap::new(),
            origin_identities: BTreeMap::new(),
            t3_snapshots: BTreeMap::new(),
            source_checkpoints: BTreeMap::new(),
            durable_revision: 0,
            source_missing: BTreeMap::new(),
            unpublished: BTreeMap::new(),
        }
    }

    pub fn files_of<'a>(&'a self, table: &'a str) -> impl Iterator<Item = &'a FileEntry> {
        self.global_files
            .iter()
            .filter(move |file| file.table == table)
    }

    /// Whether reports can use the rollups for every published fact date.
    pub fn rollups_current(&self) -> bool {
        crate::rollups::stale_days(self).is_empty()
    }

    /// Whether tasks can attribute usage for every published fact date.
    pub fn task_usage_current(&self) -> bool {
        crate::rollups::stale_task_usage_days(self).is_empty()
    }

    /// Whether each bucket on this date still has a uniform catalog selector.
    pub fn rollup_pricing_safe(&self, dt: &str, day: &crate::RollupDay) -> bool {
        self.covers_midday_prices(dt, day)
            && self
                .price_prompt_thresholds
                .as_deref()
                .is_some_and(|current| day.covers_prompt_thresholds(current))
    }

    fn covers_midday_prices(&self, dt: &str, day: &crate::RollupDay) -> bool {
        if self
            .midday_price_dts
            .binary_search_by(|date| date.as_str().cmp(dt))
            .is_err()
        {
            return true;
        }
        self.midday_price_boundaries.get(dt).is_some_and(|current| {
            current
                .iter()
                .all(|boundary| day.price_boundaries.binary_search(boundary).is_ok())
        })
    }

    pub(crate) fn stamp_unpublished_at(&mut self, now: i64) {
        for at in self.unpublished.values_mut() {
            at.get_or_insert(now);
        }
    }

    /// Preserve published machine identity and refuse a second origin for the same machine.
    /// The published key also serves as evidence for older local publications.
    pub fn check_origin_identity(
        &self,
        namespace: Option<&str>,
        incoming: &OriginIdentity,
    ) -> Result<()> {
        self.check_origin_claims(namespace, incoming, None)
    }

    /// Check a local mirror against every published origin except its local counterpart.
    pub fn check_local_mirror_identity(
        &self,
        local_namespace: Option<&str>,
        incoming: &OriginIdentity,
    ) -> Result<()> {
        self.check_origin_claims(None, incoming, local_namespace)
    }

    fn check_origin_claims(
        &self,
        namespace: Option<&str>,
        incoming: &OriginIdentity,
        mirrored_local_namespace: Option<&str>,
    ) -> Result<()> {
        for (origin, existing) in &self.origin_identities {
            let enrollment = existing.enrollment_id.as_deref();
            if (namespace == Some(origin.as_str())
                || enrollment.is_some() && enrollment == incoming.enrollment_id.as_deref())
                && (existing.host_id.is_some() && existing.host_id != incoming.host_id
                    || existing.analytics_namespace.is_some()
                        && existing.analytics_namespace != incoming.analytics_namespace)
            {
                let enrollment = incoming
                    .enrollment_id
                    .as_deref()
                    .or(enrollment)
                    .map(|id| format!(" for received enrollment {id}"))
                    .unwrap_or_default();
                return Err(Error::invalid(format!(
                    "machine identity changed for published origin {origin}{enrollment}"
                )));
            }
        }
        let Some(identity) = incoming.machine_identity() else {
            return if incoming.enrollment_id.is_some() {
                Err(Error::invalid(
                    "received origin lacks a stable machine identity",
                ))
            } else {
                Ok(())
            };
        };
        let legacy_origins = self
            .origin_incarnations
            .keys()
            .filter(|origin| !self.origin_identities.contains_key(*origin));
        for origin in self.origin_identities.keys().chain(legacy_origins) {
            let existing = self.origin_identities.get(origin);
            let enrollment = existing.and_then(|entry| entry.enrollment_id.as_deref());
            let matches = identity.analytics_namespace.as_deref() == Some(origin.as_str())
                || existing
                    .and_then(OriginIdentity::machine_identity)
                    .is_some_and(|existing| identity.matches(&existing));
            if !matches
                || (enrollment.is_none() && mirrored_local_namespace == Some(origin.as_str()))
                || (enrollment == incoming.enrollment_id.as_deref()
                    && (enrollment.is_some() || namespace == Some(origin.as_str())))
            {
                continue;
            }
            let message = match (enrollment, incoming.enrollment_id.as_deref()) {
                (Some(old), Some(new)) => format!(
                    "received enrollments {old} and {new} represent the same machine, already published as {origin}; retry with --exclude-machine {new}"
                ),
                (None, Some(id)) => format!(
                    "received enrollment {id} matches existing local origin {origin}; retry with --exclude-machine {id}"
                ),
                (Some(id), None) => format!(
                    "the local machine already has a different origin {origin} from received enrollment {id}; use a separate --cache to materialize the local copy"
                ),
                (None, None) => format!(
                    "the local machine already has a different origin {origin}; use a separate --cache to materialize the local copy"
                ),
            };
            return Err(Error::invalid(message));
        }
        Ok(())
    }
}

/// Rows of one table for one publish, in the table's declared columns (no `_gen`).
#[derive(Clone, Debug)]
pub struct TableBatch {
    pub table: &'static Table,
    pub batch: RecordBatch,
}

/// One cycle's output.
#[derive(Clone, Debug, Default)]
pub struct Update {
    /// The full current rows of the touched sessions (facts), the new rows (labels) or
    /// the whole table (dimensions).
    pub tables: Vec<TableBatch>,
    /// Exactly one local custody record per touched session.
    pub provenance: BTreeMap<String, crate::provenance::Provenance>,
    /// Sessions recomputed whole in this generation, including those with no rows.
    pub touched_sessions: Vec<String>,
    /// Sessions that no longer exist; their rows become dead.
    pub removed_sessions: Vec<String>,
    /// Live sessions to mark as source-missing (kept as they are, added to the manifest).
    pub source_missing: BTreeMap<String, SourceMissing>,
    /// Sessions whose source is back.
    pub source_restored: Vec<String>,
    /// Checkpoints to set, keyed by namespace; others are kept.
    pub checkpoints: BTreeMap<String, String>,
    pub source_checkpoints: SourceCheckpoints,
    pub durable_revision: u64,
    pub versions: Versions,
}

/// A generation whose files are on disk but whose manifest is not yet current.
pub(crate) struct Staged {
    pub manifest: Manifest,
    dirty: BTreeMap<String, PartitionUpdate>,
    sessions: Vec<(String, Option<String>)>,
    /// Files the current manifest names that this one drops; stamped at installation.
    pub dropped: Vec<String>,
}

/// Failure points for tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Fault {
    /// After the new manifest is durable under its temporary name, before the rename.
    BeforeRename,
    /// After the rename, where the directory fsync would be.
    AfterRename,
}

/// Explicit unlock on every return path prevents fork-inherited descriptors from
/// retaining a lock after its owner releases it, before the child reaches exec.
pub(crate) struct LockGuard(File);
impl LockGuard {
    pub(crate) fn acquire(file: File, exclusive: bool) -> Result<Self> {
        lock_file(&file, exclusive)?;
        let guard = Self(file);
        #[cfg(test)]
        INHERITED_LOCKS.with(|capture| {
            if let Some(files) = capture.borrow_mut().as_mut() {
                files.push(guard.0.try_clone().unwrap());
            }
        });
        Ok(guard)
    }
}
impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
#[cfg(test)]
thread_local! {
    pub(crate) static INHERITED_LOCKS: std::cell::RefCell<Option<Vec<File>>> = const { std::cell::RefCell::new(None) };
}

/// Exclusive ownership of a store, acquired before opening or recovering it.
pub struct WriterLock {
    root: PathBuf,
    _file: LockGuard,
}

impl WriterLock {
    /// Retry contention for up to `wait`; all other failures surface immediately.
    pub fn acquire_with_wait(root: &Path, wait: Duration) -> Result<Self> {
        Self::acquire_with_wait_until(root, wait, || false)
    }

    /// Wait for writer ownership while giving the caller a chance to stop.
    pub fn acquire_with_wait_until(
        root: &Path,
        wait: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self> {
        let started = Instant::now();
        loop {
            if cancelled() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "analytics writer lock wait cancelled",
                )
                .into());
            }
            match Self::acquire(root) {
                Err(Error::WriterBusy) => {
                    let remaining = wait.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(Error::WriterBusy);
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(100)));
                }
                result => return result,
            }
        }
    }

    /// Create a store root if needed and acquire its writer lock without recovery.
    pub fn acquire(root: &Path) -> Result<Self> {
        if !root.is_dir() {
            create_durable_dir(root)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(LOCK_FILE))?;
        let file = LockGuard::acquire(file, true)?;
        Ok(Self {
            root: root.to_path_buf(),
            _file: file,
        })
    }

    /// Advance the watermark after a complete materialization while holding the writer lock.
    pub fn write_materialize_watermark(&self, as_of_ms: i64) -> Result<()> {
        let Some(manifest) = read_manifest(&self.root)? else {
            return Ok(());
        };
        let watermark = MaterializeWatermark {
            schema_version: 1,
            manifest_generation: manifest.generation,
            as_of_ms,
            as_of: MaterializeWatermark::timestamp(as_of_ms)
                .ok_or_else(|| Error::invalid("materialization clock out of bounds"))?,
            partial_drain_deferred: false,
        };
        self.write_watermark(&watermark)
    }

    /// Attach a partial drain result only to the complete cutoff observed before it.
    pub fn mark_partial_drain(&self, mut baseline: MaterializeWatermark) -> Result<()> {
        if baseline.partial_drain_deferred
            || MaterializeWatermark::read(&self.root)?.as_ref() != Some(&baseline)
        {
            return Ok(());
        }
        baseline.partial_drain_deferred = true;
        self.write_watermark(&baseline)
    }

    fn write_watermark(&self, watermark: &MaterializeWatermark) -> Result<()> {
        self.write_receiver_metadata(
            WATERMARK_FILE,
            WATERMARK_TMP,
            &serde_json::to_vec(watermark)?,
        )
    }

    /// Publish receiver coverage independently of the current analytics generation.
    /// Each skipped pair contains an enrollment ID and its display label.
    pub fn write_received_status(&self, skipped: &[(String, String)]) -> Result<()> {
        let mut origins_by_enrollment = BTreeMap::<String, Vec<String>>::new();
        if !skipped.is_empty()
            && let Some(manifest) = read_manifest(&self.root)?
        {
            for (key, identity) in manifest.origin_identities {
                if valid_identity(&key, "origin-")
                    && let Some(id) = identity.enrollment_id
                {
                    origins_by_enrollment.entry(id).or_default().push(key);
                }
            }
        }
        let skipped_machines: Vec<_> = skipped.iter().map(|(_, label)| label).collect();
        let skipped_entries: Vec<_> = skipped
            .iter()
            .map(|(id, label)| {
                let origins = origins_by_enrollment.get(id).map_or(&[][..], Vec::as_slice);
                serde_json::json!({"label": label, "origins": origins})
            })
            .collect();
        let now = chrono::DateTime::<chrono::Utc>::from(SystemTime::now());
        let status = serde_json::json!({
            "skipped_count": skipped_entries.len(),
            "skipped_machines": skipped_machines,
            "skipped_entries": skipped_entries,
            "updated_at_utc": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        });
        self.write_receiver_metadata(
            RECEIVED_STATUS_FILE,
            RECEIVED_STATUS_TMP,
            &serde_json::to_vec(&status)?,
        )
    }

    /// Remember the last origin served before the shared budget ran out.
    pub fn write_received_rotation(&self, last_served: &str) -> Result<()> {
        self.write_receiver_metadata(
            RECEIVED_ROTATION_FILE,
            RECEIVED_ROTATION_TMP,
            last_served.as_bytes(),
        )
    }

    fn write_receiver_metadata(&self, name: &str, temp_name: &str, bytes: &[u8]) -> Result<()> {
        let analytics = self.root.join(ANALYTICS_DIR);
        create_durable_dir(&analytics)?;
        let temporary = analytics.join(temp_name);
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if name == WATERMARK_FILE {
                options.mode(0o600);
            }
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, analytics.join(name))?;
        sync_dir(&analytics)
    }
}

/// Read the last origin served by a partial multi-origin drain.
pub fn read_received_rotation(root: &Path) -> Result<Option<String>> {
    match fs::read_to_string(root.join(ANALYTICS_DIR).join(RECEIVED_ROTATION_FILE)) {
        Ok(key) => Ok(Some(key)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn lock_file(file: &File, exclusive: bool) -> Result<()> {
    let locked = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match locked {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(Error::WriterBusy),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Aggregate work in completed rollup refreshes during session publication.
#[derive(Clone, Copy, Default)]
pub struct RollupWork {
    pub elapsed: Duration,
    pub days: usize,
    /// Step and turn Parquet inputs from an earlier generation.
    pub reused_fragments: usize,
    /// Time visiting retained fragments, including applying their batches.
    pub reused_fragment_time: Duration,
    /// Step and turn Parquet inputs written by the staged generation.
    pub new_fragments: usize,
    /// Time visiting newly written fragments, including applying their batches.
    pub new_fragment_time: Duration,
}

impl std::ops::AddAssign for RollupWork {
    fn add_assign(&mut self, other: Self) {
        self.elapsed += other.elapsed;
        self.days += other.days;
        self.reused_fragments += other.reused_fragments;
        self.reused_fragment_time += other.reused_fragment_time;
        self.new_fragments += other.new_fragments;
        self.new_fragment_time += other.new_fragment_time;
    }
}

/// In-memory work totals from session publication cycles.
#[derive(Clone, Copy, Default)]
pub struct SessionPublishWork {
    pub input_read_time: Duration,
    pub input_changes: usize,
    pub rollups: RollupWork,
}

impl std::ops::AddAssign for SessionPublishWork {
    fn add_assign(&mut self, other: Self) {
        self.input_read_time += other.input_read_time;
        self.input_changes += other.input_changes;
        self.rollups += other.rollups;
    }
}

/// The analytics writer for one store directory. Holding it holds `analytics.lock`.
pub struct Store<C: Clock = SystemClock> {
    pub(crate) analytics: PathBuf,
    pub(crate) clock: C,
    pub(crate) manifest: Manifest,
    index: LiveIndex,
    recovery_needed: std::cell::Cell<bool>,
    session_publish_work: std::cell::Cell<SessionPublishWork>,
    pub(crate) partitions: BTreeMap<String, PartitionManifest>,
    origin_identity: Option<(String, OriginIdentity)>,
    #[cfg(test)]
    pub(crate) fault: Option<Fault>,
    lock: WriterLock,
}

impl Store<SystemClock> {
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_with_clock(root, SystemClock)
    }

    /// Update an existing catalog under the writer lock without loading session live maps.
    pub fn publish_prices_with_lock(
        lock: WriterLock,
        version: &str,
        rates: &[crate::input::Price],
        custody_bundle: Option<&Path>,
    ) -> Result<u64> {
        let analytics = lock.root.join(ANALYTICS_DIR);
        let (manifest, _) = read_manifest_with_mtime(&lock.root)?.ok_or_else(|| {
            Error::invalid("materialize the analytics store before publishing prices")
        })?;
        let custody = custody_bundle
            .map(|bundle| {
                let namespace = crate::export::read_receipt(bundle)?.source_namespace;
                let incarnation =
                    manifest
                        .origin_incarnations
                        .get(&namespace)
                        .ok_or_else(|| {
                            Error::invalid("custody producer is absent from the analytics store")
                        })?;
                crate::historical_prices::HistoricalPrices::read(bundle, &namespace, incarnation)
            })
            .transpose()?;
        let mut store = Self {
            analytics,
            clock: SystemClock,
            manifest,
            index: LiveIndex::default(),
            recovery_needed: std::cell::Cell::new(true),
            session_publish_work: std::cell::Cell::new(SessionPublishWork::default()),
            partitions: BTreeMap::new(),
            origin_identity: None,
            #[cfg(test)]
            fault: None,
            lock,
        };
        if let Some(custody) = custody {
            store.publish_price_replacement(
                Some((version, rates)),
                Some(&crate::publish::override_batch(custody.override_rows())?),
            )
        } else {
            store.publish_prices(version, rates)
        }
    }
}

impl<C: Clock> Store<C> {
    /// Takes the writer lock and discards files of a generation that never committed.
    pub fn open_with_clock(root: &Path, clock: C) -> Result<Self> {
        Self::open_with_lock(WriterLock::acquire(root)?, clock)
    }

    /// Open and recover a store while retaining an already acquired writer lock.
    pub fn open_with_lock(lock: WriterLock, clock: C) -> Result<Self> {
        let analytics = lock.root.join(ANALYTICS_DIR);
        create_durable_dir(&analytics)?;
        let manifest = read_manifest_in(&analytics)?.unwrap_or_else(Manifest::empty);
        let partitions = read_partitions_in(&analytics, &manifest)?;
        let index = LiveIndex::read(&analytics, &manifest)?;
        crate::provenance::validate(
            &analytics,
            &partitions,
            &index.by_dt,
            index.session_live.len(),
        )?;
        discard_uncommitted(&analytics, &manifest)?;
        Ok(Self {
            analytics,
            clock,
            manifest,
            index,
            recovery_needed: std::cell::Cell::new(false),
            session_publish_work: std::cell::Cell::new(SessionPublishWork::default()),
            partitions,
            origin_identity: None,
            #[cfg(test)]
            fault: None,
            lock,
        })
    }

    /// Access receiver metadata operations under this store's writer lock.
    pub fn writer_lock(&self) -> &WriterLock {
        &self.lock
    }

    /// Bind an admitted local producer in memory; publication persists it.
    pub fn bind_origin(&mut self, namespace: &str, incarnation: &str) -> Result<()> {
        if self
            .manifest
            .origin_incarnations
            .get(namespace)
            .is_some_and(|found| found != incarnation)
        {
            return Err(Error::invalid(
                "local producer identity differs from manifest",
            ));
        }
        self.manifest
            .origin_incarnations
            .insert(namespace.to_owned(), incarnation.to_owned());
        Ok(())
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Drain diagnostic counters without changing published state.
    pub fn take_session_publish_work(&self) -> SessionPublishWork {
        self.session_publish_work.take()
    }

    pub(crate) fn record_session_publish_work(&self, work: SessionPublishWork) {
        let mut total = self.session_publish_work.get();
        total += work;
        self.session_publish_work.set(total);
    }

    /// Refresh writer observations without installing new analytics data files.
    pub fn refresh_source_checkpoints(&mut self, updates: SourceCheckpoints) -> Result<()> {
        if self.manifest.generation == 0
            || !updates.iter().any(|(producer, sources)| {
                let current = self.manifest.source_checkpoints.get(producer);
                sources.iter().any(|(source, checkpoint)| {
                    current.and_then(|current| current.get(source)) != Some(checkpoint)
                })
            })
        {
            return Ok(());
        }
        let mut manifest = self.manifest.clone();
        extend_source_checkpoints(&mut manifest.source_checkpoints, updates);
        self.publish_manifest(manifest, None)
    }

    /// Stage machine evidence with the next publication of the bound producer.
    pub fn bind_machine_identity(
        &mut self,
        namespace: &str,
        identity: OriginIdentity,
    ) -> Result<()> {
        self.manifest
            .check_origin_identity(Some(namespace), &identity)?;
        self.origin_identity = Some((namespace.to_owned(), identity));
        Ok(())
    }

    pub(crate) fn origin_identity_changed(&self) -> bool {
        self.origin_identity
            .as_ref()
            .is_some_and(|(namespace, identity)| {
                self.manifest.origin_identities.get(namespace) != Some(identity)
            })
    }

    pub fn live_map(&self) -> &HashMap<String, i64> {
        &self.index.session_live
    }

    /// Reloads the published manifest and its matching live map while retaining
    /// this process's writer lock.
    ///
    /// A directory fsync failure can be reported after the manifest rename has
    /// made a generation visible. Writers use this before retrying such an
    /// operation so they do not publish from a stale checkpoint.
    pub fn reload_manifest(&mut self) -> Result<()> {
        let mut manifest = match read_manifest_in(&self.analytics)? {
            Some(manifest) => manifest,
            None if self.manifest.generation == 0 => Manifest::empty(),
            None => {
                return Err(Error::invalid(
                    "published analytics manifest disappeared; preserve or export the store before recovery",
                ));
            }
        };
        let partitions = read_partitions_in(&self.analytics, &manifest)?;
        let index = LiveIndex::read(&self.analytics, &manifest)?;
        crate::provenance::validate(
            &self.analytics,
            &partitions,
            &index.by_dt,
            index.session_live.len(),
        )?;
        for (namespace, incarnation) in &self.manifest.origin_incarnations {
            if manifest
                .origin_incarnations
                .get(namespace)
                .is_some_and(|found| found != incarnation)
            {
                return Err(Error::invalid(
                    "local producer identity changed during reload",
                ));
            }
            manifest
                .origin_incarnations
                .insert(namespace.clone(), incarnation.clone());
        }
        discard_uncommitted(&self.analytics, &manifest)?;
        self.recovery_needed.set(false);
        self.manifest = manifest;
        self.index = index;
        self.partitions = partitions;
        Ok(())
    }

    pub fn analytics_dir(&self) -> &Path {
        &self.analytics
    }

    pub(crate) fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// Writes one generation and makes it current. A crash before the manifest rename
    /// leaves the previous generation. An error after the rename still leaves this
    /// store holding the new generation: it is visible to readers.
    pub fn publish(&mut self, update: &Update) -> Result<u64> {
        let staged = self.stage(update)?;
        let generation = staged.manifest.generation;
        self.install(staged)?;
        Ok(generation)
    }

    /// Replace the active catalog independently of session publication.
    pub fn publish_prices(
        &mut self,
        price_version: &str,
        rates: &[crate::input::Price],
    ) -> Result<u64> {
        self.publish_price_replacement(Some((price_version, rates)), None)
    }

    /// Replace the catalog of verified step overrides.
    pub fn publish_price_overrides(
        &mut self,
        overrides: &[crate::historical_prices::PriceOverrideRow],
    ) -> Result<u64> {
        self.publish_price_replacement(None, Some(&crate::publish::override_batch(overrides)?))
    }

    fn publish_price_replacement(
        &mut self,
        catalog: Option<(&str, &[crate::input::Price])>,
        overrides: Option<&RecordBatch>,
    ) -> Result<u64> {
        use crate::schema::{DIM_PRICE, DIM_PRICE_OVERRIDE};
        let hydrate_metadata = catalog.is_some() && self.manifest.price_prompt_thresholds.is_none();
        let catalog = catalog.filter(|(version, _)| {
            self.manifest.active_price_version.as_deref() != Some(*version)
                || self.manifest.files_of(DIM_PRICE.name).next().is_none()
        });
        if catalog.is_none() && overrides.is_none() && !hydrate_metadata {
            return Ok(self.manifest.generation);
        }
        self.prepare_files()?;
        let mut manifest = self.manifest.clone();
        manifest.generation += 1;
        let generation = manifest.generation;
        if let Some((version, rates)) = catalog {
            let batch = crate::publish::price_batch(version, rates)?;
            crate::rollups::price_metadata(&mut manifest, std::slice::from_ref(&batch))?;
            manifest.active_price_version = Some(version.to_owned());
            self.replace_price_file(&mut manifest, &DIM_PRICE, &batch)?;
        } else if hydrate_metadata {
            crate::rollups::ensure_price_metadata(&self.analytics, &mut manifest)?;
        }
        if let Some(batch) = overrides {
            self.replace_price_file(&mut manifest, &DIM_PRICE_OVERRIDE, batch)?;
            // The catalog-only entry point deliberately opens no live maps.
            let loaded;
            let index = if self.partitions.len() == manifest.partitions.len() {
                &self.index
            } else {
                loaded = LiveIndex::read(&self.analytics, &manifest)?;
                &loaded
            };
            let dirty =
                crate::rollups::override_days(&self.analytics, &self.manifest, &manifest, index)?;
            crate::rollups::refresh(
                &self.analytics,
                &mut manifest,
                index,
                &[],
                crate::rollups::RefreshDays::Overrides(dirty),
                false,
            )?;
        }
        self.publish_manifest(manifest, None)?;
        self.recovery_needed.set(false);
        self.stamp_unpublication()?;
        Ok(generation)
    }

    fn replace_price_file(
        &self,
        manifest: &mut Manifest,
        table: &'static Table,
        batch: &RecordBatch,
    ) -> Result<()> {
        manifest.global_files.retain(|file| {
            if file.table == table.name {
                manifest.unpublished.entry(file.path.clone()).or_default();
                false
            } else {
                true
            }
        });
        let generation = manifest.generation;
        manifest.global_files.push(write_level0(
            &self.analytics,
            table,
            batch,
            format!("{}/g{generation}.parquet", table.name),
            generation,
        )?);
        Ok(())
    }

    pub(crate) fn publish_t3(
        &mut self,
        machine: &str,
        checkpoint: T3SnapshotCheckpoint,
        tables: [(&'static Table, Vec<crate::Row>); 5],
        source_checkpoints: SourceCheckpoints,
        versions: Versions,
    ) -> Result<u64> {
        self.prepare_files()?;
        let mut manifest = self.manifest.clone();
        manifest.generation += 1;
        let changed =
            crate::t3_storage::replace_machine(&self.analytics, &mut manifest, machine, tables)?;
        if let Some((namespace, identity)) = &self.origin_identity {
            manifest.check_origin_identity(Some(namespace), identity)?;
            manifest
                .origin_identities
                .insert(namespace.clone(), identity.clone());
        }
        manifest.t3_snapshots.insert(machine.to_owned(), checkpoint);
        extend_source_checkpoints(&mut manifest.source_checkpoints, source_checkpoints);
        if changed || self.origin_identity_changed() {
            manifest.versions = versions;
            crate::rollups::refresh(
                &self.analytics,
                &mut manifest,
                &self.index,
                &[],
                crate::rollups::RefreshDays::Facts {
                    sessions: BTreeSet::new(),
                    pricing: BTreeSet::new(),
                },
                false,
            )?;
        } else {
            manifest.generation = self.manifest.generation;
        }
        let generation = manifest.generation;
        self.install(Staged {
            manifest,
            dirty: BTreeMap::new(),
            sessions: Vec::new(),
            dropped: Vec::new(),
        })?;
        Ok(generation)
    }

    /// Refresh stale projections and convert flat T3 snapshots in one publication.
    pub fn sync_rollups(&mut self) -> Result<u64> {
        let upgrade_t3 = crate::t3_storage::needs_upgrade(&self.manifest);
        let hydrate_metadata = !crate::rollups::has_price_metadata(&self.manifest)
            && self
                .manifest
                .files_of(crate::schema::DIM_PRICE.name)
                .next()
                .is_some();
        let mut manifest = Cow::Borrowed(&self.manifest);
        if hydrate_metadata {
            crate::rollups::ensure_price_metadata(&self.analytics, manifest.to_mut())?;
        }
        let thresholds = manifest
            .price_prompt_thresholds
            .as_deref()
            .unwrap_or_default();
        let usage_days: BTreeSet<_> = manifest
            .rollup_days
            .iter()
            .filter(|(dt, day)| {
                !day.covers_prompt_thresholds(thresholds) || !manifest.covers_midday_prices(dt, day)
            })
            .map(|(dt, _)| dt.clone())
            .collect();
        if !upgrade_t3
            && !hydrate_metadata
            && usage_days.is_empty()
            && manifest.rollups_current()
            && manifest.task_usage_current()
        {
            return Ok(self.manifest.generation);
        }
        self.prepare_files()?;
        let mut manifest = manifest.into_owned();
        manifest.generation += 1;
        if upgrade_t3 {
            crate::t3_storage::upgrade(&self.analytics, &mut manifest)?;
        }
        let rollups = crate::rollups::refresh(
            &self.analytics,
            &mut manifest,
            &self.index,
            &[],
            crate::rollups::RefreshDays::Facts {
                sessions: BTreeSet::new(),
                pricing: usage_days,
            },
            true,
        )?;
        self.record_session_publish_work(SessionPublishWork {
            rollups,
            ..Default::default()
        });
        self.publish_manifest(manifest, None)?;
        self.recovery_needed.set(false);
        self.stamp_unpublication()?;
        Ok(self.manifest.generation)
    }

    /// Writes the files of the next generation and fsyncs them; the manifest still
    /// names the previous generation.
    pub(crate) fn stage(&self, update: &Update) -> Result<Staged> {
        let mut origin_identities = self.manifest.origin_identities.clone();
        if let Some((namespace, identity)) = &self.origin_identity {
            self.manifest
                .check_origin_identity(Some(namespace), identity)?;
            origin_identities.insert(namespace.clone(), identity.clone());
        }
        let touched: HashSet<&str> = update.touched_sessions.iter().map(String::as_str).collect();
        if update
            .removed_sessions
            .iter()
            .any(|session| touched.contains(session.as_str()))
        {
            return Err(Error::invalid("a session is both touched and removed"));
        }
        if update.durable_revision < self.manifest.durable_revision {
            return Err(Error::invalid(
                "the durable revision checkpoint went backwards",
            ));
        }
        let mut seen = HashSet::new();
        if !update
            .tables
            .iter()
            .all(|item| seen.insert(item.table.name))
        {
            return Err(Error::invalid("a table appears twice in one update"));
        }

        if touched.len() != update.touched_sessions.len()
            || update.provenance.len() != touched.len()
            || update
                .provenance
                .keys()
                .any(|uid| !touched.contains(uid.as_str()))
        {
            return Err(Error::invalid(
                "each touched session requires exactly one provenance record",
            ));
        }
        if update
            .tables
            .iter()
            .any(|item| item.table.name == crate::provenance::TABLE.name)
        {
            return Err(Error::invalid(
                "provenance must use the typed publication contract",
            ));
        }
        let mut tables = update.tables.clone();
        if !update.provenance.is_empty() {
            tables.push(TableBatch {
                table: &crate::provenance::TABLE,
                batch: crate::provenance::batch(&update.provenance)?,
            });
        }
        let generation = self.manifest.generation + 1;
        let stamp = generation as i64;
        let mut manifest = self.manifest.clone();
        let mut dropped = Vec::new();
        let mut incoming = Incoming::default();
        for (index, item) in tables.iter().enumerate() {
            if item.table.kind == Kind::OriginSnapshot
                || matches!(
                    item.table.name,
                    "agg_usage_daily"
                        | "agg_activity_daily"
                        | "agg_session_activity"
                        | "agg_task_usage"
                        | "dim_price_override"
                )
            {
                return Err(Error::invalid(
                    "use the dedicated publisher for T3 snapshots, derived tables or price overrides",
                ));
            }
            with_generation(item.table, &item.batch, 0)?;
            if item.table.is_partitioned() {
                incoming.add(index, item, &touched)?;
            }
        }
        let mut dirty = BTreeMap::new();
        let mut event_days = BTreeSet::new();
        let mut sessions = Vec::new();
        for uid in update
            .touched_sessions
            .iter()
            .chain(&update.removed_sessions)
        {
            let session_dt = touched
                .contains(uid.as_str())
                .then(|| incoming.session_dt(uid));
            sessions.push((uid.clone(), session_dt.clone()));
            let old_event_dates = self.index.event_dts.get(uid).into_iter().flatten();
            let new_events = incoming.events.get(uid);
            let days: BTreeSet<&str> = old_event_dates
                .map(String::as_str)
                .chain(
                    new_events
                        .into_iter()
                        .flat_map(|days| days.keys().map(String::as_str)),
                )
                .chain(self.index.session_dt.get(uid).map(String::as_str))
                .chain(session_dt.as_deref())
                .collect();
            for dt in days {
                let old = self.index.by_dt.get(dt).and_then(|live| live.get(uid));
                let event = new_events.and_then(|days| days.get(dt));
                let digest = event.map(|slice| slice.digest(&tables)).transpose()?;
                let event_changed =
                    digest.as_ref() != old.and_then(|entry| entry.event_digest.as_ref());
                if event_changed && dt != UNKNOWN_DT {
                    event_days.insert(dt.to_owned());
                }
                let session_gen = (session_dt.as_deref() == Some(dt)).then_some(stamp);
                let old_session_gen = old.and_then(|entry| entry.session_gen);
                if !event_changed && old_session_gen == session_gen {
                    continue;
                }
                let change = dirty
                    .entry(dt.to_owned())
                    .or_insert_with(|| self.partition_update(dt));
                let entry = LiveEntry {
                    session_gen,
                    event_digest: digest,
                    event_gen: if event_changed {
                        event.map(|_| stamp)
                    } else {
                        old.and_then(|entry| entry.event_gen)
                    },
                };
                if let Some(old) = old {
                    for file in &mut change.manifest.files {
                        let dying = match storage_table(&file.table).map(|t| t.partition) {
                            Some(PartitionKind::EventTime(_)) if event_changed => old.event_gen,
                            Some(PartitionKind::SessionGrain(_))
                                if old_session_gen != session_gen =>
                            {
                                old.session_gen
                            }
                            _ => None,
                        };
                        if file.level == 1
                            && dying.is_some_and(|stamp| {
                                (file.min_row_gen..=file.max_row_gen).contains(&(stamp as u64))
                            })
                        {
                            file.dead = None;
                        }
                    }
                }
                if event_changed && let Some(event) = event {
                    change.add_rows(event);
                }
                if session_gen.is_some()
                    && let Some(rows) = incoming.sessions.get(uid)
                {
                    change.add_rows(rows);
                }
                change.entries.insert(uid.clone(), entry);
            }
        }

        let removed: HashSet<_> = update.removed_sessions.iter().collect();
        let mut source_missing = self.manifest.source_missing.clone();
        for session in update
            .removed_sessions
            .iter()
            .chain(&update.source_restored)
        {
            source_missing.remove(session);
        }
        source_missing.extend(update.source_missing.clone());
        if let Some(stray) = source_missing.keys().find(|uid| {
            removed.contains(uid)
                || !(touched.contains(uid.as_str()) || self.live_map().contains_key(*uid))
        }) {
            return Err(Error::invalid(format!(
                "{stray} is marked source-missing but is not a live session"
            )));
        }

        let session_days = crate::rollups::changed_session_days(
            &self.analytics,
            &self.manifest,
            &self.index,
            &sessions,
            &tables,
            &event_days,
        )?;
        self.prepare_files()?;
        manifest.generation = generation;
        if crate::t3_storage::needs_upgrade(&manifest) {
            crate::t3_storage::upgrade(&self.analytics, &mut manifest)?;
        }
        for item in tables.iter().filter(|item| !item.table.is_partitioned()) {
            if item.table.kind == Kind::Dimension {
                manifest.global_files.retain(|file| {
                    if file.table == item.table.name {
                        dropped.push(file.path.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            if item.batch.num_rows() != 0 || item.table.kind == Kind::Dimension {
                let path = format!("{}/g{generation}.parquet", item.table.name);
                manifest.global_files.push(write_level0(
                    &self.analytics,
                    item.table,
                    &item.batch,
                    path,
                    generation,
                )?);
            }
        }
        for (dt, change) in &mut dirty {
            if dt != UNKNOWN_DT {
                if event_days.contains(dt) || session_days.contains(dt) {
                    manifest.rollup_input_generations.remove(dt);
                } else if let Some(old) = self.manifest.partitions.get(dt) {
                    manifest.rollup_input_generations.insert(
                        dt.clone(),
                        crate::rollups::source_generation(&self.manifest, dt, &old.live_map),
                    );
                }
            }
            for (index, rows) in &change.rows {
                let item = &tables[*index];
                let batch = take_record_batch(&item.batch, &UInt32Array::from(rows.clone()))?;
                let path = format!("{}/dt={dt}/g{generation}.parquet", item.table.name);
                change.manifest.files.push(write_level0(
                    &self.analytics,
                    item.table,
                    &batch,
                    path,
                    generation,
                )?);
            }
            let live_path = format!("{LIVE_DIR}/dt={dt}/g{generation}.parquet");
            let mut live = self.index.by_dt.get(dt).cloned().unwrap_or_default();
            apply_live_delta(&mut live, &change.entries);
            write_live_map(&self.analytics.join(&live_path), &live)?;
            let reference = write_partition(&self.analytics, &change.manifest, live_path)?;
            if let Some(old) = manifest.partitions.insert(dt.clone(), reference) {
                dropped.extend([old.live_map, old.manifest_path]);
            }
        }

        let mut checkpoints = self.manifest.checkpoints.clone();
        checkpoints.extend(update.checkpoints.clone());
        let mut source_checkpoints = self.manifest.source_checkpoints.clone();
        extend_source_checkpoints(&mut source_checkpoints, update.source_checkpoints.clone());
        manifest.versions = update.versions.clone();
        manifest.origin_identities = origin_identities;
        manifest.checkpoints = checkpoints;
        manifest.source_checkpoints = source_checkpoints;
        manifest.durable_revision = update.durable_revision;
        manifest.source_missing = source_missing;
        if tables
            .iter()
            .any(|item| item.table.name == crate::schema::DIM_PRICE.name)
        {
            manifest.price_prompt_thresholds = None;
            crate::rollups::ensure_price_metadata(&self.analytics, &mut manifest)?;
        }
        let rollups = crate::rollups::refresh(
            &self.analytics,
            &mut manifest,
            &self.index,
            &sessions,
            crate::rollups::RefreshDays::Facts {
                sessions: session_days,
                pricing: BTreeSet::new(),
            },
            true,
        )?;
        self.record_session_publish_work(SessionPublishWork {
            rollups,
            ..Default::default()
        });
        Ok(Staged {
            manifest,
            dirty,
            sessions,
            dropped,
        })
    }

    pub(crate) fn prepare_files(&self) -> Result<()> {
        if self.recovery_needed.replace(true) {
            discard_uncommitted(&self.analytics, &self.manifest)?;
        }
        Ok(())
    }

    fn partition_update(&self, dt: &str) -> PartitionUpdate {
        let mut manifest = self
            .partitions
            .get(dt)
            .cloned()
            .unwrap_or_else(|| PartitionManifest {
                dt: dt.to_owned(),
                partition_version: 0,
                files: Vec::new(),
            });
        manifest.partition_version += 1;
        PartitionUpdate {
            manifest,
            entries: BTreeMap::new(),
            rows: BTreeMap::new(),
        }
    }

    /// Makes a staged generation current: the manifest is written under a temporary
    /// name and fsynced, renamed into place, and the directory is fsynced. The
    /// rename is the publication: from there on this store holds the new manifest
    /// and live map even if the directory fsync fails, so no later generation can
    /// reuse a number a reader may already see.
    pub(crate) fn install(&mut self, staged: Staged) -> Result<()> {
        let Staged {
            mut manifest,
            dirty,
            sessions,
            dropped,
        } = staged;
        for path in dropped {
            manifest.unpublished.entry(path).or_default();
        }
        self.publish_manifest(manifest, Some((dirty, sessions)))?;
        self.stamp_unpublication()
    }

    fn publish_manifest(&mut self, manifest: Manifest, changes: Option<LiveChanges>) -> Result<()> {
        let temporary = self.analytics.join(MANIFEST_TMP);
        write_manifest_temporary(&self.analytics, &manifest)?;
        #[cfg(test)]
        self.inject(Fault::BeforeRename)?;
        fs::rename(&temporary, self.analytics.join(MANIFEST_FILE))?;
        self.manifest = manifest;
        if let Some((dirty, sessions)) = changes {
            self.recovery_needed.set(false);
            for (dt, change) in dirty {
                self.index.install(&dt, change.entries);
                self.partitions.insert(dt, change.manifest);
            }
            for (uid, dt) in sessions {
                if let Some(dt) = dt {
                    self.index.session_dt.insert(uid.clone(), dt);
                    self.index
                        .session_live
                        .insert(uid, self.manifest.generation as i64);
                } else {
                    self.index.session_dt.remove(&uid);
                    self.index.session_live.remove(&uid);
                }
            }
        }
        #[cfg(test)]
        self.inject(Fault::AfterRename)?;
        sync_dir(&self.analytics)
    }

    fn stamp_unpublication(&mut self) -> Result<()> {
        if !self.manifest.unpublished.values().any(Option::is_none) {
            return Ok(());
        }
        // Readers could acquire the old manifest until the rename completed.
        // If the writer stopped after the rename, start the grace period here.
        let now = self.clock.now_ms();
        let mut manifest = self.manifest.clone();
        manifest.stamp_unpublished_at(now);
        self.publish_manifest(manifest, None)
    }

    #[cfg(test)]
    fn inject(&mut self, point: Fault) -> Result<()> {
        if self.fault == Some(point) {
            self.fault = None;
            return Err(Error::Io(std::io::Error::other("injected fault")));
        }
        Ok(())
    }

    /// Deletes files whose unpublication grace period has elapsed and returns their
    /// paths. Unlinking first frees space for the manifest update, which removes due
    /// entries and starts the grace period for unstamped entries. A failed update
    /// leaves the due entries for the next call to clear.
    pub fn retire(&mut self) -> Result<Vec<String>> {
        crate::compact::retire_staging(&self.analytics)?;
        let now = self.clock.now_ms();
        let due: Vec<String> = self
            .manifest
            .unpublished
            .iter()
            .filter(|(_, at)| at.is_some_and(|at| at.saturating_add(RETIREMENT_DELAY_MS) <= now))
            .map(|(path, _)| path.clone())
            .collect();
        if due.is_empty() && !self.manifest.unpublished.values().any(Option::is_none) {
            return Ok(due);
        }
        if !due.is_empty() {
            sync_dir(&self.analytics)?;
        }
        let mut parents = BTreeSet::new();
        for path in &due {
            let target = match checked_file_path(&self.analytics, path, true) {
                Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => continue,
                result => result?,
            };
            if let Some(parent) = target.parent() {
                parents.insert(parent.to_path_buf());
            }
            match fs::remove_file(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        for parent in parents {
            match sync_dir(&parent) {
                Ok(()) => {}
                Err(Error::Io(error))
                    if error.kind() == ErrorKind::NotFound && !parent.exists() => {}
                Err(error) => return Err(error),
            }
        }
        let mut manifest = self.manifest.clone();
        for path in &due {
            manifest.unpublished.remove(path);
        }
        manifest.stamp_unpublished_at(now);
        self.publish_manifest(manifest, None)?;
        Ok(due)
    }
}

fn extend_source_checkpoints(current: &mut SourceCheckpoints, updates: SourceCheckpoints) {
    for (producer, sources) in updates {
        if !sources.is_empty() {
            current.entry(producer).or_default().extend(sources);
        }
    }
}

/// The current manifest of a store directory, or `None` before the first publish.
/// Readers need no lock: files are immutable and the manifest is replaced by rename.
pub fn read_manifest(root: &Path) -> Result<Option<Manifest>> {
    read_manifest_in(&root.join(ANALYTICS_DIR))
}

/// Read a manifest and its modification time from the same file descriptor.
pub fn read_manifest_with_mtime(root: &Path) -> Result<Option<(Manifest, SystemTime)>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match options.open(root.join(ANALYTICS_DIR).join(MANIFEST_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::invalid("expected a regular manifest"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let manifest = decode_manifest(&bytes)?;
    Ok(Some((manifest, metadata.modified()?)))
}

/// Require the local origin in an existing store before any writer recovery.
pub fn qualify_local_store(root: &Path, namespace: Option<&str>) -> Result<()> {
    qualify_store(root, |manifest, live| {
        let namespace =
            namespace.ok_or_else(|| Error::invalid("published state without local identity"))?;
        if manifest.origin_incarnations.contains_key(namespace)
            || manifest.checkpoints.contains_key(namespace)
            || live.keys().any(|uid| {
                uid.split_once('/')
                    .is_some_and(|(origin, _)| origin == namespace)
            })
        {
            return Ok(());
        }
        Err(Error::invalid("store is not owned by the local namespace"))
    })
    .map(drop)
}

/// Qualify a shared store against the producer identities held by its cache.
pub fn qualify_shared_store(
    root: &Path,
    identities: &BTreeMap<String, String>,
) -> Result<Option<Manifest>> {
    qualify_store(root, |manifest, live| {
        validate_shared_producers(manifest, identities)?;
        if live.keys().any(|uid| {
            uid.split_once('/')
                .is_none_or(|(namespace, _)| !manifest.origin_incarnations.contains_key(namespace))
        }) {
            return Err(Error::invalid("store contains an unbound producer"));
        }
        Ok(())
    })
}

/// Validate manifest ownership for reports that never open analytics data files.
pub fn validate_shared_producers(
    manifest: &Manifest,
    identities: &BTreeMap<String, String>,
) -> Result<()> {
    let bound = &manifest.origin_incarnations;
    if bound
        .iter()
        .any(|(namespace, incarnation)| identities.get(namespace) != Some(incarnation))
        || manifest
            .checkpoints
            .keys()
            .any(|key| !bound.contains_key(key))
        || manifest.source_checkpoints.iter().any(|(key, sources)| {
            sources.keys().any(|source| {
                if source == "t3" {
                    !manifest.t3_snapshots.contains_key(key)
                } else {
                    !bound.contains_key(key)
                }
            })
        })
    {
        return Err(Error::invalid("store contains an unbound producer"));
    }
    Ok(())
}

fn qualify_store(
    root: &Path,
    check_ownership: impl FnOnce(&Manifest, &HashMap<String, i64>) -> Result<()>,
) -> Result<Option<Manifest>> {
    let Some(manifest) = read_manifest(root)? else {
        let analytics = root.join(ANALYTICS_DIR);
        if analytics.exists() {
            for entry in fs::read_dir(analytics)? {
                let entry = entry?;
                if !matches!(
                    entry.file_name().to_str(),
                    Some(
                        RECEIVED_STATUS_FILE
                            | RECEIVED_STATUS_TMP
                            | RECEIVED_ROTATION_FILE
                            | RECEIVED_ROTATION_TMP
                    )
                ) || !entry.file_type()?.is_file()
                {
                    return Err(Error::invalid("unpublished store without a manifest"));
                }
            }
        }
        return Ok(None);
    };
    let analytics = root.join(ANALYTICS_DIR);
    let partitions = read_partitions_in(&analytics, &manifest)?;
    for file in all_files(&manifest, &partitions) {
        let path = checked_path(&analytics, &file.path)?;
        if fs::metadata(path)?.len() != file.bytes {
            return Err(Error::invalid("published file size differs from manifest"));
        }
    }
    let index = LiveIndex::read(&analytics, &manifest)?;
    check_ownership(&manifest, &index.session_live)?;
    crate::provenance::validate(
        &analytics,
        &partitions,
        &index.by_dt,
        index.session_live.len(),
    )?;
    Ok(Some(manifest))
}

pub(crate) type Indices = BTreeMap<usize, Vec<u32>>;
type LiveChanges = (
    BTreeMap<String, PartitionUpdate>,
    Vec<(String, Option<String>)>,
);

struct PartitionUpdate {
    manifest: PartitionManifest,
    entries: LivePartition,
    rows: Indices,
}

impl PartitionUpdate {
    fn add_rows(&mut self, slice: &Slice) {
        for (index, rows) in &slice.0 {
            self.rows.entry(*index).or_default().extend(rows);
        }
    }
}

#[derive(Default)]
pub(crate) struct Slice(pub(crate) Indices);

impl Slice {
    pub(crate) fn digest(&self, tables: &[TableBatch]) -> Result<String> {
        let mut hash = Sha256::new();
        let mut groups: Vec<_> = self.0.iter().collect();
        groups.sort_by_key(|(index, _)| tables[**index].table.name);
        for (index, rows) in groups {
            let item = &tables[*index];
            let converter = RowConverter::new(
                item.batch
                    .schema()
                    .fields()
                    .iter()
                    .map(|field| SortField::new(field.data_type().clone()))
                    .collect(),
            )?;
            let batch = take_record_batch(&item.batch, &UInt32Array::from(rows.clone()))?;
            let encoded = converter.convert_columns(batch.columns())?;
            let mut rows: Vec<_> = encoded.iter().collect();
            rows.sort_unstable();
            hash.update((item.table.name.len() as u64).to_le_bytes());
            hash.update(item.table.name.as_bytes());
            hash.update((rows.len() as u64).to_le_bytes());
            for row in rows {
                let bytes = row.as_ref();
                hash.update((bytes.len() as u64).to_le_bytes());
                hash.update(bytes);
            }
        }
        Ok(format!("{:x}", hash.finalize()))
    }
}

#[derive(Default)]
struct Incoming {
    events: HashMap<String, BTreeMap<String, Slice>>,
    sessions: HashMap<String, Slice>,
    starts: HashMap<String, String>,
}

impl Incoming {
    fn add(&mut self, index: usize, item: &TableBatch, touched: &HashSet<&str>) -> Result<()> {
        let uids = string_column(&item.batch, SESSION_COLUMN)?;
        let time = match item.table.partition {
            PartitionKind::EventTime(name) => Some(time_column(&item.batch, name)?),
            PartitionKind::SessionGrain(name)
                if item.table.name != crate::provenance::TABLE.name =>
            {
                Some(time_column(&item.batch, name)?)
            }
            _ => None,
        };
        for (row, uid) in uids.iter().enumerate() {
            let uid = uid.filter(|uid| touched.contains(uid)).ok_or_else(|| {
                Error::invalid(format!(
                    "{} holds a row without a touched session",
                    item.table.name
                ))
            })?;
            let dt = dt_from_ms(time.and_then(|ts| ts.is_valid(row).then(|| ts.value(row))));
            let slice = match item.table.partition {
                PartitionKind::EventTime(_) => self
                    .events
                    .entry(uid.to_owned())
                    .or_default()
                    .entry(dt)
                    .or_default(),
                PartitionKind::SessionGrain(_) => {
                    if dt != UNKNOWN_DT {
                        self.starts.insert(uid.to_owned(), dt);
                    }
                    self.sessions.entry(uid.to_owned()).or_default()
                }
                PartitionKind::None | PartitionKind::DerivedDt => {
                    unreachable!("only native partitions are routed")
                }
            };
            slice.0.entry(index).or_default().push(row as u32);
        }
        Ok(())
    }

    fn session_dt(&self, uid: &str) -> String {
        choose_session_dt(
            self.starts.get(uid).map(String::as_str),
            self.events
                .get(uid)
                .and_then(|dates| dates.keys().next().map(String::as_str)),
        )
    }
}

pub(crate) fn choose_session_dt(start: Option<&str>, earliest: Option<&str>) -> String {
    start.or(earliest).unwrap_or(UNKNOWN_DT).to_owned()
}

pub(crate) fn time_column<'a>(
    batch: &'a RecordBatch,
    name: &str,
) -> Result<&'a TimestampMillisecondArray> {
    batch
        .column_by_name(name)
        .and_then(|column| column.as_any().downcast_ref())
        .ok_or_else(|| Error::invalid(format!("column {name} is missing or not a UTC timestamp")))
}

pub(crate) fn storage_table(name: &str) -> Option<&'static Table> {
    if name == crate::provenance::TABLE.name {
        Some(&crate::provenance::TABLE)
    } else {
        table(name)
    }
}

pub(crate) fn all_files<'a>(
    manifest: &'a Manifest,
    partitions: &'a BTreeMap<String, PartitionManifest>,
) -> impl Iterator<Item = &'a FileEntry> {
    manifest
        .global_files
        .iter()
        .chain(partitions.values().flat_map(|partition| &partition.files))
}

impl<C: Clock> Store<C> {
    pub fn files_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a FileEntry> {
        self.files().filter(move |file| file.table == name)
    }

    pub fn files(&self) -> impl Iterator<Item = &FileEntry> {
        all_files(&self.manifest, &self.partitions)
    }

    pub(crate) fn partition_live(&self, dt: &str) -> &LivePartition {
        &self.index.by_dt[dt]
    }

    pub(crate) fn compaction_stage(
        &self,
        mut manifest: Manifest,
        partition: Option<PartitionManifest>,
        dropped: Vec<String>,
    ) -> Result<Staged> {
        let mut dirty = BTreeMap::new();
        let mut dropped = dropped;
        if let Some(partition) = partition {
            let dt = partition.dt.clone();
            let old = &manifest.partitions[&dt];
            let reference = write_partition(&self.analytics, &partition, old.live_map.clone())?;
            dropped.push(old.manifest_path.clone());
            manifest.partitions.insert(dt.clone(), reference);
            dirty.insert(
                dt,
                PartitionUpdate {
                    manifest: partition,
                    entries: BTreeMap::new(),
                    rows: BTreeMap::new(),
                },
            );
        }
        Ok(Staged {
            manifest,
            dirty,
            sessions: Vec::new(),
            dropped,
        })
    }
}

impl LiveIndex {
    pub(crate) fn read(analytics: &Path, manifest: &Manifest) -> Result<Self> {
        let mut index = Self::default();
        for (dt, reference) in &manifest.partitions {
            let entries = read_partition_live(analytics, manifest.generation, dt, reference)?;
            for (uid, entry) in &entries {
                if let Some(generation) = entry.session_gen {
                    if index.session_live.insert(uid.clone(), generation).is_some() {
                        return Err(Error::invalid(
                            "live session appears in multiple session partitions",
                        ));
                    }
                    index.session_dt.insert(uid.clone(), dt.clone());
                }
            }
            index.install(dt, entries);
        }
        if index
            .event_dts
            .keys()
            .any(|uid| !index.session_live.contains_key(uid))
        {
            return Err(Error::invalid("live event has no live session"));
        }
        Ok(index)
    }

    fn install(&mut self, dt: &str, delta: LivePartition) {
        let entries = self.by_dt.entry(dt.to_owned()).or_default();
        for (uid, entry) in &delta {
            if entry.event_gen.is_some() {
                self.event_dts
                    .entry(uid.clone())
                    .or_default()
                    .insert(dt.to_owned());
            } else if let Some(days) = self.event_dts.get_mut(uid) {
                days.remove(dt);
                if days.is_empty() {
                    self.event_dts.remove(uid);
                }
            }
        }
        apply_live_delta(entries, &delta);
    }
}

fn apply_live_delta(entries: &mut LivePartition, delta: &LivePartition) {
    for (uid, entry) in delta {
        if entry.event_gen.is_none() && entry.session_gen.is_none() {
            entries.remove(uid);
        } else {
            entries.insert(uid.clone(), entry.clone());
        }
    }
}

/// Return the session-grain generations named by the pinned root manifest.
pub fn read_live_map(root: &Path, manifest: &Manifest) -> Result<HashMap<String, i64>> {
    Ok(LiveIndex::read(&root.join(ANALYTICS_DIR), manifest)?.session_live)
}

pub fn read_partitions(
    root: &Path,
    manifest: &Manifest,
) -> Result<BTreeMap<String, PartitionManifest>> {
    read_partitions_in(&root.join(ANALYTICS_DIR), manifest)
}

pub(crate) fn read_partitions_in(
    analytics: &Path,
    manifest: &Manifest,
) -> Result<BTreeMap<String, PartitionManifest>> {
    manifest
        .partitions
        .iter()
        .map(|(dt, reference)| {
            let partition = read_partition(analytics, manifest.generation, dt, reference)?;
            Ok((dt.clone(), partition))
        })
        .collect()
}

fn partition_path(dt: &str, version: u64) -> String {
    format!("manifests/dt={dt}/v{version}.json")
}

fn validate_partition_ref(generation: u64, dt: &str, reference: &PartitionRef) -> Result<()> {
    if !is_valid_dt(dt)
        || reference.partition_version == 0
        || reference.manifest_path != partition_path(dt, reference.partition_version)
        || !reference
            .live_map
            .strip_prefix(&format!("live/dt={dt}/"))
            .and_then(|name| name.strip_prefix('g'))
            .and_then(|name| name.strip_suffix(".parquet"))
            .and_then(|stamp| stamp.parse::<u64>().ok())
            .is_some_and(|stamp| stamp > 0 && stamp <= generation)
    {
        return Err(Error::invalid("invalid analytics partition reference"));
    }
    Ok(())
}

pub(crate) fn read_partition(
    analytics: &Path,
    generation: u64,
    dt: &str,
    reference: &PartitionRef,
) -> Result<PartitionManifest> {
    validate_partition_ref(generation, dt, reference)?;
    let path = checked_path(analytics, &reference.manifest_path)?;
    let partition: PartitionManifest = serde_json::from_slice(&fs::read(path)?)?;
    if partition.dt != dt || partition.partition_version != reference.partition_version {
        return Err(Error::invalid(
            "analytics partition identity differs from root manifest",
        ));
    }
    validate_files(&partition.files, generation, Some(dt))?;
    Ok(partition)
}

pub(crate) fn write_partition(
    analytics: &Path,
    partition: &PartitionManifest,
    live_map: String,
) -> Result<PartitionRef> {
    let manifest_path = partition_path(&partition.dt, partition.partition_version);
    let path = analytics.join(&manifest_path);
    let dir = path.parent().expect("partition manifest has a directory");
    if partition.partition_version == 1 {
        create_durable_dir(dir)?;
    }
    let mut file = File::create(&path)?;
    file.write_all(&serde_json::to_vec(partition)?)?;
    file.sync_all()?;
    sync_dir(dir)?;
    Ok(PartitionRef {
        manifest_path,
        partition_version: partition.partition_version,
        live_map,
    })
}

pub(crate) fn task_usage_dt(file: &FileEntry) -> Option<&str> {
    file.path
        .strip_prefix("agg_task_usage/dt=")?
        .split_once('/')
        .map(|(dt, _)| dt)
}

fn validate_files(files: &[FileEntry], generation: u64, dt: Option<&str>) -> Result<()> {
    let mut seen = HashSet::new();
    let mut task_days = HashSet::new();
    for file in files {
        let Some(table) = storage_table(&file.table) else {
            return Err(Error::invalid("unknown analytics table in manifest"));
        };
        let derived_dt = if table.name == AGG_TASK_USAGE.name {
            let name = task_usage_dt(file)
                .filter(|day| *day != UNKNOWN_DT && is_valid_dt(day) && dt.is_none());
            if name.is_none_or(|day| !task_days.insert(day)) || file.level != 0 {
                return Err(Error::invalid("invalid task usage partition"));
            }
            name
        } else {
            None
        };
        let directory = dt.or(derived_dt).map_or_else(
            || format!("{}/", table.name),
            |dt| format!("{}/dt={dt}/", table.name),
        );
        let name = file.path.strip_prefix(&directory);
        if table.uses_live_map() != dt.is_some()
            || !name.is_some_and(|name| {
                name.ends_with(".parquet")
                    && !name.contains(['/', '\\'])
                    && generation_of(name) == Some(file.generation)
            })
            || !seen.insert(&file.path)
            || file.generation > generation
            || file.min_row_gen > file.max_row_gen
            || file.max_row_gen > file.generation
            || file.level > 1
            || file.dead.is_some_and(|dead| dead > file.rows)
        {
            return Err(Error::invalid(format!(
                "invalid analytics file entry {}",
                file.path
            )));
        }
    }
    Ok(())
}

pub(crate) fn checked_path(analytics: &Path, relative: &str) -> Result<PathBuf> {
    checked_file_path(analytics, relative, false)
}

// Retirement passes directory leaves to unlink so a failed removal reports the
// filesystem error. All intermediate components must still be real directories.
fn checked_file_path(analytics: &Path, relative: &str, allow_directory: bool) -> Result<PathBuf> {
    let mut path = analytics.to_owned();
    let mut components = Path::new(relative).components().peekable();
    if !fs::symlink_metadata(&path)?.is_dir() {
        return Err(Error::invalid("unsafe analytics directory"));
    }
    while let Some(component) = components.next() {
        let std::path::Component::Normal(part) = component else {
            return Err(Error::invalid("unsafe published path"));
        };
        path.push(part);
        let kind = fs::symlink_metadata(&path)?.file_type();
        let allowed = if components.peek().is_some() {
            kind.is_dir()
        } else {
            kind.is_file() || (allow_directory && kind.is_dir())
        };
        if !allowed {
            return Err(Error::invalid("unsafe published file or directory"));
        }
    }
    Ok(path)
}

pub(crate) fn read_manifest_in(analytics: &Path) -> Result<Option<Manifest>> {
    let bytes = match fs::read(analytics.join(MANIFEST_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    decode_manifest(&bytes).map(Some)
}

fn decode_manifest(bytes: &[u8]) -> Result<Manifest> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    let version = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64);
    if version != Some(u64::from(ASI_SCHEMA_VERSION)) {
        return Err(Error::invalid(format!(
            "analytics schema version {version:?} is not {ASI_SCHEMA_VERSION}; use semon analytics migrate-v9-to-v10 for a v9 store"
        )));
    }
    let manifest: Manifest = serde_json::from_value(value)?;
    validate_files(&manifest.global_files, manifest.generation, None)?;
    crate::t3_storage::validate(&manifest.global_files)?;
    for (dt, reference) in &manifest.partitions {
        validate_partition_ref(manifest.generation, dt, reference)?;
    }
    if manifest
        .files_of(AGG_TASK_USAGE.name)
        .any(|file| task_usage_dt(file).is_none_or(|dt| !manifest.partitions.contains_key(dt)))
    {
        return Err(Error::invalid("task usage has no source partition"));
    }
    if manifest
        .midday_price_dts
        .iter()
        .any(|dt| dt == UNKNOWN_DT || !is_valid_dt(dt))
        || !strictly_sorted(&manifest.midday_price_dts)
        || manifest.midday_price_boundaries.iter().any(|(dt, times)| {
            manifest.midday_price_dts.binary_search(dt).is_err()
                || times.is_empty()
                || !crate::rollups::valid_boundaries(dt, times)
        })
        || manifest
            .price_prompt_thresholds
            .as_ref()
            .is_some_and(|thresholds| !strictly_sorted(thresholds))
        || manifest.rollup_days.iter().any(|(dt, day)| {
            dt == UNKNOWN_DT
                || !manifest.partitions.contains_key(dt)
                || day.source_generation == 0
                || day.source_generation > manifest.generation
                || !strictly_sorted(&day.rollup_prompt_thresholds)
                || !crate::rollups::valid_boundaries(dt, &day.price_boundaries)
                || day
                    .latest_turn_ms
                    .is_some_and(|ts| dt_from_ms(Some(ts)) != *dt)
        })
        || manifest
            .rollup_input_generations
            .iter()
            .any(|(dt, &generation)| {
                dt == UNKNOWN_DT
                    || generation == 0
                    || manifest.partitions.get(dt).is_none_or(|partition| {
                        generation >= crate::rollups::live_generation(&partition.live_map)
                    })
            })
    {
        return Err(Error::invalid("invalid analytics rollup metadata"));
    }
    Ok(manifest)
}

fn strictly_sorted<T: Ord>(values: &[T]) -> bool {
    values.windows(2).all(|pair| pair[0] < pair[1])
}

pub(crate) fn write_level0(
    analytics: &Path,
    table: &Table,
    batch: &RecordBatch,
    path: String,
    generation: u64,
) -> Result<FileEntry> {
    let output = analytics.join(&path);
    let dir = output.parent().expect("table file has a directory");
    create_durable_dir(dir)?;
    let batch = with_generation(table, batch, generation as i64)?;
    let out = write_file(&output, &batch)?;
    sync_dir(dir)?;
    Ok(FileEntry {
        table: table.name.to_owned(),
        path,
        level: 0,
        generation,
        min_row_gen: generation,
        max_row_gen: generation,
        rows: out.rows,
        bytes: out.bytes,
        memory: out.memory,
        dead: None,
    })
}

pub(crate) fn write_live_map(path: &Path, live: &LivePartition) -> Result<()> {
    let dir = path.parent().expect("live map has a directory");
    create_durable_dir(dir)?;
    let sessions = StringArray::from_iter_values(live.keys().map(String::as_str));
    let event_gens = Int64Array::from_iter(live.values().map(|entry| entry.event_gen));
    let session_gens = Int64Array::from_iter(live.values().map(|entry| entry.session_gen));
    let digests = StringArray::from_iter(live.values().map(|entry| entry.event_digest.as_deref()));
    let batch = RecordBatch::try_new(
        Arc::new(live_map_schema()),
        vec![
            Arc::new(sessions),
            Arc::new(event_gens),
            Arc::new(session_gens),
            Arc::new(digests),
        ],
    )?;
    write_file(path, &batch)?;
    sync_dir(dir)
}

pub(crate) fn read_partition_live(
    analytics: &Path,
    generation: u64,
    dt: &str,
    reference: &PartitionRef,
) -> Result<LivePartition> {
    validate_partition_ref(generation, dt, reference)?;
    let path = checked_path(analytics, &reference.live_map)?;
    let mut live = LivePartition::new();
    for batch in read_batches(&path, None)? {
        if batch.schema().as_ref() != &live_map_schema() {
            return Err(Error::invalid("invalid analytics live partition schema"));
        }
        let sessions = string_column(&batch, SESSION_COLUMN)?;
        let event = int_column(&batch, GEN_COLUMN)?;
        let session = int_column(&batch, SESSION_GEN_COLUMN)?;
        let digest = string_column(&batch, EVENT_DIGEST_COLUMN)?;
        for row in 0..batch.num_rows() {
            let event_gen = event.is_valid(row).then(|| event.value(row));
            let session_gen = session.is_valid(row).then(|| session.value(row));
            let event_digest = digest.is_valid(row).then(|| digest.value(row).to_owned());
            let uid = sessions.value(row);
            if live
                .last_key_value()
                .is_some_and(|(last, _)| last.as_str() >= uid)
                || (event_gen.is_none() && session_gen.is_none())
                || event_gen.is_some() != event_digest.is_some()
                || [event_gen, session_gen]
                    .into_iter()
                    .flatten()
                    .any(|stamp| stamp <= 0 || stamp as u64 > generation)
                || event_digest
                    .as_ref()
                    .is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(Error::invalid("invalid analytics live partition entry"));
            }
            live.insert(
                uid.to_owned(),
                LiveEntry {
                    event_gen,
                    session_gen,
                    event_digest,
                },
            );
        }
    }
    Ok(live)
}

pub(crate) fn create_durable_dir(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return create_durable_dir(&std::env::current_dir()?.join(path));
    }
    if let Some(parent) = path.parent() {
        // Existing ancestors may come from an attempt whose parent sync failed.
        // Repeat the sync chain on retries before publishing into this directory.
        create_durable_dir(parent)?;
        fs::create_dir_all(path)?;
        sync_dir(parent)?;
    }
    Ok(())
}

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

pub(crate) fn commit_manifest(analytics: &Path, manifest: &Manifest) -> Result<()> {
    write_manifest_temporary(analytics, manifest)?;
    fs::rename(analytics.join(MANIFEST_TMP), analytics.join(MANIFEST_FILE))?;
    sync_dir(analytics)
}

fn write_manifest_temporary(analytics: &Path, manifest: &Manifest) -> Result<()> {
    let mut file = File::create(analytics.join(MANIFEST_TMP))?;
    file.write_all(&serde_json::to_vec_pretty(manifest)?)?;
    file.sync_all()?;
    Ok(())
}

/// The generation number in a file name such as `g12.parquet` or `g12-0.parquet`.
fn generation_of(name: &str) -> Option<u64> {
    let digits: String = name
        .strip_prefix('g')?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Generation numbers only grow, and the writer lock is held, so a file of a later
/// generation than the manifest's is the leftover of a publish that never committed.
pub(crate) fn discard_uncommitted(analytics: &Path, committed: &Manifest) -> Result<()> {
    match fs::remove_file(analytics.join(MANIFEST_TMP)) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let dirs = TABLES.iter().map(|table| table.name).chain([
        LIVE_DIR,
        "manifests",
        crate::provenance::TABLE.name,
    ]);
    for dir in dirs {
        let path = analytics.join(dir);
        discard_directory(&path, committed.generation, true, generation_of)?;
        if !path.exists() {
            continue;
        }
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(dt) = name.to_str().and_then(|name| name.strip_prefix("dt=")) else {
                continue;
            };
            if !is_valid_dt(dt) || !entry.file_type()?.is_dir() {
                continue;
            }
            if dir == "manifests" {
                let version = committed
                    .partitions
                    .get(dt)
                    .map_or(0, |reference| reference.partition_version);
                discard_directory(&entry.path(), version, false, |name| {
                    name.strip_prefix('v')?.strip_suffix(".json")?.parse().ok()
                })?;
            } else {
                discard_directory(&entry.path(), committed.generation, false, generation_of)?;
            }
        }
    }
    Ok(())
}

fn discard_directory(
    path: &Path,
    committed: u64,
    optional: bool,
    version: impl Fn(&str) -> Option<u64>,
) -> Result<()> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if optional && error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut removed = false;
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(&version)
            .is_some_and(|found| found > committed)
        {
            fs::remove_file(entry.path())?;
            removed = true;
        }
    }
    if removed {
        sync_dir(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{DIM_PRICE, DIM_REPO, DIM_SESSION, FACT_LABEL, FACT_STEP};
    use crate::testutil::{
        FACT_TABLES, TestClock, all_rows, live_steps, replace_column, rows_of, sample, update,
        update_all,
    };

    const S1: &str = "m1/claude/s1";
    const S2: &str = "m1/claude/s2";

    #[test]
    fn rollups_follow_dirty_fact_days_and_backfill_without_rewriting_facts() {
        use crate::schema::{AGG_ACTIVITY_DAILY, AGG_SESSION_ACTIVITY, AGG_USAGE_DAILY};

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
        let dec4 = chrono::NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let dec5 = dec4 + 86_400_000;
        store.publish(&update(&[(S1, 3)], "dec4", dec4)).unwrap();
        let work = store.take_session_publish_work().rollups;
        assert!(work.new_fragments > 0);
        assert!(work.new_fragment_time <= work.elapsed);
        assert_eq!(work.reused_fragments, 0);
        assert_eq!(work.reused_fragment_time, Duration::ZERO);
        let dec4_state = store.manifest.rollup_days["2026-12-04"].clone();
        store.publish(&update(&[(S2, 4)], "dec5", dec5)).unwrap();
        assert_eq!(store.manifest.rollup_days["2026-12-04"], dec4_state);
        let dec5_state = &store.manifest.rollup_days["2026-12-05"];
        assert_eq!(dec5_state.source_generation, 2);
        let original = store.manifest.clone();
        let usage = original.files_of(AGG_USAGE_DAILY.name).next().unwrap();
        let rows = read_batches(&store.analytics.join(&usage.path), None).unwrap();
        assert_eq!(rows.iter().map(RecordBatch::num_rows).sum::<usize>(), 7);

        store.publish_prices("new-catalog", &[]).unwrap();
        for table in [&AGG_USAGE_DAILY, &AGG_ACTIVITY_DAILY, &AGG_SESSION_ACTIVITY] {
            assert_eq!(
                store.manifest.files_of(table.name).next().unwrap(),
                original.files_of(table.name).next().unwrap(),
            );
        }
        let mut before = store.manifest.clone();
        before.rollup_days.clear();
        before.midday_price_dts.clear();
        before.price_prompt_thresholds = None;
        before.global_files.retain(|file| {
            !matches!(
                file.table.as_str(),
                "agg_usage_daily" | "agg_activity_daily" | "agg_session_activity"
            )
        });
        commit_manifest(&store.analytics, &before).unwrap();
        drop(store);

        let mut reopened = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
        assert!(!reopened.manifest.rollups_current());
        let generation = reopened.sync_rollups().unwrap();
        let work = reopened.take_session_publish_work().rollups;
        assert!(work.reused_fragments > 0);
        assert!(work.reused_fragment_time <= work.elapsed);
        assert_eq!(work.new_fragments, 0);
        assert_eq!(work.new_fragment_time, Duration::ZERO);
        assert_eq!(generation, before.generation + 1);
        assert_eq!(reopened.manifest.partitions, before.partitions);
        assert_eq!(reopened.manifest.rollup_days, original.rollup_days);
        assert_eq!(
            reopened.manifest.price_prompt_thresholds.as_deref(),
            Some(&[][..])
        );
        assert!(reopened.manifest.rollups_current());
        assert_eq!(reopened.sync_rollups().unwrap(), generation);
    }

    #[test]
    fn midday_catalog_changes_wait_for_incremental_usage_refresh() {
        use crate::schema::{AGG_ACTIVITY_DAILY, AGG_SESSION_ACTIVITY, AGG_USAGE_DAILY};

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
        let noon = 12 * 3_600_000;
        let mut first = update(&[(S1, 2)], "before", 0);
        first.tables[0].batch = replace_column(
            &first.tables[0].batch,
            "ts",
            Arc::new(TimestampMillisecondArray::from(vec![noon - 1, noon]).with_timezone("UTC")),
        );
        store.publish(&first).unwrap();
        let before = store.manifest.clone();
        let date = "1970-01-01";
        store
            .publish_prices(
                "midday",
                &[crate::input::Price {
                    price_version: "midday".into(),
                    provider: "openai".into(),
                    model: "model".into(),
                    model_alias: "model".into(),
                    is_proxy: false,
                    rate_status: "available",
                    fast_mode: "standard",
                    fast_multiplier: None,
                    source: "models_dev".into(),
                    rate_kind: crate::input::RateKind::Input,
                    tier: None,
                    speed: None,
                    service_tier: None,
                    threshold_tokens: None,
                    unit: crate::input::PriceUnit::Mtok,
                    usd_per_unit: 2.0,
                    valid_from: noon,
                    valid_to: None,
                    learned_at: 0,
                }],
            )
            .unwrap();
        let published = store.manifest();
        assert_eq!(published.midday_price_boundaries[date], vec![noon]);
        assert!(!published.rollup_pricing_safe(date, &published.rollup_days[date]));
        for table in [
            AGG_ACTIVITY_DAILY.name,
            AGG_SESSION_ACTIVITY.name,
            AGG_TASK_USAGE.name,
            AGG_USAGE_DAILY.name,
        ] {
            assert!(published.files_of(table).eq(before.files_of(table)));
        }

        store.sync_rollups().unwrap();
        let refreshed = store.manifest();
        assert_eq!(refreshed.partitions, before.partitions);
        assert!(refreshed.rollup_pricing_safe(date, &refreshed.rollup_days[date]));
        for table in [
            AGG_ACTIVITY_DAILY.name,
            AGG_SESSION_ACTIVITY.name,
            AGG_TASK_USAGE.name,
        ] {
            assert!(refreshed.files_of(table).eq(before.files_of(table)));
        }
        let file = refreshed.files_of(AGG_USAGE_DAILY.name).next().unwrap();
        let mut as_of = BTreeSet::new();
        for batch in read_batches(&store.analytics.join(&file.path), None).unwrap() {
            as_of.extend(time_column(&batch, "as_of").unwrap().iter().flatten());
        }
        assert_eq!(as_of, BTreeSet::from([0, noon]));
    }

    #[test]
    fn task_usage_rewrites_only_dirty_days_and_backfills_a_v10_store() {
        const DAY: i64 = 86_400_000;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
        let mut first = update(&[(S1, 2)], "first", 0);
        first.tables[0].batch = replace_column(
            &first.tables[0].batch,
            "ts",
            Arc::new(TimestampMillisecondArray::from(vec![0, DAY]).with_timezone("UTC")),
        );
        first.tables[1].batch = replace_column(
            &first.tables[1].batch,
            "started_at",
            Arc::new(TimestampMillisecondArray::from(vec![-DAY]).with_timezone("UTC")),
        );
        store.publish(&first).unwrap();
        let days = |manifest: &Manifest| -> BTreeMap<String, FileEntry> {
            manifest
                .files_of(AGG_TASK_USAGE.name)
                .map(|file| (task_usage_dt(file).unwrap().to_owned(), file.clone()))
                .collect()
        };
        let initial = days(store.manifest());
        store.publish(&update(&[(S2, 1)], "second", 0)).unwrap();
        let after_facts = days(store.manifest());
        assert_ne!(initial["1970-01-01"], after_facts["1970-01-01"]);
        assert_eq!(initial["1970-01-02"], after_facts["1970-01-02"]);

        // Relabel events on days other than the session's home partition.
        let later_facts = store.manifest.partitions["1970-01-02"].clone();
        first.tables[1].batch = replace_column(
            &first.tables[1].batch,
            "native_session_id",
            Arc::new(StringArray::from(vec!["new-native-id"])),
        );
        store.publish(&first).unwrap();
        assert_eq!(store.manifest.partitions["1970-01-02"], later_facts);
        let linked = days(store.manifest());
        assert_ne!(linked["1970-01-02"], after_facts["1970-01-02"]);
        let path = store.analytics.join(&linked["1970-01-02"].path);
        let batch = &read_batches(&path, None).unwrap()[0];
        assert_eq!(
            string_column(batch, "native_session_id").unwrap().value(0),
            "new-native-id"
        );

        store.publish_prices("new-catalog", &[]).unwrap();
        assert_eq!(days(store.manifest()), linked);

        // Remove the projection from the manifest to simulate a v10 snapshot
        // published before this table was introduced.
        let mut before = store.manifest.clone();
        before
            .global_files
            .retain(|file| file.table != AGG_TASK_USAGE.name);
        commit_manifest(&store.analytics, &before).unwrap();
        drop(store);
        let mut store = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
        assert!(store.manifest().rollups_current());
        assert!(!store.manifest().task_usage_current());
        let generation = store.sync_rollups().unwrap();
        assert_eq!(generation, before.generation + 1);
        assert!(store.manifest().task_usage_current());
        assert_eq!(store.manifest.partitions, before.partitions);
        assert_eq!(store.manifest.rollup_days, before.rollup_days);
        let after: Vec<_> = store
            .manifest
            .global_files
            .iter()
            .filter(|file| file.table != AGG_TASK_USAGE.name)
            .cloned()
            .collect();
        assert_eq!(after, before.global_files);
        assert_eq!(store.sync_rollups().unwrap(), generation);
    }

    #[test]
    fn custody_replacement_refreshes_only_usage_and_respects_evidence() {
        use crate::historical_prices::PriceOverrideRow;
        use crate::schema::{AGG_ACTIVITY_DAILY, AGG_USAGE_DAILY};
        use arrow::array::{BooleanArray, Float64Array};

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
        let mut first = update(&[(S1, 1)], "first", 1);
        first.tables[0].batch = replace_column(
            &first.tables[0].batch,
            "cache_unknown",
            Arc::new(BooleanArray::from(vec![false])),
        );
        let mut second = update(&[(S2, 1)], "second", 86_400_001);
        second.tables[0].batch = replace_column(
            &second.tables[0].batch,
            "cache_unknown",
            Arc::new(BooleanArray::from(vec![false])),
        );
        let price = |update: &Update, usd| {
            let batch = &update.tables[0].batch;
            PriceOverrideRow {
                step_uid: string_column(batch, "step_uid").unwrap().value(0).into(),
                evidence_sha256: string_column(batch, "evidence_sha256")
                    .unwrap()
                    .value(0)
                    .into(),
                usd_est: usd,
                input_usd: None,
                cache_read_usd: None,
                cache_write_usd: None,
                output_usd: None,
                override_version: "custody".into(),
                override_source: "custody_v5".into(),
            }
        };
        store.publish(&first).unwrap();
        store.publish(&second).unwrap();
        let original = store.manifest.clone();
        let task_generation = |manifest: &Manifest, day: &str| {
            manifest
                .files_of(AGG_TASK_USAGE.name)
                .find(|file| task_usage_dt(file) == Some(day))
                .unwrap()
                .generation
        };
        store
            .publish_price_overrides(&[price(&first, 1.0)])
            .unwrap();
        assert_eq!(
            task_generation(store.manifest(), "1970-01-01"),
            store.manifest.generation
        );
        assert_eq!(
            task_generation(store.manifest(), "1970-01-02"),
            task_generation(&original, "1970-01-02"),
        );
        store
            .publish_price_overrides(&[price(&second, 2.0)])
            .unwrap();
        assert_eq!(store.manifest.partitions, original.partitions);
        assert_eq!(
            store
                .manifest
                .files_of(AGG_ACTIVITY_DAILY.name)
                .next()
                .unwrap(),
            original.files_of(AGG_ACTIVITY_DAILY.name).next().unwrap(),
        );
        let file = store
            .manifest
            .files_of(AGG_USAGE_DAILY.name)
            .next()
            .unwrap();
        let batches = read_batches(&store.analytics.join(&file.path), None).unwrap();
        let costs: BTreeMap<_, _> = batches
            .iter()
            .flat_map(|batch| {
                let days = string_column(batch, "dt").unwrap();
                let usd = batch
                    .column_by_name("override_usd")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .unwrap();
                days.iter().flatten().zip(usd.iter())
            })
            .collect();
        assert_eq!(
            costs,
            BTreeMap::from([("1970-01-01", None), ("1970-01-02", Some(2.0))])
        );
        for file in store.manifest.files_of(AGG_TASK_USAGE.name) {
            let batch = &read_batches(&store.analytics.join(&file.path), None).unwrap()[0];
            let custody = batch
                .column_by_name("override_usd")
                .unwrap()
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            let expected = (task_usage_dt(file) == Some("1970-01-02")).then_some(2.0);
            assert_eq!(custody.iter().collect::<Vec<_>>(), [expected]);
        }
    }

    #[test]
    fn manifest_without_source_checkpoints_loads() {
        let dir = tempfile::tempdir().unwrap();
        let analytics = dir.path().join(ANALYTICS_DIR);
        fs::create_dir(&analytics).unwrap();
        let manifest = serde_json::to_value(Manifest::empty()).unwrap();
        assert_eq!(manifest["schema_version"], 10);
        assert!(manifest.get("source_checkpoints").is_none());
        fs::write(analytics.join(MANIFEST_FILE), manifest.to_string()).unwrap();
        let (loaded, _) = read_manifest_with_mtime(dir.path()).unwrap().unwrap();
        assert!(loaded.source_checkpoints.is_empty());
    }

    #[test]
    fn source_observation_keeps_event_and_ingest_high_watermarks() {
        let mut source = SourceCheckpoint {
            state: SourceState::Error,
            ..SourceCheckpoint::default()
        };
        source.observe(Some(200), 300, 1);
        source.observe(Some(100), 250, 0);
        source.observe(None, 400, 0);
        assert_eq!(
            source,
            SourceCheckpoint {
                last_event_at_ms: Some(200),
                last_ingested_at_ms: Some(400),
                pending_backlog: 0,
                state: SourceState::Healthy,
            }
        );
    }

    #[test]
    fn writer_lock_wait_can_be_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let _held = WriterLock::acquire(dir.path()).unwrap();
        let checks = std::cell::Cell::new(0);
        let result =
            WriterLock::acquire_with_wait_until(dir.path(), Duration::from_secs(30), || {
                checks.set(checks.get() + 1);
                checks.get() > 1
            });
        assert!(
            matches!(result, Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
    }

    fn open(dir: &Path, clock: &Arc<TestClock>) -> Store<Arc<TestClock>> {
        Store::open_with_clock(dir, clock.clone()).unwrap()
    }

    fn g2_bytes(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        for table in ["fact_step", "dim_session", "live"] {
            let path = dir.join(format!("analytics/{table}/dt=1970-01-01/g2.parquet"));
            files.push((table.to_owned(), fs::read(path).unwrap()));
        }
        for table in [
            "agg_usage_daily",
            "agg_activity_daily",
            "agg_session_activity",
        ] {
            let path = dir.join(format!("analytics/{table}/g2.parquet"));
            files.push((table.to_owned(), fs::read(path).unwrap()));
        }
        files
    }

    #[test]
    fn local_qualification_requires_a_published_origin() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        store.bind_origin("bound", "producer").unwrap();
        let mut update = update(&[(S1, 1)], "a", 0);
        update
            .checkpoints
            .insert("checkpointed".into(), "cursor".into());
        store.publish(&update).unwrap();

        for namespace in ["bound", "checkpointed", "m1"] {
            qualify_local_store(dir.path(), Some(namespace)).unwrap();
        }
        let error = qualify_local_store(dir.path(), Some("other")).unwrap_err();
        assert!(
            matches!(error, Error::Invalid(message) if message == "store is not owned by the local namespace")
        );
    }

    #[test]
    fn machine_identity_requires_a_valid_stable_identifier() {
        let namespace = format!("origin-{}", "a".repeat(64));
        let host_id = format!("host-id:{}", "b".repeat(64));
        let namespace_only = MachineIdentity::new(Some(&namespace), None).unwrap();
        let host_only = MachineIdentity::new(None, Some(&host_id)).unwrap();
        assert!(!namespace_only.matches(&host_only));
        for invalid in [
            None,
            Some(""),
            Some("host-id:bad"),
            Some(namespace.as_str()),
        ] {
            assert!(MachineIdentity::new(None, invalid).is_none());
            let identity = MachineIdentity::new(Some(&namespace), invalid).unwrap();
            assert!(namespace_only.matches(&identity));
            assert!(!host_only.matches(&identity));
        }
        let both = MachineIdentity::new(Some(&namespace), Some(&host_id)).unwrap();
        assert!(namespace_only.matches(&both));
        assert!(host_only.matches(&both));
    }

    #[test]
    fn published_identity_rejects_reenrollment_and_sender_namespace_changes() {
        let namespace = format!("origin-{}", "a".repeat(64));
        let sender_namespace = format!("origin-{}", "b".repeat(64));
        let identity = MachineIdentity::new(Some(&sender_namespace), None)
            .unwrap()
            .received("machine-aaaaaaaaaaaaaaaa".into());
        let mut manifest = Manifest::empty();
        manifest
            .origin_identities
            .insert(namespace, identity.clone());
        let reenrolled = OriginIdentity {
            enrollment_id: Some("machine-bbbbbbbbbbbbbbbb".into()),
            ..identity.clone()
        };
        let error = manifest
            .check_origin_identity(None, &reenrolled)
            .unwrap_err();
        assert!(error.to_string().contains("represent the same machine"));
        let changed = OriginIdentity {
            analytics_namespace: Some(format!("origin-{}", "c".repeat(64))),
            ..identity
        };
        let error = manifest.check_origin_identity(None, &changed).unwrap_err();
        assert!(error.to_string().contains("identity changed"));
    }

    #[test]
    fn published_origin_identity_can_be_enriched_but_cannot_change() {
        let namespace = format!("origin-{}", "1".repeat(64));
        let sender_namespace = format!("origin-{}", "2".repeat(64));
        let identity = OriginIdentity {
            enrollment_id: Some("machine-aaaaaaaaaaaaaaaa".to_owned()),
            analytics_namespace: None,
            host_id: Some(format!("host-id:{}", "a".repeat(64))),
        };
        let mut manifest = Manifest::empty();
        manifest
            .origin_identities
            .insert(namespace.clone(), identity.clone());
        for key in [None, Some(namespace.as_str())] {
            assert!(manifest.check_origin_identity(key, &identity).is_ok());
            for host_id in [None, Some(format!("host-id:{}", "b".repeat(64)))] {
                let changed = OriginIdentity {
                    host_id,
                    ..identity.clone()
                };
                let error = manifest
                    .check_origin_identity(key, &changed)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("identity changed"), "{error}");
                assert!(error.contains("machine-aaaaaaaaaaaaaaaa"), "{error}");
                assert!(error.contains(&namespace), "{error}");
            }
        }

        let enriched = OriginIdentity {
            analytics_namespace: Some(sender_namespace),
            ..identity.clone()
        };
        assert!(manifest.check_origin_identity(None, &enriched).is_ok());
        manifest
            .origin_identities
            .insert(namespace.clone(), enriched.clone());
        for changed in [
            identity,
            OriginIdentity {
                analytics_namespace: Some(format!("origin-{}", "3".repeat(64))),
                ..enriched.clone()
            },
            OriginIdentity {
                host_id: None,
                ..enriched.clone()
            },
            OriginIdentity {
                enrollment_id: None,
                host_id: None,
                ..enriched
            },
        ] {
            let error = manifest
                .check_origin_identity(Some(&namespace), &changed)
                .unwrap_err()
                .to_string();
            assert!(error.contains("identity changed"), "{error}");
        }
    }

    #[test]
    fn rejects_invalid_enum_before_writing_generation() {
        for (table, column, invalid) in [
            (&FACT_STEP, "usage_owner", "Exclusive"),
            (&DIM_PRICE, "unit", "token"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = open(dir.path(), &TestClock::new(0));
            let batch = sample(table, &[(S1, 1)], "a", 0);
            let batch = replace_column(&batch, column, Arc::new(StringArray::from(vec![invalid])));
            let update = Update {
                tables: vec![TableBatch { table, batch }],
                touched_sessions: vec![S1.to_owned()],
                ..Update::default()
            };
            assert!(store.publish(&update).is_err());
            assert_eq!(store.manifest().generation, 0);
            assert!(!store.analytics_dir().join(table.name).exists());
        }
    }

    #[test]
    fn publish_writes_files_live_map_and_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        assert_eq!(
            store.publish(&update(&[(S1, 2), (S2, 1)], "a", 0)).unwrap(),
            1
        );

        let manifest = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(&manifest, store.manifest());
        assert_eq!(manifest.generation, 1);
        assert_eq!(
            manifest.partitions["1970-01-01"].live_map,
            "live/dt=1970-01-01/g1.parquet"
        );
        let step = store.files_of("fact_step").next().unwrap();
        assert_eq!(step.path, "fact_step/dt=1970-01-01/g1.parquet");
        assert_eq!((step.level, step.rows), (0, 3));
        assert_eq!((step.min_row_gen, step.max_row_gen), (1, 1));
        let on_disk = fs::metadata(dir.path().join("analytics").join(&step.path)).unwrap();
        assert_eq!(step.bytes, on_disk.len());
        assert!(
            dir.path()
                .join("analytics/dim_session/dt=1970-01-01/g1.parquet")
                .is_file()
        );

        let live = read_live_map(dir.path(), &manifest).unwrap();
        assert_eq!(
            live,
            HashMap::from([(S1.to_owned(), 1), (S2.to_owned(), 1)])
        );
    }

    const DAY: i64 = 86_400_000;

    fn set_times(update: &mut Update, table: &str, column: &str, times: Vec<Option<i64>>) {
        let item = update
            .tables
            .iter_mut()
            .find(|item| item.table.name == table)
            .unwrap();
        item.batch = replace_column(
            &item.batch,
            column,
            Arc::new(TimestampMillisecondArray::from(times).with_timezone("UTC")),
        );
    }

    #[test]
    fn a_late_multiday_update_rewrites_only_changed_events_and_session_grain() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(10 * DAY));
        let mut original = update(&[(S1, 3)], "stable", 0);
        set_times(
            &mut original,
            "fact_step",
            "ts",
            vec![Some(0), Some(DAY), Some(3 * DAY)],
        );
        store.publish(&original).unwrap();
        let untouched = store.manifest().partitions["1970-01-02"].clone();
        let home_steps = store
            .files_of("fact_step")
            .find(|file| file.path.contains("dt=1970-01-01"))
            .unwrap()
            .clone();
        let mut late = original.clone();
        set_times(
            &mut late,
            "fact_step",
            "ts",
            vec![Some(0), Some(DAY), Some(2 * DAY)],
        );
        store.publish(&late).unwrap();

        assert_eq!(store.manifest().partitions["1970-01-02"], untouched);
        assert_eq!(store.partition_live("1970-01-01")[S1].event_gen, Some(1));
        assert_eq!(store.partition_live("1970-01-01")[S1].session_gen, Some(2));
        assert_eq!(store.partition_live("1970-01-03")[S1].event_gen, Some(2));
        assert!(store.partition_live("1970-01-04").is_empty());
        assert_eq!(
            store
                .files_of("fact_step")
                .filter(|file| file.path.contains("dt=1970-01-01"))
                .collect::<Vec<_>>(),
            vec![&home_steps],
        );
        assert_eq!(store.files_of("dim_session").count(), 2);
        assert_eq!(live_steps(&store).len(), 3);

        drop(store);
        let mut store = open(dir.path(), &TestClock::new(10 * DAY));
        store
            .publish(&Update {
                removed_sessions: vec![S1.into()],
                ..Update::default()
            })
            .unwrap();
        assert!(store.live_map().is_empty());
        assert!(live_steps(&store).is_empty());
        assert!(store.index.by_dt.values().all(BTreeMap::is_empty));
    }

    #[test]
    fn session_and_events_move_from_unknown_when_dates_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        let mut change = update(&[(S1, 1)], "stable", 0);
        set_times(&mut change, "fact_step", "ts", vec![None]);
        set_times(&mut change, "dim_session", "started_at", vec![None]);
        store.publish(&change).unwrap();
        assert_eq!(store.index.session_dt[S1], UNKNOWN_DT);
        assert_eq!(store.partition_live(UNKNOWN_DT)[S1].event_gen, Some(1));

        set_times(&mut change, "fact_step", "ts", vec![Some(2 * DAY)]);
        set_times(&mut change, "dim_session", "started_at", vec![Some(DAY)]);
        store.publish(&change).unwrap();
        assert!(store.partition_live(UNKNOWN_DT).is_empty());
        assert_eq!(store.index.session_dt[S1], "1970-01-02");
        assert_eq!(store.partition_live("1970-01-02")[S1].session_gen, Some(2));
        assert_eq!(store.partition_live("1970-01-03")[S1].event_gen, Some(2));
        assert_eq!(live_steps(&store).len(), 1);
        assert_eq!(
            crate::provenance::read(dir.path(), store.manifest()).unwrap()[S1].0,
            2
        );
    }

    #[test]
    fn a_later_generation_supersedes_and_removes_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        store
            .publish(&update(&[(S1, 2), (S2, 2)], "old", 0))
            .unwrap();
        let mut next = update(&[(S1, 3)], "new", 0);
        next.removed_sessions.push(S2.to_owned());
        next.checkpoints
            .insert("m1".to_owned(), "inc1:7".to_owned());
        store.publish(&next).unwrap();

        let live = live_steps(&store);
        assert_eq!(live.len(), 3);
        assert!(live.iter().all(|(session, generation, step)| {
            session == S1 && *generation == 2 && step.ends_with(":new")
        }));
        assert_eq!(store.manifest().checkpoints["m1"], "inc1:7");
        assert_eq!(store.live_map().len(), 1);
    }

    #[test]
    fn unpublished_files_are_stamped_once() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1_000);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();
        assert!(store.manifest().unpublished.is_empty());
        clock.advance(5);
        store.publish(&update(&[(S1, 1)], "b", 0)).unwrap();
        // Generation 1's live map is dropped; its fact files stay named (level 0).
        assert_eq!(
            store.manifest().unpublished,
            BTreeMap::from([
                ("agg_activity_daily/g1.parquet".to_owned(), Some(1_005)),
                ("agg_session_activity/g1.parquet".to_owned(), Some(1_005)),
                (
                    "agg_task_usage/dt=1970-01-01/g1.parquet".to_owned(),
                    Some(1_005)
                ),
                ("agg_usage_daily/g1.parquet".to_owned(), Some(1_005)),
                ("live/dt=1970-01-01/g1.parquet".to_owned(), Some(1_005)),
                ("manifests/dt=1970-01-01/v1.json".to_owned(), Some(1_005)),
            ])
        );
    }

    #[test]
    fn unpublication_is_stamped_when_the_generation_is_published_not_staged() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1_000);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();

        let staged = store.stage(&update(&[(S1, 1)], "b", 0)).unwrap();
        clock.advance(7_000);
        store.install(staged).unwrap();
        assert_eq!(
            store.manifest().unpublished,
            BTreeMap::from([
                ("agg_activity_daily/g1.parquet".to_owned(), Some(8_000)),
                ("agg_session_activity/g1.parquet".to_owned(), Some(8_000)),
                (
                    "agg_task_usage/dt=1970-01-01/g1.parquet".to_owned(),
                    Some(8_000)
                ),
                ("agg_usage_daily/g1.parquet".to_owned(), Some(8_000)),
                ("live/dt=1970-01-01/g1.parquet".to_owned(), Some(8_000)),
                ("manifests/dt=1970-01-01/v1.json".to_owned(), Some(8_000)),
            ])
        );
    }

    #[test]
    fn a_crash_before_the_manifest_rename_leaves_the_old_generation() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 2)], "old", 0)).unwrap();
        let before = live_steps(&store);

        // Everything of generation 2 is on disk, but the manifest is not renamed.
        let staged = store.stage(&update(&[(S1, 5)], "new", 0)).unwrap();
        assert_eq!(staged.manifest.generation, 2);
        assert!(
            dir.path()
                .join("analytics/fact_step/dt=1970-01-01/g2.parquet")
                .is_file()
        );
        assert!(
            dir.path()
                .join("analytics/live/dt=1970-01-01/g2.parquet")
                .is_file()
        );
        let task_projection = dir
            .path()
            .join("analytics/agg_task_usage/dt=1970-01-01/g2.parquet");
        assert!(task_projection.is_file());
        assert_eq!(read_manifest(dir.path()).unwrap().unwrap().generation, 1);
        drop(staged);
        drop(store);

        let mut store = open(dir.path(), &clock);
        assert_eq!(store.manifest().generation, 1);
        assert_eq!(live_steps(&store), before);
        assert!(!task_projection.exists());
        assert!(
            !dir.path()
                .join("analytics/fact_step/dt=1970-01-01/g2.parquet")
                .exists()
        );
        assert!(
            !dir.path()
                .join("analytics/live/dt=1970-01-01/g2.parquet")
                .exists()
        );
        assert_eq!(store.publish(&update(&[(S1, 1)], "again", 0)).unwrap(), 2);
    }

    #[test]
    fn a_failure_before_the_rename_keeps_the_old_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        store.publish(&update(&[(S1, 2)], "old", 0)).unwrap();
        let before = live_steps(&store);

        store.fault = Some(Fault::BeforeRename);
        assert!(matches!(
            store.publish(&update(&[(S1, 5)], "new", 0)),
            Err(Error::Io(_))
        ));
        assert_eq!(store.manifest().generation, 1);
        assert_eq!(read_manifest(dir.path()).unwrap().unwrap().generation, 1);
        assert_eq!(live_steps(&store), before);
        assert_eq!(store.publish(&update(&[(S1, 1)], "again", 0)).unwrap(), 2);
    }

    #[test]
    fn a_failure_after_the_rename_still_publishes_and_the_number_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 2)], "one", 0)).unwrap();

        // The directory fsync after the rename fails: the error is reported, but
        // generation 2 is visible to readers and to this writer.
        store.fault = Some(Fault::AfterRename);
        assert!(matches!(
            store.publish(&update(&[(S1, 3)], "two", 0)),
            Err(Error::Io(_))
        ));
        assert_eq!(store.manifest().generation, 2);
        let visible = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(&visible, store.manifest());
        let reader_rows = rows_of(
            &dir.path().join("analytics"),
            &visible,
            &read_live_map(dir.path(), &visible).unwrap(),
            &FACT_STEP,
        )
        .unwrap();
        let reader_files = g2_bytes(dir.path());

        // Continuing: the next publish takes generation 3 and leaves generation 2 alone.
        assert_eq!(store.publish(&update(&[(S1, 4)], "three", 0)).unwrap(), 3);
        assert_eq!(g2_bytes(dir.path()), reader_files);
        assert_eq!(
            rows_of(
                &dir.path().join("analytics"),
                &visible,
                &read_live_map(dir.path(), &visible).unwrap(),
                &FACT_STEP,
            )
            .unwrap(),
            reader_rows
        );
        drop(store);

        // Reopening after such a failure behaves the same.
        let mut store = open(dir.path(), &clock);
        assert_eq!(store.manifest().generation, 3);
        assert_eq!(store.publish(&update(&[(S1, 1)], "four", 0)).unwrap(), 4);
        assert_eq!(g2_bytes(dir.path()), reader_files);
    }

    #[test]
    fn a_failed_publication_followed_by_a_reopen_keeps_the_visible_generation() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 2)], "one", 0)).unwrap();
        store.fault = Some(Fault::AfterRename);
        assert!(store.publish(&update(&[(S1, 3)], "two", 0)).is_err());
        let reader_files = g2_bytes(dir.path());
        drop(store);

        let mut store = open(dir.path(), &clock);
        assert_eq!(store.manifest().generation, 2);
        assert_eq!(g2_bytes(dir.path()), reader_files);
        assert_eq!(store.publish(&update(&[(S1, 1)], "three", 0)).unwrap(), 3);
    }

    #[test]
    fn reload_manifest_adopts_the_published_checkpoint_before_retry() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        let mut update = update(&[(S1, 1)], "published", 0);
        update
            .checkpoints
            .insert("machine".into(), "incarnation:7".into());
        store.publish(&update).unwrap();
        let expected = read_manifest(dir.path()).unwrap().unwrap();

        // Model the stale in-memory view a caller must repair after an error
        // reported after manifest rename; the durable manifest remains source
        // of truth for the next publication's checkpoint.
        store.manifest = Manifest::empty();
        store.index = LiveIndex::default();
        store.reload_manifest().unwrap();

        assert_eq!(store.manifest(), &expected);
        assert_eq!(
            store.live_map(),
            &read_live_map(dir.path(), &expected).unwrap()
        );

        std::fs::remove_file(dir.path().join("analytics/manifest.json")).unwrap();
        let before_manifest = store.manifest().clone();
        let before_live = store.live_map().clone();
        assert!(matches!(store.reload_manifest(), Err(Error::Invalid(_))));
        assert_eq!(store.manifest(), &before_manifest);
        assert_eq!(store.live_map(), &before_live);
    }

    #[test]
    fn retirement_waits_ten_minutes_after_unpublication() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1_000_000);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();
        store.publish(&update(&[(S1, 1)], "b", 0)).unwrap();
        let old_live = dir.path().join("analytics/live/dt=1970-01-01/g1.parquet");
        let current_live = dir.path().join("analytics/live/dt=1970-01-01/g2.parquet");

        clock.advance(RETIREMENT_DELAY_MS - 1);
        assert!(store.retire().unwrap().is_empty());
        assert!(old_live.is_file());

        clock.advance(1);
        assert_eq!(
            store.retire().unwrap(),
            vec![
                "agg_activity_daily/g1.parquet",
                "agg_session_activity/g1.parquet",
                "agg_task_usage/dt=1970-01-01/g1.parquet",
                "agg_usage_daily/g1.parquet",
                "live/dt=1970-01-01/g1.parquet",
                "manifests/dt=1970-01-01/v1.json"
            ]
        );
        assert!(!old_live.exists());
        assert!(current_live.is_file());
        assert!(store.manifest().unpublished.is_empty());
        assert_eq!(
            read_manifest(dir.path()).unwrap().as_ref(),
            Some(store.manifest())
        );
        assert!(store.retire().unwrap().is_empty());
    }

    #[test]
    fn retirement_grace_starts_after_the_manifest_rename() {
        struct RenameClock {
            root: PathBuf,
            base: Arc<TestClock>,
        }

        impl Clock for RenameClock {
            fn now_ms(&self) -> i64 {
                // Simulate a 30-second write of generation 2. The earlier time
                // is observable for as long as readers can open generation 1.
                let generation = read_manifest(&self.root).unwrap().unwrap().generation;
                self.base.now_ms() + if generation >= 2 { 30_000 } else { 0 }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1_000_000);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();
        drop(store);

        let rename_clock = RenameClock {
            root: dir.path().to_owned(),
            base: Arc::clone(&clock),
        };
        let mut store = Store::open_with_clock(dir.path(), rename_clock).unwrap();
        store.publish(&update(&[(S1, 1)], "b", 0)).unwrap();
        let retired = "live/dt=1970-01-01/g1.parquet";
        let manifest = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(manifest.unpublished[retired], Some(1_030_000));

        clock.advance(RETIREMENT_DELAY_MS - 1);
        assert!(store.retire().unwrap().is_empty());
        assert!(store.analytics_dir().join(retired).is_file());
        clock.advance(1);
        assert_eq!(
            store.retire().unwrap(),
            vec![
                "agg_activity_daily/g1.parquet",
                "agg_session_activity/g1.parquet",
                "agg_task_usage/dt=1970-01-01/g1.parquet",
                "agg_usage_daily/g1.parquet",
                retired,
                "manifests/dt=1970-01-01/v1.json"
            ]
        );
    }

    #[test]
    fn retirement_recovers_an_unstamped_file_after_a_failed_publication() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();
        store.fault = Some(Fault::AfterRename);
        assert!(store.publish(&update(&[(S1, 1)], "b", 0)).is_err());
        drop(store);

        clock.advance(RETIREMENT_DELAY_MS);
        let mut store = open(dir.path(), &clock);
        let retired = "live/dt=1970-01-01/g1.parquet";
        assert!(store.retire().unwrap().is_empty());
        assert!(store.analytics_dir().join(retired).is_file());
        let manifest = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(manifest.unpublished[retired], Some(RETIREMENT_DELAY_MS));

        clock.advance(RETIREMENT_DELAY_MS);
        assert_eq!(
            store.retire().unwrap(),
            vec![
                "agg_activity_daily/g1.parquet",
                "agg_session_activity/g1.parquet",
                "agg_task_usage/dt=1970-01-01/g1.parquet",
                "agg_usage_daily/g1.parquet",
                retired,
                "manifests/dt=1970-01-01/v1.json"
            ]
        );
    }

    #[test]
    fn retirement_unlinks_due_files_before_stamping_pending_entries() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();
        store.publish(&update(&[(S1, 1)], "b", 0)).unwrap();
        clock.advance(RETIREMENT_DELAY_MS);
        store.fault = Some(Fault::AfterRename);
        assert!(store.publish(&update(&[(S1, 1)], "c", 0)).is_err());
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(store.analytics_dir().join(MANIFEST_FILE)).unwrap())
                .unwrap();
        assert_eq!(
            json["unpublished"],
            serde_json::json!({
                "agg_activity_daily/g1.parquet": 0, "agg_activity_daily/g2.parquet": null,
                "agg_session_activity/g1.parquet": 0, "agg_session_activity/g2.parquet": null,
                "agg_task_usage/dt=1970-01-01/g1.parquet": 0, "agg_task_usage/dt=1970-01-01/g2.parquet": null,
                "agg_usage_daily/g1.parquet": 0, "agg_usage_daily/g2.parquet": null,
                "live/dt=1970-01-01/g1.parquet": 0, "live/dt=1970-01-01/g2.parquet": null,
                "manifests/dt=1970-01-01/v1.json": 0, "manifests/dt=1970-01-01/v2.json": null
            })
        );
        drop(store);

        let due = "live/dt=1970-01-01/g1.parquet";
        let pending = "live/dt=1970-01-01/g2.parquet";
        let mut store = open(dir.path(), &clock);
        let before = store.manifest().clone();
        assert_eq!(before.unpublished[due], Some(0));
        assert_eq!(before.unpublished[pending], None);
        assert!(store.analytics_dir().join(due).is_file());

        store.fault = Some(Fault::BeforeRename);
        assert!(store.retire().is_err());
        assert!(!store.analytics_dir().join(due).exists());
        assert!(store.analytics_dir().join(pending).is_file());
        assert_eq!(read_manifest(dir.path()).unwrap(), Some(before));

        assert_eq!(
            store.retire().unwrap(),
            vec![
                "agg_activity_daily/g1.parquet",
                "agg_session_activity/g1.parquet",
                "agg_task_usage/dt=1970-01-01/g1.parquet",
                "agg_usage_daily/g1.parquet",
                due,
                "manifests/dt=1970-01-01/v1.json"
            ]
        );
        let manifest = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(
            manifest.unpublished,
            BTreeMap::from([
                (
                    "agg_activity_daily/g2.parquet".to_owned(),
                    Some(RETIREMENT_DELAY_MS)
                ),
                (
                    "agg_session_activity/g2.parquet".to_owned(),
                    Some(RETIREMENT_DELAY_MS)
                ),
                (
                    "agg_task_usage/dt=1970-01-01/g2.parquet".to_owned(),
                    Some(RETIREMENT_DELAY_MS)
                ),
                (
                    "agg_usage_daily/g2.parquet".to_owned(),
                    Some(RETIREMENT_DELAY_MS)
                ),
                (pending.to_owned(), Some(RETIREMENT_DELAY_MS)),
                (
                    "manifests/dt=1970-01-01/v2.json".to_owned(),
                    Some(RETIREMENT_DELAY_MS)
                )
            ])
        );
        assert!(store.analytics_dir().join(pending).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn retirement_refuses_symlinked_leaves_and_directories() {
        use std::os::unix::fs::symlink;

        for leaf in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let clock = TestClock::new(0);
            let mut store = open(dir.path(), &clock);
            store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();
            store.publish(&update(&[(S1, 1)], "b", 0)).unwrap();
            clock.advance(RETIREMENT_DELAY_MS);
            let due = store.analytics_dir().join("live/dt=1970-01-01/g1.parquet");
            let at = if leaf {
                due.as_path()
            } else {
                due.parent().unwrap()
            };
            let outside = dir.path().join("outside-analytics");
            fs::rename(at, &outside).unwrap();
            symlink(&outside, at).unwrap();

            let before = fs::read(&due).unwrap();
            assert!(matches!(store.retire(), Err(Error::Invalid(_))));
            assert!(fs::symlink_metadata(at).unwrap().is_symlink());
            assert_eq!(fs::read(&due).unwrap(), before);
        }
    }

    #[test]
    fn an_older_snapshot_stays_readable_until_its_files_are_retired() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        store.publish(&update_all(&[(S1, 2)], "old", 0)).unwrap();
        let snapshot = read_manifest(dir.path()).unwrap().unwrap();
        let analytics = dir.path().join("analytics");
        let live = read_live_map(dir.path(), &snapshot).unwrap();
        let before = rows_of(&analytics, &snapshot, &live, &FACT_STEP).unwrap();

        store.publish(&update_all(&[(S1, 3)], "new", 0)).unwrap();
        assert_eq!(
            rows_of(&analytics, &snapshot, &live, &FACT_STEP).unwrap(),
            before
        );

        clock.advance(RETIREMENT_DELAY_MS - 1);
        store.retire().unwrap();
        assert_eq!(
            rows_of(&analytics, &snapshot, &live, &FACT_STEP).unwrap(),
            before
        );

        // The snapshot's live map was unpublished by the second generation.
        clock.advance(1);
        store.retire().unwrap();
        assert!(read_live_map(dir.path(), &snapshot).is_err());
        let current = read_manifest(dir.path()).unwrap().unwrap();
        assert!(read_live_map(dir.path(), &current).is_ok());
    }

    #[test]
    fn a_second_writer_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let store = open(dir.path(), &clock);
        assert!(matches!(
            Store::open_with_clock(dir.path(), clock.clone()),
            Err(Error::WriterBusy)
        ));
        drop(store);
        assert!(Store::open_with_clock(dir.path(), clock).is_ok());
    }

    #[test]
    fn a_session_row_outside_the_touched_set_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        let mut stray = update(&[(S1, 1)], "a", 0);
        stray.touched_sessions.clear();
        assert!(matches!(store.publish(&stray), Err(Error::Invalid(_))));
        assert_eq!(store.manifest().generation, 0);
    }

    #[test]
    fn an_unsupported_schema_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        store.publish(&update(&[(S1, 1)], "a", 0)).unwrap();
        drop(store);
        let path = dir.path().join("analytics/manifest.json");
        let text = fs::read_to_string(&path).unwrap();
        let current = format!("\"schema_version\": {ASI_SCHEMA_VERSION}");
        assert!(
            text.contains(&current),
            "the manifest records the schema version"
        );
        fs::write(&path, text.replace(&current, "\"schema_version\": 99")).unwrap();
        assert!(matches!(read_manifest(dir.path()), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_batch_must_match_its_declared_schema() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        let mut wrong = update(&[(S1, 1)], "a", 0);
        wrong.tables.truncate(1);
        wrong.tables[0].table = &DIM_SESSION;
        assert!(matches!(store.publish(&wrong), Err(Error::Invalid(_))));
    }

    #[test]
    fn replacing_a_dimension_replaces_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        let dimension = |rows: usize, tag: &str| Update {
            tables: vec![TableBatch {
                table: &DIM_REPO,
                batch: sample(&DIM_REPO, &[("repo", rows)], tag, 0),
            }],
            ..Update::default()
        };
        store.publish(&dimension(2, "v1")).unwrap();
        store.publish(&dimension(3, "v2")).unwrap();

        let files: Vec<_> = store.manifest().files_of("dim_repo").collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "dim_repo/g2.parquet");
        assert!(
            store
                .manifest()
                .unpublished
                .contains_key("dim_repo/g1.parquet")
        );
        let rows = rows_of(
            store.analytics_dir(),
            store.manifest(),
            store.live_map(),
            &DIM_REPO,
        )
        .unwrap();
        assert_eq!(rows.values().sum::<usize>(), 3);
        assert!(
            rows.keys()
                .all(|row| row.contains(":v2|") && !row.contains(":v1|"))
        );
    }

    #[test]
    fn source_missing_sessions_persist_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = open(dir.path(), &clock);
        let mut first = update(&[(S1, 1), (S2, 1)], "a", 0);
        first
            .source_missing
            .insert(S1.to_owned(), SourceMissing { detected_at: 42 });
        store.publish(&first).unwrap();
        drop(store);

        let mut store = open(dir.path(), &clock);
        assert_eq!(
            store.manifest().source_missing,
            BTreeMap::from([(S1.to_owned(), SourceMissing { detected_at: 42 })])
        );
        let on_disk = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(on_disk.source_missing, store.manifest().source_missing);

        // A later publish keeps the mark; it must name a live session.
        store.publish(&update(&[(S2, 1)], "b", 0)).unwrap();
        assert!(store.manifest().source_missing.contains_key(S1));
        let mut stray = update(&[(S2, 1)], "c", 0);
        stray.source_missing.insert(
            "m1/claude/nobody".to_owned(),
            SourceMissing { detected_at: 1 },
        );
        assert!(matches!(store.publish(&stray), Err(Error::Invalid(_))));

        let mut restored = update(&[(S2, 1)], "d", 0);
        restored.source_restored.push(S1.to_owned());
        store.publish(&restored).unwrap();
        assert!(store.manifest().source_missing.is_empty());

        let mut again = update(&[(S1, 1)], "e", 0);
        again
            .source_missing
            .insert(S1.to_owned(), SourceMissing { detected_at: 9 });
        store.publish(&again).unwrap();
        let mut removed = update(&[(S2, 1)], "f", 0);
        removed.removed_sessions.push(S1.to_owned());
        store.publish(&removed).unwrap();
        assert!(store.manifest().source_missing.is_empty());
    }

    #[test]
    fn equal_token_totals_with_different_billing_inputs_stay_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        let batch = sample(&FACT_STEP, &[(S1, 3)], "a", 0);
        let ints = |values: [i64; 3]| -> arrow::array::ArrayRef {
            Arc::new(Int64Array::from(values.to_vec()))
        };
        let texts = |values: [Option<&str>; 3]| -> arrow::array::ArrayRef {
            Arc::new(StringArray::from(values.to_vec()))
        };
        // Each row bills 100 cache-write tokens, split differently.
        let batch = replace_column(&batch, "cache_write_5m_tokens", ints([100, 0, 100]));
        let batch = replace_column(&batch, "cache_write_1h_tokens", ints([0, 100, 0]));
        let batch = replace_column(&batch, "web_search_requests", ints([0, 0, 2]));
        let batch = replace_column(
            &batch,
            "speed",
            texts([Some("standard"), Some("standard"), Some("fast")]),
        );
        let mut update = update(&[(S1, 3)], "a", 0);
        update.tables[0].batch = batch;
        store.publish(&update).unwrap();

        let rows = rows_of(
            store.analytics_dir(),
            store.manifest(),
            store.live_map(),
            &FACT_STEP,
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        let file = store.files_of("fact_step").next().unwrap();
        let read =
            crate::parquet_io::read_batches(&store.analytics_dir().join(&file.path), None).unwrap();
        let five = crate::parquet_io::int_column(&read[0], "cache_write_5m_tokens").unwrap();
        let hour = crate::parquet_io::int_column(&read[0], "cache_write_1h_tokens").unwrap();
        let searches = crate::parquet_io::int_column(&read[0], "web_search_requests").unwrap();
        let speed = crate::parquet_io::string_column(&read[0], "speed").unwrap();
        let seen: Vec<(i64, i64, i64, &str)> = (0..3)
            .map(|row| {
                (
                    five.value(row),
                    hour.value(row),
                    searches.value(row),
                    speed.value(row),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (100, 0, 0, "standard"),
                (0, 100, 0, "standard"),
                (100, 0, 2, "fast")
            ]
        );
    }

    #[test]
    fn every_fact_table_publishes_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &TestClock::new(0));
        store
            .publish(&update_all(&[(S1, 2), (S2, 1)], "a", 0))
            .unwrap();
        let rows = all_rows(&store, &FACT_TABLES);
        assert_eq!(rows.len(), 6);
        assert!(rows.iter().all(|table| !table.is_empty()));
        let labels = rows_of(
            store.analytics_dir(),
            store.manifest(),
            store.live_map(),
            &FACT_LABEL,
        )
        .unwrap();
        assert_eq!(labels.values().sum::<usize>(), 1);
    }
}
