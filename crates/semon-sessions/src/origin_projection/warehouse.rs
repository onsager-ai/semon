//! Runtime-free Index admission and bounded projection of committed warehouse input.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use semon_asi::historical_prices::HistoricalPrices;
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
    AdmittedBatch, AnalyticsInput, Checkpoint, Connection, Cursor, InputBudget, OpenFlags,
    OptionalExtension, ParentMethod, Reconciliation, Repo, Repricing, Role, Session, SessionChange,
    SessionEvidence, Status, UNKNOWN_REPO_KEY, WarehouseVersions, decode_checkpoint, decode_prices,
    encode_checkpoint, magpie::CacheUnknown, params, project_compactions, project_session,
    session_uid,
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
    admit_for(options, source_key, || {
        if cancelled() {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Index admission cancelled",
            ))
        } else {
            Ok(())
        }
    })
}

pub fn admit_warehouse_for_with_control(
    options: &Options,
    source_key: &str,
    control: &ProgressControl,
) -> io::Result<()> {
    admit_for(options, source_key, || control.check())
}

fn admit_for(
    options: &Options,
    source_key: &str,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let options = Options {
        index_recovery: IndexRecovery::Refuse,
        ..options.clone()
    };
    let namespace = Namespace::new(source_key).map_err(io::Error::other)?;
    admit_namespace(
        &options,
        &namespace,
        None,
        false,
        false,
        |_, _| Ok(true),
        check,
    )
    .map(|_| ())
}

pub(crate) fn admit_namespace(
    options: &Options,
    namespace: &Namespace,
    cutoff: Option<i64>,
    include_claude_parent: bool,
    defer_sidecar_changes: bool,
    include: impl Fn(&crate::Input, &std::path::Path) -> io::Result<bool>,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<BTreeSet<String>> {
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
                    match reader.source_current(&path, &key, harness) {
                        Ok(true) => {
                            seen.insert(key);
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    }
                }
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
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if page.complete {
            if reader.is_none() && cache.is_none() {
                // An empty cold store still needs a current schema and binding.
                sqlite::open_index(options, namespace).map_err(io::Error::other)?;
            }
            return Ok(skipped);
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
    table: Arc<crate::pricing::EffectiveTable>,
    options: Options,
    machine: MachineFacts,
    historical_prices: Option<Arc<HistoricalPrices>>,
    cache_unknown: CacheUnknown,
    repo_cache: RefCell<BTreeMap<String, Repo>>,
    bounded_drain: bool,
    live_only: bool,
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
    Repricing(Repricing),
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
            ProgressControl::default(),
        )
    }

    pub(crate) fn open_for_with_control(
        options: &Options,
        namespace: impl Into<String>,
        storage_namespace: &str,
        control: ProgressControl,
    ) -> rusqlite::Result<Self> {
        let index = events::EventCache::path(&options.cache);
        Self::open_snapshot(&index, options, namespace, storage_namespace, control)?.ok_or_else(
            || rusqlite::Error::InvalidParameterName("session index is not initialized".to_owned()),
        )
    }

    #[cfg(test)]
    pub(crate) fn open_resume_for(
        options: &Options,
        namespace: &str,
        storage_namespace: &str,
        prices: Option<Arc<HistoricalPrices>>,
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<Option<Self>> {
        Self::open_resume_for_with_control(
            options,
            namespace,
            storage_namespace,
            prices,
            checkpoint,
            ProgressControl::default(),
        )
    }

    pub(crate) fn open_resume_for_with_control(
        options: &Options,
        namespace: &str,
        storage_namespace: &str,
        prices: Option<Arc<HistoricalPrices>>,
        checkpoint: Option<&str>,
        control: ProgressControl,
    ) -> rusqlite::Result<Option<Self>> {
        let Some(saved) = checkpoint.map(decode_checkpoint).transpose()? else {
            return Ok(None);
        };
        // A completed cursor needs fresh native admission before its next
        // delta can be chosen. Only unfinished drains can postpone admission.
        if saved.repricing.is_some()
            || !matches!(
                saved.cursor,
                Cursor::Inventory { .. } | Cursor::WarehouseDelta { .. }
            )
        {
            return Ok(None);
        }
        let index = events::EventCache::path(&options.cache);
        let input =
            match Self::open_snapshot(&index, options, namespace, storage_namespace, control) {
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
        let input = input
            .with_historical_prices(prices)
            .with_bounded_drain(true);
        Ok(
            (saved.warehouse_versions.as_ref() == Some(&input.versions())
                && input.resume_bounds(&saved).is_some())
            .then_some(input),
        )
    }

    fn open_snapshot(
        index: &std::path::Path,
        options: &Options,
        namespace: impl Into<String>,
        storage_namespace: &str,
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
        let (incarnation, revision, invalidated_at, through) = connection.query_row(
            &format!(
                "SELECT (SELECT value FROM meta WHERE key='incarnation'),
                        {},
                        coalesce((SELECT CAST(value AS INTEGER) FROM meta WHERE key='warehouse_analytics_invalidated_at'),0),
                        coalesce((SELECT max(source) FROM warehouse_current),0)",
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
            table: crate::pricing::snapshot(),
            options: options.clone(),
            machine,
            historical_prices: None,
            cache_unknown: CacheUnknown::open(),
            repo_cache: RefCell::new(BTreeMap::new()),
            bounded_drain: false,
            live_only: false,
        }))
    }

    pub(crate) fn with_machine_display_name(mut self, name: Option<String>) -> Self {
        self.machine_display_name = name;
        self
    }

    pub(crate) fn with_historical_prices(mut self, prices: Option<Arc<HistoricalPrices>>) -> Self {
        self.historical_prices = prices;
        self
    }

    pub(crate) fn with_bounded_drain(mut self, bounded: bool) -> Self {
        self.bounded_drain = bounded;
        self
    }

    pub(crate) fn with_live_only(mut self, live_only: bool) -> Self {
        self.live_only = live_only;
        self
    }

    pub fn repricing_pending(checkpoint: &str) -> rusqlite::Result<bool> {
        Ok(decode_checkpoint(checkpoint)?.repricing.is_some())
    }

    fn versions(&self) -> WarehouseVersions {
        WarehouseVersions {
            schema: semon_asi::schema::ASI_SCHEMA_VERSION,
            targets: semon_asi::Versions {
                transform: semon_asi::ANALYTICS_TRANSFORM_VERSION,
                rules: events::session_activity::ACTIVITY_RULES_VERSION,
                price: self.table.fingerprint.clone(),
            },
            historical_prices: self
                .historical_prices
                .as_ref()
                .map(|prices| prices.version().into()),
        }
    }

    fn resume_bounds(&self, saved: &Checkpoint) -> Option<Drain> {
        if saved.namespace != self.namespace
            || saved.incarnation != self.incarnation
            || saved.cache_receipts != self.cache_unknown.fingerprint()
            || saved.warehouse_versions.as_ref()?.schema != semon_asi::schema::ASI_SCHEMA_VERSION
        {
            return None;
        }
        let valid_revision = |revision| (self.invalidated_at..=self.revision).contains(&revision);
        let same_versions = saved.warehouse_versions.as_ref() == Some(&self.versions());
        match &saved.cursor {
            Cursor::Incremental { after } if valid_revision(*after) => Some(Drain::Delta {
                base: *after,
                through: self.revision,
                before: None,
            }),
            Cursor::WarehouseDelta {
                base,
                through,
                after_owner,
                after_ts,
            } if valid_revision(*base)
                && *through <= self.revision
                && *after_owner <= self.through =>
            {
                let before = after_ts
                    .filter(|_| same_versions)
                    .map(|ts| (ts, *after_owner));
                Some(Drain::Delta {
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
            } if same_versions
                && valid_revision(*snapshot)
                && (self.bounded_drain || *snapshot == self.revision) =>
            {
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
                (before > 0 && before <= ceiling && ceiling <= self.through).then_some(
                    Drain::Inventory {
                        snapshot: *snapshot,
                        ceiling,
                        before: Some((before, *last_ts)),
                    },
                )
            }
            _ => None,
        }
    }

    fn inventory(
        &self,
        before: Option<i64>,
        ceiling: i64,
        limit: i64,
    ) -> rusqlite::Result<Vec<Owner>> {
        self.inventory_page(
            ceiling,
            before.map(|source| (source, None)),
            false,
            limit,
            |_| true,
        )
    }

    fn inventory_page(
        &self,
        ceiling: i64,
        before: Option<(i64, Option<i64>)>,
        newest_first: bool,
        limit: i64,
        mut eligible: impl FnMut(&Owner) -> bool,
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
                    coalesce(d.last_ts,0)
             FROM dim_session d
             LEFT JOIN fact_session_observation header ON header.source=d.source
                 AND header.pos=-1 AND header.block=0 AND header.kind='header' AND header.occurrence=0
             WHERE d.source<=?2 AND d.source=({CANONICAL_OWNER})
                 AND (?3 IS NULL OR (coalesce(d.last_ts,0),d.source)<(?3,?4))
             ORDER BY {order}",
        ))?;
        let rows = statement.query_map(
            params![self.storage_namespace.binding(), upper, last_ts, cursor],
            Owner::from_row,
        )?;
        let mut owners = Vec::new();
        for row in rows {
            let owner = row?;
            if eligible(&owner) {
                owners.push(owner);
                if owners.len() as i64 >= limit {
                    break;
                }
            }
        }
        Ok(owners)
    }

    fn delta(
        &self,
        base: i64,
        through: i64,
        before: Option<(i64, i64)>,
        limit: i64,
    ) -> rusqlite::Result<Vec<Owner>> {
        if base == through {
            return Ok(Vec::new());
        }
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
                    limit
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
        self.read_for_publication(checkpoint, budget, 0, &HashMap::new())
    }

    fn read_for_publication(
        &mut self,
        checkpoint: Option<&str>,
        budget: InputBudget,
        generation: u64,
        live: &HashMap<String, i64>,
    ) -> rusqlite::Result<AdmittedBatch> {
        if budget.max_sessions == 0 || budget.max_steps == 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let generation = i64::try_from(generation).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let saved = checkpoint.map(decode_checkpoint).transpose()?;
        let mut drain = saved
            .as_ref()
            .and_then(|saved| self.resume_bounds(saved))
            .unwrap_or(Drain::Inventory {
                snapshot: self.revision,
                ceiling: self.through,
                before: None,
            });
        let versions = self.versions();
        let mut repricing = saved.as_ref().and_then(|saved| match drain {
            Drain::Delta { .. } if saved.warehouse_versions.as_ref() != Some(&versions) => {
                Some(Repricing {
                    generation,
                    ceiling: self.through,
                    before: None,
                })
            }
            Drain::Delta { .. } => saved.repricing,
            _ => None,
        });
        if let Some(repricing) = repricing
            && (!(0..=generation).contains(&repricing.generation)
                || !(0..=self.through).contains(&repricing.ceiling)
                || repricing
                    .before
                    .is_some_and(|before| !(1..=repricing.ceiling).contains(&before)))
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let limit =
            i64::try_from(budget.max_sessions).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let page_size = limit.saturating_add(1);
        let owners = match drain {
            Drain::Inventory {
                ceiling, before, ..
            } => {
                let newest_first = before.is_none_or(|(_, ts)| ts.is_some());
                self.inventory_page(ceiling, before, newest_first, page_size, |_| true)?
            }
            Drain::Delta {
                base,
                through,
                before,
            } => {
                let owners = self.delta(base, through, before, page_size)?;
                if let Some(repricing) = repricing
                    .filter(|_| !self.live_only && owners.is_empty() && through == self.revision)
                {
                    drain = Drain::Repricing(repricing);
                    self.inventory_page(
                        repricing.ceiling,
                        repricing.before.map(|source| (source, None)),
                        false,
                        page_size,
                        |owner| {
                            live.get(&owner.uid(&self.namespace))
                                .is_none_or(|published| *published <= repricing.generation)
                        },
                    )?
                } else {
                    owners
                }
            }
            Drain::Repricing(_) => unreachable!(),
        };
        let mut changes = Vec::new();
        let mut after_owner = None;
        let mut visited = 0;
        let mut steps = 0usize;
        for owner in owners.iter().take(budget.max_sessions) {
            self.control.check_sqlite()?;
            let uid = owner.uid(&self.namespace);
            match self.read_session(owner, uid.clone())? {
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
        if finished && matches!(drain, Drain::Inventory { .. } | Drain::Repricing(_)) {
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
                }
            }
            Drain::Repricing(mut progress) => {
                progress.before = after_owner.map(|owner| owner.source);
                repricing = (!finished).then_some(progress);
                Cursor::Incremental {
                    after: self.revision,
                }
            }
        };
        let complete = finished
            && matches!(cursor, Cursor::Incremental { after } if after == self.revision)
            && (self.live_only || repricing.is_none());
        let checkpoint = encode_checkpoint(&Checkpoint {
            namespace: self.namespace.clone(),
            incarnation: self.incarnation.clone(),
            cache_receipts: self.cache_unknown.fingerprint().into(),
            warehouse_versions: Some(versions),
            repricing,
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
                    && (self.cache_unknown.contains(&member.native_id, message)
                        || (member.native_id != owner.native_id
                            && self.cache_unknown.contains(&owner.native_id, message)))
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
        let projection = inputs.derive(owner.native_id.clone(), &shared, self.table.clone());
        let price_version = projection.activity.pricing_fingerprint.clone();
        let prices = decode_prices(&projection.pricing_snapshot, &price_version)?;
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
            price_version,
            generation: &generation,
            steps: projection.activity.steps,
            facts: projection.facts,
            compactions,
            prices,
            session_usage,
        })?;
        if let Some(session) = &mut result {
            session.derivation.index_incarnation = Some(self.incarnation.clone());
            if let Some(prices) = &self.historical_prices {
                prices
                    .apply(session)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            }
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
