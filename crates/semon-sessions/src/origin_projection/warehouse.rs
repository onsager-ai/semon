//! Runtime-free Index admission and bounded projection of committed warehouse input.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use semon_asi::{Clock, SystemClock};
use sha2::{Digest, Sha256};

use crate::{
    IndexRecovery, Options, ProgressControl,
    events::session_activity::{ActivityStepId, Usage},
    events::{self, FileIndex, Ledger, store},
    facts::{MachineFacts, RepoId},
    model::{ActivityInputs, native_copy_identity},
    storage::{Namespace, sqlite},
};

use super::{
    AdmittedBatch, AnalyticsInput, CacheReceipts, Checkpoint, Connection, Cursor, InputBudget,
    OpenFlags, OptionalExtension, ParentMethod, Reconciliation, Repo, Role, Session, SessionChange,
    SessionEvidence, Status, UNKNOWN_REPO_KEY, WarehouseVersions, decode_checkpoint,
    encode_checkpoint,
    magpie::{CacheUnknown, ReceiptPairs},
    params, project_compactions, project_session, session_uid, warehouse_delta_cursor_in_bounds,
};

/// Admit the configured current native logs. Discovery is bounded by sources
/// and directory entries per page, and source changes use the normal ledger CAS.
/// A source lost during discovery remains for the next native reconciliation.
pub fn admit_warehouse(options: &Options, cancelled: impl Fn() -> bool) -> io::Result<()> {
    admit_warehouse_for(options, "local", cancelled)
}

/// Admit the configured native logs into the index bound to this source key.
pub fn admit_warehouse_for(
    options: &Options,
    source_key: &str,
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    admit_for(options, source_key, false, || {
        if cancelled() {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Index admission cancelled",
            ))
        } else {
            Ok(())
        }
    })
    .map(|_| ())
}

/// Work observed while admitting current native sources into the warehouse.
#[derive(Clone, Copy, Default)]
pub struct WarehouseAdmissionWork {
    pub elapsed: Duration,
    pub checks: usize,
    pub check_time: Duration,
    pub unchanged: usize,
    /// Portion of check_time spent confirming an already current source.
    pub unchanged_check_time: Duration,
    pub scans: usize,
    pub scan_time: Duration,
}

pub fn admit_warehouse_for_with_control(
    options: &Options,
    source_key: &str,
    control: &ProgressControl,
    measure: bool,
) -> io::Result<WarehouseAdmissionWork> {
    admit_for(options, source_key, measure, || control.check())
}

fn admit_for(
    options: &Options,
    source_key: &str,
    measure: bool,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<WarehouseAdmissionWork> {
    let options = Options {
        index_recovery: IndexRecovery::Refuse,
        ..options.clone()
    };
    let namespace = Namespace::new(source_key).map_err(io::Error::other)?;
    admit_namespace(
        &options,
        &namespace,
        AdmissionMode::Materialize { measure },
        |_, _| Ok(true),
        check,
    )
    .map(|(_, work)| work)
}

pub(crate) enum AdmissionMode {
    Materialize {
        measure: bool,
    },
    Catalog {
        cutoff: Option<i64>,
        include_claude_parent: bool,
    },
}

pub(crate) fn admit_namespace(
    options: &Options,
    namespace: &Namespace,
    mode: AdmissionMode,
    include: impl Fn(&crate::Input, &std::path::Path) -> io::Result<bool>,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<(BTreeSet<String>, WarehouseAdmissionWork)> {
    let (cutoff, include_claude_parent, defer_sidecar_changes, measure) = match mode {
        AdmissionMode::Materialize { measure } => (None, false, false, measure),
        AdmissionMode::Catalog {
            cutoff,
            include_claude_parent,
        } => (cutoff, include_claude_parent, true, false),
    };
    let started = measure.then(Instant::now);
    let mut work = WarehouseAdmissionWork::default();
    let machine = match &options.facts {
        Some(path) => {
            let _facts_fence = crate::source_change::SourceLock::acquire(options, "facts", false)?;
            MachineFacts::Recorded(Box::new(crate::facts::read_facts(path)?))
        }
        None => MachineFacts::Local,
    };
    let mut cache = None;
    let reader =
        match store::AdmissionIndex::open(&events::EventCache::path(&options.cache), namespace) {
            Ok(reader) => reader,
            // A Viewer with recovery authority still uses the normal scoped
            // writer path to qualify and, if necessary, recover its store.
            Err(_) if options.index_recovery.allowed() => {
                cache = Some(sqlite::open_index(options, namespace).map_err(io::Error::other)?);
                None
            }
            Err(error) => return Err(error),
        };
    let mut discovery = crate::inputs::Discovery::current_native();
    let projects = options.claude_home.join("projects");
    let in_window = |path: &std::path::Path| {
        cutoff.is_none_or(|cutoff| {
            std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .is_none_or(|time| time.as_millis() >= u128::try_from(cutoff).unwrap_or(0))
        })
    };
    let scan_file = if defer_sidecar_changes {
        events::scan_query_file
    } else {
        events::scan_file
    };
    let mut skipped = BTreeSet::new();
    let mut seen = BTreeSet::new();
    loop {
        check()?;
        let page = discovery.next(options, 64, 512)?;
        for input in page.inputs {
            let path = input.full_path(options);
            let claude_top = input.root == crate::InputRoot::Claude
                && path.parent().and_then(std::path::Path::parent) == Some(projects.as_path());
            if !in_window(&path) {
                if claude_top && let Some(id) = path.file_stem().and_then(|id| id.to_str()) {
                    skipped.insert(id.to_owned());
                }
                continue;
            }
            if input.root == crate::InputRoot::Codex
                && !machine.codex_rollout_is_current(options, &path)
            {
                continue;
            }
            if input.root == crate::InputRoot::Claude
                && !claude_top
                && !crate::native_sidecar::agent_path(&path)
            {
                continue;
            }
            if !include(&input, &path)? {
                continue;
            }
            let parent = if include_claude_parent
                && input.root == crate::InputRoot::Claude
                && crate::native_sidecar::agent_path(&path)
            {
                path.parent()
                    .and_then(std::path::Path::parent)
                    .and_then(|session| {
                        let project = session.parent()?;
                        if project.parent()? != projects {
                            return None;
                        }
                        let mut filename = session.file_name()?.to_os_string();
                        filename.push(".jsonl");
                        let parent = project.join(filename);
                        in_window(&parent).then_some(parent)
                    })
            } else {
                None
            };
            for path in std::iter::once(path).chain(parent) {
                check()?;
                let key = path.to_string_lossy().into_owned();
                if seen.contains(&key) {
                    continue;
                }
                let harness = input.root.as_str();
                if let Some(reader) = &reader {
                    let started = measure.then(Instant::now);
                    let current = reader.source_current(&path, &key, harness);
                    if let Some(started) = started {
                        let elapsed = started.elapsed();
                        work.checks += 1;
                        work.check_time += elapsed;
                        if matches!(current, Ok(true)) {
                            work.unchanged += 1;
                            work.unchanged_check_time += elapsed;
                        }
                    }
                    match current {
                        Ok(true) => {
                            seen.insert(key);
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    }
                }
                let started = measure.then(Instant::now);
                if cache.is_none() {
                    cache = Some(sqlite::open_index(options, namespace).map_err(io::Error::other)?);
                }
                let cache = cache.as_mut().expect("opened admission writer");
                let scanned = scan_file(&path, harness, cache, &mut false);
                check()?;
                match scanned {
                    Ok(_) => {
                        cache.committed_rebuild_ledger(&path)?;
                        if options.facts.is_none() {
                            let admitted = BTreeSet::from([key.clone()]);
                            cache.clear_chain_admissions(&admitted);
                            cache.archive_consumed(options, &admitted);
                        }
                        cache.release_published_index(&key);
                        seen.insert(key);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(error) => return Err(error),
                }
                if let Some(started) = started {
                    work.scan_time += started.elapsed();
                    work.scans += 1;
                }
            }
        }
        if page.complete {
            if reader.is_none() && cache.is_none() {
                // An empty cold store still needs a current schema and binding.
                sqlite::open_index(options, namespace).map_err(io::Error::other)?;
            }
            if let Some(started) = started {
                work.elapsed = started.elapsed();
            }
            return Ok((skipped, work));
        }
    }
}

/// One inventory or delta over a stable SQLite read snapshot. Open a fresh
/// input for each drain. A bounded drain keeps its endpoint across invocations.
pub struct WarehouseAnalyticsInput {
    control: ProgressControl,
    connection: Connection,
    namespace: String,
    machine_display_name: Option<String>,
    storage_namespace: Namespace,
    incarnation: String,
    revision: i64,
    invalidated_at: i64,
    through: i64,
    options: Options,
    machine: MachineFacts,
    cache_unknown: CacheUnknown,
    opened_at_ms: i64,
    repo_cache: RefCell<BTreeMap<String, Repo>>,
    bounded_drain: bool,
}

#[derive(Clone, Copy)]
enum Drain {
    Inventory {
        snapshot: i64,
        ceiling: i64,
        before: Option<(i64, Option<i64>)>,
    },
    Delta {
        base: i64,
        through: i64,
        before: Option<(i64, i64)>,
    },
}

// Resolve the native identity before applying a page boundary. Index the
// lookup by (harness, native_id) so ranking touches only competing owners.
const CANONICAL_OWNER: &str = "SELECT candidate.source
    FROM dim_session candidate INDEXED BY session_native
    CROSS JOIN warehouse_current current ON current.source=candidate.source
    CROSS JOIN warehouse_source origin ON origin.source=candidate.source AND origin.origin=?1
    CROSS JOIN lineage_member member ON member.source=candidate.source
    CROSS JOIN lineage_group family ON family.id=member.component AND family.owner=candidate.source
    WHERE candidate.harness=d.harness AND candidate.native_id=d.native_id
    ORDER BY coalesce(candidate.last_ts,0) DESC,candidate.source DESC LIMIT 1";

impl WarehouseAnalyticsInput {
    /// Open the local Index after admission. `namespace` is the analytics
    /// producer's namespace, distinct from the local Index storage binding.
    pub fn open(options: &Options, namespace: impl Into<String>) -> rusqlite::Result<Self> {
        Self::open_for(options, namespace, "local")
    }

    /// Open the index for this storage binding after admission.
    pub fn open_for(
        options: &Options,
        namespace: impl Into<String>,
        storage_namespace: &str,
    ) -> rusqlite::Result<Self> {
        Self::open_for_with_control(
            options,
            namespace,
            storage_namespace,
            None,
            ProgressControl::default(),
        )
    }

    pub(crate) fn open_for_with_control(
        options: &Options,
        namespace: impl Into<String>,
        storage_namespace: &str,
        receipt_file: Option<&std::path::Path>,
        control: ProgressControl,
    ) -> rusqlite::Result<Self> {
        let index = events::EventCache::path(&options.cache);
        Self::open_snapshot(
            &index,
            options,
            namespace,
            storage_namespace,
            receipt_file,
            control,
        )?
        .ok_or_else(|| {
            rusqlite::Error::InvalidParameterName("session index is not initialized".to_owned())
        })
    }

    #[cfg(test)]
    pub(crate) fn open_resume_for(
        options: &Options,
        namespace: &str,
        storage_namespace: &str,
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<Option<Self>> {
        Self::open_resume_for_with_control(
            options,
            namespace,
            storage_namespace,
            None,
            checkpoint,
            ProgressControl::default(),
        )
    }

    pub(crate) fn open_resume_for_with_control(
        options: &Options,
        namespace: &str,
        storage_namespace: &str,
        receipt_file: Option<&std::path::Path>,
        checkpoint: Option<&str>,
        control: ProgressControl,
    ) -> rusqlite::Result<Option<Self>> {
        let Some(saved) = checkpoint.map(decode_checkpoint).transpose()? else {
            return Ok(None);
        };
        // A completed cursor needs fresh native admission before its next
        // delta can be chosen. Only unfinished drains can postpone admission.
        if !matches!(
            saved.cursor,
            Cursor::Inventory { .. } | Cursor::WarehouseDelta { .. }
        ) {
            return Ok(None);
        }
        let index = events::EventCache::path(&options.cache);
        let input = match Self::open_snapshot(
            &index,
            options,
            namespace,
            storage_namespace,
            receipt_file,
            control,
        ) {
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)
                    && std::fs::symlink_metadata(&index)
                        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            result => result?,
        };
        let Some(input) = input else {
            return Ok(None);
        };
        let input = input.with_bounded_drain(true);
        Ok(input.resume_bounds(&saved).is_ok().then_some(input))
    }

    fn open_snapshot(
        index: &std::path::Path,
        options: &Options,
        namespace: impl Into<String>,
        storage_namespace: &str,
        receipt_file: Option<&std::path::Path>,
        control: ProgressControl,
    ) -> rusqlite::Result<Option<Self>> {
        // Facts JSON and its authority are published under one fence. Release
        // the fence before opening the Index, as native admission does. A
        // missing or fresh Index still takes precedence over a facts error.
        let recorded_facts = options
            .facts
            .as_ref()
            .map(|path| {
                let _facts_fence =
                    crate::source_change::SourceLock::acquire(options, "facts", false)?;
                crate::facts::source_authority::CurrentSources::open(path)?.read_snapshot()
            })
            .transpose();
        let connection = Connection::open_with_flags(
            index,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        control.install_sqlite_progress(&connection)?;
        connection.busy_timeout(store::BUSY_TIMEOUT)?;
        let storage_namespace =
            Namespace::new(storage_namespace).map_err(|_| rusqlite::Error::InvalidQuery)?;
        connection.execute_batch("BEGIN DEFERRED")?;
        if !store::current_or_fresh_sql(&connection)? {
            return Ok(None);
        }
        sqlite::qualify(&connection, &storage_namespace)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        // A paused cursor can still refer to the highest source after it retires.
        let (incarnation, revision, invalidated_at, through) = connection.query_row(
            &format!(
                "SELECT (SELECT value FROM meta WHERE key='incarnation'),
                        {},
                        coalesce((SELECT CAST(value AS INTEGER) FROM meta WHERE key='warehouse_analytics_invalidated_at'),0),
                        coalesce((SELECT max(source) FROM warehouse_source),0)",
                store::warehouse::ANALYTICS_REVISION
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let machine = recorded_facts
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
            .map_or(MachineFacts::Local, |facts| {
                MachineFacts::Recorded(Box::new(facts))
            });
        Ok(Some(Self {
            control,
            connection,
            namespace: namespace.into(),
            machine_display_name: None,
            storage_namespace,
            incarnation,
            revision,
            invalidated_at,
            through,
            options: options.clone(),
            machine,
            cache_unknown: CacheUnknown::for_origin(receipt_file),
            opened_at_ms: SystemClock.now_ms(),
            repo_cache: RefCell::new(BTreeMap::new()),
            bounded_drain: false,
        }))
    }

    pub(crate) fn with_machine_display_name(mut self, name: Option<String>) -> Self {
        self.machine_display_name = name;
        self
    }

    pub(crate) fn with_bounded_drain(mut self, bounded: bool) -> Self {
        self.bounded_drain = bounded;
        self
    }

    fn versions(&self) -> WarehouseVersions {
        WarehouseVersions {
            schema: semon_asi::schema::ASI_SCHEMA_VERSION,
            targets: semon_asi::Versions {
                transform: semon_asi::ANALYTICS_TRANSFORM_VERSION,
                rules: events::session_activity::ACTIVITY_RULES_VERSION,
            },
        }
    }

    fn resume_bounds(&self, saved: &Checkpoint) -> Result<Drain, &'static str> {
        if saved.namespace != self.namespace {
            return Err("checkpoint_namespace_mismatch");
        }
        if saved.incarnation != self.incarnation {
            return Err("index_incarnation_mismatch");
        }
        if saved.warehouse_versions.as_ref() != Some(&self.versions()) {
            return Err("warehouse_versions_mismatch");
        }
        let valid_revision = |revision| (self.invalidated_at..=self.revision).contains(&revision);
        let can_resume_page = saved.cache_receipts.pairs().is_some()
            || saved
                .cache_receipts
                .matches_fingerprint(self.cache_unknown.fingerprint());
        match &saved.cursor {
            Cursor::Incremental { after } if valid_revision(*after) => Ok(Drain::Delta {
                base: *after,
                through: self.revision,
                before: None,
            }),
            Cursor::WarehouseDelta {
                base,
                through,
                after_owner,
                after_ts,
                ..
            } if valid_revision(*base)
                && *through <= self.revision
                && warehouse_delta_cursor_in_bounds(
                    *base,
                    *through,
                    *after_owner,
                    self.through,
                ) =>
            {
                let before = after_ts
                    .filter(|_| can_resume_page)
                    .map(|ts| (ts, *after_owner));
                Ok(Drain::Delta {
                    base: *base,
                    through: if before.is_some() {
                        *through
                    } else {
                        self.revision
                    },
                    before,
                })
            }
            Cursor::Inventory {
                snapshot,
                through,
                after,
                last_ts,
            } if valid_revision(*snapshot) => {
                if !can_resume_page {
                    return Err("receipt_fingerprint_mismatch");
                }
                if !self.bounded_drain && *snapshot != self.revision {
                    return Err("inventory_snapshot_changed");
                }
                let bounds = || {
                    let ceiling = through
                        .strip_prefix("warehouse-source-desc/")?
                        .strip_suffix("/~")?
                        .parse::<i64>()
                        .ok()?;
                    let inverted = after
                        .strip_prefix(&inventory_key(ceiling, ""))?
                        .parse::<i64>()
                        .ok()?;
                    let before = i64::MAX.checked_sub(inverted)?;
                    (before > 0 && before <= ceiling && ceiling <= self.through)
                        .then_some((ceiling, before))
                };
                let (ceiling, before) = bounds().ok_or("inventory_cursor_out_of_bounds")?;
                Ok(Drain::Inventory {
                    snapshot: *snapshot,
                    ceiling,
                    before: Some((before, *last_ts)),
                })
            }
            Cursor::Replay { .. } => Err("checkpoint_cursor_mismatch"),
            _ => Err("checkpoint_revision_or_cursor_out_of_bounds"),
        }
    }

    fn inventory(
        &self,
        before: Option<i64>,
        ceiling: i64,
        limit: i64,
    ) -> rusqlite::Result<Vec<Owner>> {
        self.inventory_page(ceiling, before.map(|source| (source, None)), false, limit)
    }

    fn inventory_page(
        &self,
        ceiling: i64,
        before: Option<(i64, Option<i64>)>,
        newest_first: bool,
        limit: i64,
    ) -> rusqlite::Result<Vec<Owner>> {
        let (upper, last_ts, cursor) = match before {
            Some((source, Some(last_ts))) => (ceiling, Some(last_ts), source),
            Some((source, None)) => (source - 1, None, 0),
            None => (ceiling, None, 0),
        };
        let order = if newest_first {
            "coalesce(d.last_ts,0) DESC,d.source DESC"
        } else {
            "d.source DESC"
        };
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT d.source,d.harness,d.native_id,d.lineage,d.parent_id,
                    coalesce(json_extract(header.metadata,'$.guardian_review'),0),
                    coalesce(d.last_ts,0),0
             FROM dim_session d
             LEFT JOIN fact_session_observation header ON header.source=d.source
                 AND header.pos=-1 AND header.block=0 AND header.kind='header' AND header.occurrence=0
             WHERE d.source<=?2 AND d.source=({CANONICAL_OWNER})
                 AND (?3 IS NULL OR (coalesce(d.last_ts,0),d.source)<(?3,?4))
             ORDER BY {order} LIMIT ?5",
        ))?;
        statement
            .query_map(
                params![
                    self.storage_namespace.binding(),
                    upper,
                    last_ts,
                    cursor,
                    limit
                ],
                Owner::from_row,
            )?
            .collect()
    }

    fn delta(
        &self,
        base: i64,
        through: i64,
        before: Option<(i64, i64)>,
        receipt_sessions: &BTreeSet<String>,
        limit: i64,
    ) -> rusqlite::Result<Vec<Owner>> {
        if base == through && receipt_sessions.is_empty() {
            return Ok(Vec::new());
        }
        let receipts =
            serde_json::to_string(receipt_sessions).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let (last_ts, source) = before.map_or((None, 0), |(ts, source)| (Some(ts), source));
        self.connection
            .prepare_cached(&format!(
                include_str!("warehouse_delta.sql"),
                canonical_owner = CANONICAL_OWNER
            ))?
            .query_map(
                params![
                    self.storage_namespace.binding(),
                    base,
                    through,
                    format!("warehouse_analytics_change/{base:020}"),
                    format!("warehouse_analytics_change/{through:020}"),
                    last_ts,
                    source,
                    limit,
                    receipts
                ],
                Owner::from_row,
            )?
            .collect()
    }
}

fn inventory_key(ceiling: i64, position: &str) -> String {
    format!("warehouse-source-desc/{ceiling:020}/{position}")
}

impl AnalyticsInput for WarehouseAnalyticsInput {
    type Error = rusqlite::Error;

    fn machine_display_name(&self) -> Option<&str> {
        self.machine_display_name.as_deref()
    }

    fn read_admitted(
        &mut self,
        checkpoint: Option<&str>,
        budget: InputBudget,
    ) -> rusqlite::Result<AdmittedBatch> {
        if budget.max_sessions == 0 || budget.max_steps == 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let saved = checkpoint.map(decode_checkpoint).transpose()?;
        let mut inventory_walks = saved
            .as_ref()
            .filter(|saved| saved.namespace == self.namespace)
            .map(|saved| saved.inventory_walks)
            .unwrap_or_default();
        let resume = saved
            .as_ref()
            .ok_or("checkpoint_missing")
            .and_then(|saved| self.resume_bounds(saved).map(|drain| (saved, drain)));
        let drain = match resume {
            Ok((_, drain)) => drain,
            Err(reason) => {
                inventory_walks.started = inventory_walks.started.saturating_add(1);
                inventory_walks.last_started_at_ms = Some(self.opened_at_ms);
                let event = if saved.is_some() {
                    inventory_walks.fallbacks = inventory_walks.fallbacks.saturating_add(1);
                    inventory_walks.last_fallback_at_ms = Some(self.opened_at_ms);
                    "full_inventory_fallback"
                } else {
                    "full_inventory_start"
                };
                eprintln!(
                    "semon analytics materialize: {event} origin={:?} reason={reason}",
                    self.namespace
                );
                Drain::Inventory {
                    snapshot: self.revision,
                    ceiling: self.through,
                    before: None,
                }
            }
        };
        // Project every page of an unfinished drain with the same receipts.
        // A later snapshot diffs from those receipts once the drain commits.
        let current_receipts = &self.cache_unknown.pairs;
        let mut receipts = current_receipts;
        let mut receipt_sessions = BTreeSet::new();
        if let Ok((saved, drain)) = resume {
            let previous = saved.cache_receipts.pairs();
            match drain {
                Drain::Inventory { .. }
                | Drain::Delta {
                    before: Some(_), ..
                } => {
                    receipts = previous.unwrap_or(current_receipts);
                    if let Cursor::WarehouseDelta {
                        receipt_sessions: sessions,
                        ..
                    } = &saved.cursor
                    {
                        receipt_sessions.clone_from(sessions);
                    }
                }
                Drain::Delta { before: None, .. } => {
                    // A fingerprint-only checkpoint has no receipt keys to
                    // subtract. Reproject the current receipt owners once.
                    receipt_sessions = current_receipts.changed_sessions(previous);
                }
            }
        }
        let versions = self.versions();
        let limit =
            i64::try_from(budget.max_sessions).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let page_size = limit.saturating_add(1);
        let owners = match drain {
            Drain::Inventory {
                ceiling, before, ..
            } => {
                let newest_first = before.is_none_or(|(_, ts)| ts.is_some());
                self.inventory_page(ceiling, before, newest_first, page_size)?
            }
            Drain::Delta {
                base,
                through,
                before,
            } => self.delta(base, through, before, &receipt_sessions, page_size)?,
        };
        let mut changes = Vec::new();
        let mut after_owner = None;
        let mut visited = 0;
        let mut steps = 0usize;
        for owner in owners.iter().take(budget.max_sessions) {
            self.control.check_sqlite()?;
            let uid = owner.uid(&self.namespace);
            if owner.missing {
                changes.push(SessionChange::SourceMissing {
                    session_uid: uid,
                    retained_at_origin: false,
                });
                after_owner = Some(owner);
                visited += 1;
                continue;
            }
            match self.read_session(owner, uid.clone(), receipts)? {
                Some(session) => {
                    if visited != 0 && session.steps.len() > budget.max_steps.saturating_sub(steps)
                    {
                        break;
                    }
                    steps = steps.saturating_add(session.steps.len());
                    // Retire aliases in the same publication that takes over
                    // their facts. Pending owners leave prior facts in place.
                    if owner.lineage {
                        changes.extend(self.retired_aliases(owner)?);
                    }
                    changes.push(SessionChange::SourceRestored { session_uid: uid });
                    changes.push(SessionChange::Admitted(Box::new(session)));
                }
                None => changes.push(SessionChange::Pending { session_uid: uid }),
            }
            after_owner = Some(owner);
            visited += 1;
            if steps >= budget.max_steps {
                break;
            }
        }
        let finished = visited == owners.len();
        let mut reconciliation = Reconciliation::Incremental;
        if finished && matches!(drain, Drain::Inventory { .. }) {
            let mut session_uids = BTreeSet::new();
            let mut before = None;
            loop {
                // Include owners added beyond the pinned ceiling. Delta
                // publication owns changes made after the pinned revision.
                self.control.check_sqlite()?;
                let owners = self.inventory(before, self.through, 64)?;
                let Some(last) = owners.last() else { break };
                before = Some(last.source);
                session_uids.extend(owners.iter().map(|owner| owner.uid(&self.namespace)));
            }
            reconciliation = Reconciliation::ReplaceNamespace { session_uids };
        }
        let cursor = match drain {
            Drain::Inventory { snapshot, .. } if finished => {
                Cursor::Incremental { after: snapshot }
            }
            Drain::Inventory {
                snapshot,
                ceiling,
                before,
            } => {
                let owner = after_owner.expect("unfinished inventory visited an owner");
                Cursor::Inventory {
                    snapshot,
                    through: inventory_key(ceiling, "~"),
                    after: inventory_key(ceiling, &format!("{:020}", i64::MAX - owner.source)),
                    last_ts: before
                        .is_none_or(|(_, ts)| ts.is_some())
                        .then_some(owner.last_ts),
                }
            }
            Drain::Delta { through, .. } if finished => Cursor::Incremental { after: through },
            Drain::Delta { base, through, .. } => {
                let owner = after_owner.expect("unfinished delta visited an owner");
                Cursor::WarehouseDelta {
                    base,
                    through,
                    after_owner: owner.source,
                    after_ts: Some(owner.last_ts),
                    receipt_sessions,
                }
            }
        };
        let complete = finished
            && receipts == current_receipts
            && matches!(cursor, Cursor::Incremental { after } if after == self.revision);
        let checkpoint = encode_checkpoint(&Checkpoint {
            namespace: self.namespace.clone(),
            incarnation: self.incarnation.clone(),
            cache_receipts: CacheReceipts::Pairs(receipts.clone()),
            warehouse_versions: Some(versions),
            inventory_walks,
            cursor,
        })?;
        Ok(AdmittedBatch {
            namespace: self.namespace.clone(),
            checkpoint,
            complete,
            reconciliation,
            changes,
        })
    }
}

struct Owner {
    source: i64,
    harness: String,
    native_id: String,
    lineage: bool,
    parent_id: Option<String>,
    guardian: bool,
    last_ts: i64,
    missing: bool,
}

impl Owner {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            source: row.get(0)?,
            harness: row.get(1)?,
            native_id: row.get(2)?,
            lineage: row.get(3)?,
            parent_id: row.get(4)?,
            guardian: row.get(5)?,
            last_ts: row.get(6)?,
            missing: row.get(7)?,
        })
    }

    fn uid(&self, namespace: &str) -> String {
        session_uid(namespace, &(self.harness.clone(), self.native_id.clone()))
    }
}

struct Member {
    source: i64,
    native_id: String,
    path: String,
    ledger: Ledger,
    cwd: Option<String>,
    branch: Option<String>,
    start: Option<i64>,
    last: Option<i64>,
}

impl WarehouseAnalyticsInput {
    fn retired_aliases(&self, owner: &Owner) -> rusqlite::Result<Vec<SessionChange>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT DISTINCT d.native_id FROM lineage_member root
             JOIN lineage_member m ON m.component=root.component
             JOIN dim_session d ON d.source=m.source
             WHERE root.source=?1 AND d.native_id<>?2 AND NOT EXISTS (
               SELECT 1 FROM dim_session active
               JOIN bridge_session_owner o ON o.source=active.source AND o.owner=active.source
               JOIN warehouse_current c ON c.source=active.source
               WHERE active.harness=d.harness AND active.native_id=d.native_id
             )",
        )?;
        statement
            .query_map(params![owner.source, owner.native_id], |row| {
                let native_id = row.get(0)?;
                Ok(SessionChange::Removed {
                    session_uid: session_uid(&self.namespace, &(owner.harness.clone(), native_id)),
                })
            })?
            .collect()
    }

    fn members(&self, owner: i64) -> rusqlite::Result<Vec<Member>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT d.source,d.native_id,c.path,s.ledger,p.ledger,p.pos,
                    coalesce(a.cwd,f.cwd),coalesce(a.branch,f.branch),d.first_ts,d.last_ts
             FROM lineage_member root
             CROSS JOIN lineage_member m ON m.component=root.component
             CROSS JOIN dim_session d ON d.source=m.source
             LEFT JOIN warehouse_source s ON s.source=m.source AND s.origin=?2
             LEFT JOIN warehouse_current c ON c.source=s.source
             LEFT JOIN warehouse_prefix p ON p.source=s.source AND p.superseded=0
             LEFT JOIN files f ON f.path=c.path
             LEFT JOIN maintenance_cursor mc ON mc.source=d.source
             LEFT JOIN fact_agent_observation a ON a.source=d.source AND a.revision=mc.sidecar_revision AND a.present
             WHERE root.source=?1
             ORDER BY d.first_ts IS NULL,d.first_ts,d.continued DESC,d.native_id,c.path",
        )?;
        let mut rows = statement.query(params![owner, self.storage_namespace.binding()])?;
        let mut members = Vec::new();
        while let Some(row) = rows.next()? {
            let (Some(path), Some(ledger), Some(prefix), Some(offset)) = (
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ) else {
                return Ok(Vec::new());
            };
            let ledger: Ledger =
                serde_json::from_str(&ledger).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let prefix: Ledger =
                serde_json::from_str(&prefix).map_err(|_| rusqlite::Error::InvalidQuery)?;
            if i64::try_from(ledger.offset).ok() != Some(offset)
                || prefix.offset != ledger.offset
                || prefix.prefix != ledger.prefix
                || prefix.tail != ledger.tail
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            members.push(Member {
                source: row.get(0)?,
                native_id: row.get(1)?,
                path,
                ledger,
                cwd: row.get(6)?,
                branch: row.get(7)?,
                start: row.get(8)?,
                last: row.get(9)?,
            });
        }
        Ok(members)
    }

    fn read_session(
        &self,
        owner: &Owner,
        uid: String,
        receipts: &ReceiptPairs,
    ) -> rusqlite::Result<Option<semon_asi::input::AdmittedSession>> {
        let members = self.members(owner.source)?;
        if members.is_empty() {
            return Ok(None);
        }
        let mut files = Vec::with_capacity(members.len());
        let mut sources = Vec::with_capacity(members.len());
        let mut session_usage = crate::UsageCoverage::None;
        for member in &members {
            let path = std::path::Path::new(&member.path);
            if crate::native_evidence::catalog_input(path, &self.options)
                .is_none_or(|input| input.root.as_str() != owner.harness)
                || (owner.harness == "codex"
                    && !self.machine.codex_rollout_is_current(&self.options, path))
            {
                return Ok(None);
            }
            if owner.harness == "copilot" {
                let Some(coverage) = store::warehouse_copilot_coverage(
                    &self.connection,
                    member.source,
                    &member.path,
                    &member.ledger,
                    &member.native_id,
                )?
                else {
                    return Ok(None);
                };
                session_usage = coverage;
            } else {
                let Some(file) =
                    store::warehouse_activity_file(&self.connection, &member.path, &member.ledger)?
                else {
                    return Ok(None);
                };
                files.push(file);
            }
            sources.push(
                member
                    .ledger
                    .source(&PathBuf::from(&member.path), &member.native_id),
            );
        }
        sources.sort_by(|a, b| a.path.cmp(&b.path));
        let mut inputs = ActivityInputs::default();
        for (index, (member, file)) in members.iter().zip(&files).enumerate() {
            let copied = copied_events(index, &members, &files);
            let first_step = inputs.usage.len();
            inputs.add(&member.path, file, |i| copied.contains(&i));
            for step in &mut inputs.usage[first_step..] {
                if let (ActivityStepId::Claude(message), Usage::Claude(usage)) =
                    (&step.id, &mut step.usage)
                    && (receipts.contains(&member.native_id, message)
                        || (member.native_id != owner.native_id
                            && receipts.contains(&owner.native_id, message)))
                {
                    usage.billing.cache_unknown = true;
                }
            }
            let usage = self.accepted_responses(member)?;
            // Native Codex can have a qualified response cohort without any
            // accepted response. Retain the existing source admission fence.
            if usage.is_empty()
                && owner.harness == "codex"
                && !store::warehouse_has_codex_usage(
                    &self.connection,
                    &member.path,
                    &member.ledger,
                )?
            {
                return Ok(None);
            }
            inputs.usage.extend(usage);
        }
        let shared = self.shared(owner.source)?;
        let projection = inputs.derive(owner.native_id.clone(), &shared, None);
        let source_generation = crate::retention::source_generation(&sources)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let evidence = serde_json::to_vec(&(
            &source_generation,
            &projection.activity,
            // StepFacts billing includes receipt-derived cache_unknown.
            projection.facts.iter().collect::<Vec<_>>(),
        ))
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let generation = format!("{:x}", Sha256::digest(evidence));
        let Some(compactions) =
            project_compactions(&uid, &sources, projection.activity.compactions)?
        else {
            return Ok(None);
        };
        let parent = self.native_parent(owner)?;
        let repo = self.repo(
            members
                .iter()
                .rev()
                .find_map(|member| member.cwd.as_deref()),
        )?;
        let branch = (repo.key != UNKNOWN_REPO_KEY)
            .then(|| {
                members
                    .iter()
                    .rev()
                    .find_map(|member| member.branch.clone())
            })
            .flatten();
        let session = Session {
            machine: self.namespace.clone(),
            machine_display_name: self.machine_display_name.clone(),
            harness: owner.harness.clone(),
            native_session_id: owner.native_id.clone(),
            role: if owner.guardian {
                Role::Reviewer
            } else if (owner.harness == "claude" && !owner.lineage) || parent.is_some() {
                Role::Worker
            } else {
                Role::Solo
            },
            parent_method: if parent.is_some() {
                ParentMethod::Native
            } else {
                ParentMethod::None
            },
            parent_session_uid: parent
                .map(|id| session_uid(&self.namespace, &(owner.harness.clone(), id))),
            lane_root_uid: None,
            repo,
            branch,
            status: Status::Unknown,
            started_at: members.iter().filter_map(|member| member.start).min(),
            ended_at: None,
            reported_usd: None,
        };
        let mut result = project_session(SessionEvidence {
            session_uid: uid,
            last_event_at_ms: members.iter().filter_map(|member| member.last).max(),
            session,
            sources: &sources,
            generation: &generation,
            steps: projection.activity.steps,
            facts: projection.facts,
            compactions,
            session_usage,
        })?;
        if let Some(session) = &mut result {
            session.derivation.index_incarnation = Some(self.incarnation.clone());
        }
        Ok(result)
    }

    fn accepted_responses(
        &self,
        member: &Member,
    ) -> rusqlite::Result<Vec<events::session_activity::UsageStep>> {
        use events::session_activity::{SourcePosition, UsageStep};
        let mut query = self.connection.prepare_cached(
            "SELECT u.pos,u.message_id,u.model,u.billing,u.ts FROM fact_usage_observation u
             WHERE u.source=?1 AND u.kind='accepted_response' AND u.accepted AND u.pos<?2
             ORDER BY u.pos,u.block,u.occurrence",
        )?;
        query
            .query_map(
                params![
                    member.source,
                    i64::try_from(member.ledger.offset)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?
                ],
                |row| {
                    let identity: String = row.get(1)?;
                    let billing: String = row.get(3)?;
                    Ok(UsageStep::normalized_codex(
                        serde_json::from_str(&identity)
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        SourcePosition {
                            source: member.path.clone(),
                            offset: u64::try_from(row.get::<_, i64>(0)?)
                                .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        },
                        events::CodexUsageEvent {
                            model: row.get(2)?,
                            tokens: {
                                let billing: events::BillingUsage = serde_json::from_str(&billing)
                                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                                events::ModelTokens {
                                    input: billing.input,
                                    output: billing.output,
                                    cache_read: billing.cache_read,
                                    cache_write: 0,
                                }
                            },
                            timestamp: row.get(4)?,
                        },
                    ))
                },
            )?
            .collect()
    }

    fn shared(&self, owner: i64) -> rusqlite::Result<crate::claude_usage::Shared> {
        let owners = serde_json::to_string(&[owner]).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let mut statement = self.connection.prepare_cached(&store::warehouse::usage_query(
            "SELECT message_id,evidence_uuid FROM shared WHERE owner IN (SELECT owner FROM page)",
        ))?;
        statement
            .query_map(
                params![
                    owners,
                    Option::<&str>::None,
                    self.storage_namespace.binding()
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect()
    }

    fn native_parent(&self, owner: &Owner) -> rusqlite::Result<Option<String>> {
        if owner.harness == "codex" {
            return self
                .connection
                .query_row(
                    "SELECT d.native_id FROM dim_session d
                     JOIN warehouse_current c USING(source)
                     JOIN warehouse_source s ON s.source=d.source AND s.origin=?1
                     WHERE d.harness='codex' AND d.native_id=?2 AND d.native_id<>?3
                     LIMIT 1",
                    params![
                        self.storage_namespace.binding(),
                        owner.parent_id,
                        owner.native_id
                    ],
                    |row| row.get(0),
                )
                .optional();
        }
        if owner.lineage {
            return Ok(None);
        }
        self.connection.query_row(
            "WITH agent AS (
               SELECT a.storage_parent,a.call_id FROM maintenance_cursor cursor
               JOIN fact_agent_observation a ON a.source=cursor.source AND a.revision=cursor.sidecar_revision
               WHERE cursor.source=?1
             ), storage AS (
               SELECT min(m.owner) AS owner FROM agent a JOIN dim_session d ON d.harness='claude' AND d.lineage AND d.native_id=a.storage_parent
               JOIN bridge_session_owner m USING(source) HAVING count(DISTINCT m.owner)=1
             ), calls AS (
               SELECT DISTINCT m.owner FROM agent a CROSS JOIN fact_claude_call c INDEXED BY claude_call_identity ON c.call_id=a.call_id
               JOIN bridge_session_owner m USING(source)
             )
             SELECT native_id FROM dim_session WHERE source=coalesce(
               (SELECT s.owner FROM storage s JOIN calls c USING(owner)),
               (SELECT min(owner) FROM calls HAVING count(*)=1),
               (SELECT owner FROM storage)) AND source<>?1",
            [owner.source], |row| row.get(0),
        ).optional()
    }

    fn repo(&self, cwd: Option<&str>) -> rusqlite::Result<Repo> {
        let Some(cwd) = cwd else {
            return Ok(unknown_repo());
        };
        if let Some(repo) = self.repo_cache.borrow().get(cwd) {
            return Ok(repo.clone());
        }
        let id = self.machine.recorded_repo_id(cwd).unwrap_or_else(|| {
            crate::repo::repo_id(cwd, crate::facts::env_home().as_deref().map(Path::new))
        });
        if let Some(RepoId::Remote(id)) = &id {
            let repo = Repo {
                key: id.clone(),
                repo_id: Some(id.clone()),
                local_path: None,
                display_name: "remote repository".into(),
            };
            self.repo_cache
                .borrow_mut()
                .insert(cwd.to_owned(), repo.clone());
            return Ok(repo);
        }
        if let Some(RepoId::Path(path)) = &id
            && let Some(key) = self
                .connection
                .query_row(
                    "SELECT repo_key FROM silver_repo_identity WHERE repo_path=?1",
                    [path],
                    |row| row.get(0),
                )
                .optional()?
        {
            let repo = Repo {
                key,
                repo_id: None,
                local_path: Some(path.clone()),
                display_name: "local".into(),
            };
            self.repo_cache
                .borrow_mut()
                .insert(cwd.to_owned(), repo.clone());
            return Ok(repo);
        }
        let repo = unknown_repo();
        self.repo_cache
            .borrow_mut()
            .insert(cwd.to_owned(), repo.clone());
        Ok(repo)
    }
}

fn unknown_repo() -> Repo {
    Repo {
        key: UNKNOWN_REPO_KEY.into(),
        repo_id: None,
        local_path: None,
        display_name: "unknown".into(),
    }
}

fn copied_events(index: usize, members: &[Member], files: &[FileIndex]) -> BTreeSet<usize> {
    let copied: BTreeSet<_> = files
        .iter()
        .enumerate()
        .filter(|(at, file)| {
            *at != index && file.links.continued_in.contains(&members[index].native_id)
        })
        .flat_map(|(_, file)| file.events.iter().filter_map(native_copy_identity))
        .collect();
    files[index]
        .events
        .iter()
        .enumerate()
        .filter_map(|(at, event)| {
            native_copy_identity(event)
                .filter(|id| copied.contains(id))
                .map(|_| at)
        })
        .collect()
}

#[cfg(test)]
mod tests;
