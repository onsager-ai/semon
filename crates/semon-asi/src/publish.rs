//! One atomic origin publication cycle.
//!
//! The input has already admitted a complete session generation. This
//! module only projects that evidence, retains frozen rows, and hands one
//! [`crate::store::Update`] to the generation store.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use arrow::array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int64Array, ListArray, StringArray,
    TimestampMillisecondArray,
};
use arrow::datatypes::Int64Type;
use arrow::record_batch::RecordBatch;
use sha2::{Digest, Sha256};

use crate::error::Error;
use crate::input::{
    ANALYTICS_TRANSFORM_VERSION, AdmittedBatch, AnalyticsInput, InputBudget, SessionChange,
    encode_component,
};
use crate::parquet_io::read_batches;
use crate::projection::{Cell, Row, project};
use crate::schema::{Column, Kind, TABLES, Table, Type};
use crate::store::{
    Clock, SessionPublishWork, SourceCheckpoints, SourceMissing, SourceState, Store,
    T3SnapshotCheckpoint, TableBatch, Update, Versions,
};

mod antigravity;
pub use antigravity::publish_received_antigravity;

const IDLE_CHECKPOINT_INTERVAL_MS: i64 = 60_000;

/// The error from reading an input or writing its projected generation.
#[derive(Debug)]
pub enum PublishError<E> {
    Input(E),
    Store(Error),
}

impl<E: std::fmt::Display> std::fmt::Display for PublishError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Input(error) => write!(f, "analytics input: {error}"),
            Self::Store(error) => error.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PublishError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Input(error) => Some(error),
            Self::Store(error) => Some(error),
        }
    }
}

/// Result of publishing one input chunk. Call again while incomplete, using
/// the next checkpoint already committed in the store manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishProgress {
    pub generation: u64,
    pub complete: bool,
    pub committed_batch: bool,
}

/// Publishes one coherent input batch as one store generation.
///
/// `versions` are the writer's current targets. They are manifest metadata,
/// not a claim that every retained session has those recorded versions. The
/// transform target is always the current pure projection version. A
/// `ReplaceNamespace` batch marks prior live sessions absent from its complete
/// namespace UID inventory source-missing; it retains their facts. A complete,
/// unchanged chunk reuses the current generation when the durable outbox is idle.
/// The caller controls draining/yielding and the 2 s cadence.
pub fn publish_cycle<C: Clock, I: AnalyticsInput>(
    store: &mut Store<C>,
    input: &mut I,
    namespace: &str,
    mut versions: Versions,
    budget: InputBudget,
) -> std::result::Result<PublishProgress, PublishError<I::Error>> {
    versions.transform = ANALYTICS_TRANSFORM_VERSION;
    let checkpoint = store
        .manifest()
        .checkpoints
        .get(namespace)
        .map(String::as_str);
    let started = Instant::now();
    let batch = input.read_admitted(checkpoint, budget);
    store.record_session_publish_work(SessionPublishWork {
        input_read_time: started.elapsed(),
        input_changes: batch.as_ref().map_or(0, |batch| batch.changes.len()),
        ..Default::default()
    });
    let batch = batch.map_err(PublishError::Input)?;
    if batch.namespace != namespace {
        return Err(PublishError::Store(Error::invalid(
            "input returned a batch for another namespace",
        )));
    }
    let complete = batch.complete;
    let incremental = matches!(
        batch.reconciliation,
        crate::input::Reconciliation::Incremental
    );
    let committed_batch = !batch.changes.is_empty() || !incremental;
    let unchanged = complete
        && !committed_batch
        && checkpoint == Some(batch.checkpoint.as_str())
        && versions == store.manifest().versions;
    let generation = if unchanged {
        // Native input can be idle while the durable outbox still has labels.
        let mut tables = Vec::new();
        append_machine_rename(store, namespace, input.machine_display_name(), &mut tables)
            .map_err(PublishError::Store)?;
        let durable_revision =
            crate::durable::append_export(store, &mut tables).map_err(PublishError::Store)?;
        let source_checkpoints = session_checkpoints(store, &batch, false);
        if tables.is_empty()
            && durable_revision == store.manifest().durable_revision
            && !store.origin_identity_changed()
        {
            store
                .refresh_source_checkpoints(source_checkpoints)
                .map_err(PublishError::Store)?;
            store.sync_rollups().map_err(PublishError::Store)?
        } else {
            store
                .publish(&Update {
                    tables,
                    durable_revision,
                    versions,
                    source_checkpoints,
                    ..Update::default()
                })
                .map_err(PublishError::Store)?
        }
    } else {
        let mut update =
            update_for_batch(store, batch, versions, false).map_err(PublishError::Store)?;
        append_machine_rename(
            store,
            namespace,
            input.machine_display_name(),
            &mut update.tables,
        )
        .map_err(PublishError::Store)?;
        store.publish(&update).map_err(PublishError::Store)?
    };
    Ok(PublishProgress {
        generation,
        complete,
        committed_batch,
    })
}

fn session_checkpoints<C: Clock>(
    store: &Store<C>,
    batch: &AdmittedBatch,
    managed_antigravity: bool,
) -> SourceCheckpoints {
    let now = store.now_ms();
    let mut updates = BTreeMap::<String, Option<i64>>::new();
    for change in &batch.changes {
        let (source, event_at) = match change {
            SessionChange::Admitted(session) => {
                let event_at = [
                    session.last_event_at_ms,
                    session.session.started_at,
                    session.session.ended_at,
                ]
                .into_iter()
                .chain(session.steps.iter().map(|step| step.timestamp))
                .chain(session.compactions.iter().map(|item| item.timestamp))
                .flatten()
                .max();
                (session.session.harness.as_str(), event_at)
            }
            SessionChange::Pending { session_uid }
            | SessionChange::SourceMissing { session_uid, .. }
            | SessionChange::SourceRestored { session_uid }
            | SessionChange::Removed { session_uid } => {
                let Some(source) = uid_source(session_uid) else {
                    continue;
                };
                (source, None)
            }
        };
        let entry = updates.entry(source.to_ascii_lowercase()).or_default();
        *entry = (*entry).max(event_at);
    }
    let namespace = &batch.namespace;
    let previous = store.manifest().source_checkpoints.get(namespace);
    let mut sources = BTreeMap::new();
    if !managed_antigravity {
        if let Some(previous) = previous {
            sources.extend(
                previous
                    .iter()
                    .filter(|(source, _)| source.as_str() != "t3")
                    .map(|(source, checkpoint)| (source.clone(), checkpoint.clone())),
            );
        }
        if previous.is_none() && store.manifest().checkpoints.contains_key(namespace) {
            // An idle first pass on an existing v9 store can recover harness
            // keys from the already open live map, even without a new batch.
            for uid in store.live_map().keys() {
                if uid.split_once('/').is_some_and(|(key, _)| key == namespace)
                    && let Some(source) = uid_source(uid)
                {
                    sources.entry(source.to_owned()).or_default();
                }
            }
        }
    }
    let pending = u64::from(!batch.complete);
    for (source, event_at) in &updates {
        let checkpoint = sources.entry(source.clone()).or_insert_with(|| {
            previous
                .and_then(|sources| sources.get(source))
                .cloned()
                .unwrap_or_default()
        });
        if managed_antigravity {
            let state = checkpoint.state;
            checkpoint.observe(*event_at, now, checkpoint.pending_backlog);
            checkpoint.state = state;
        } else {
            checkpoint.observe(*event_at, now, pending);
        }
    }
    // The cursor covers the whole origin. Until it drains, any known harness
    // may still have work. Idle checks refresh on a one-minute cadence.
    for (source, checkpoint) in &mut sources {
        if updates.contains_key(source) {
            continue;
        }
        if batch.complete
            && (checkpoint.pending_backlog > 0
                || checkpoint.state != SourceState::Healthy
                || checkpoint
                    .last_ingested_at_ms
                    .is_none_or(|stamp| now.saturating_sub(stamp) >= IDLE_CHECKPOINT_INTERVAL_MS))
        {
            checkpoint.observe(None, now, 0);
        } else {
            checkpoint.pending_backlog = pending;
        }
    }
    if sources.is_empty() {
        BTreeMap::new()
    } else {
        BTreeMap::from([(namespace.clone(), sources)])
    }
}

fn uid_source(uid: &str) -> Option<&str> {
    let (_, source_and_session) = uid.split_once('/')?;
    let (source, _) = source_and_session.split_once('/')?;
    Some(source)
}

/// Publish the complete origin-local managed Antigravity snapshot under the
/// same writer lock as the warehouse. Its inventory and journal are separate
/// from the Index's native log inventory.
pub fn publish_managed_antigravity<C: Clock>(
    store: &mut Store<C>,
    namespace: &str,
    sessions: Vec<crate::input::AdmittedSession>,
    mut versions: Versions,
) -> crate::Result<u64> {
    let prefix = format!("{}/antigravity/", encode_component(namespace));
    let mut session_uids = BTreeSet::new();
    let mut changes = Vec::new();
    for session in sessions {
        let uid = &session.session_uid;
        if !uid.starts_with(&prefix) || session.managed_antigravity.is_none() {
            return Err(Error::invalid(
                "not a managed Antigravity session for this origin",
            ));
        }
        session_uids.insert(uid.clone());
        changes.push(SessionChange::SourceRestored {
            session_uid: uid.clone(),
        });
        changes.push(SessionChange::Admitted(Box::new(session)));
    }
    versions.transform = ANALYTICS_TRANSFORM_VERSION;
    let batch = crate::input::AdmittedBatch {
        namespace: namespace.to_owned(),
        checkpoint: String::new(),
        complete: true,
        reconciliation: crate::input::Reconciliation::ReplaceNamespace { session_uids },
        changes,
    };
    let update = update_for_batch(store, batch, versions, true)?;
    store.publish(&update)
}

/// Replace one machine's T3 observations in a single generation. An empty
/// snapshot still records source coverage and clears that machine's old facts.
pub fn publish_t3_snapshot<C: Clock>(
    store: &mut Store<C>,
    machine: &str,
    enrollment_id: Option<&str>,
    snapshot: crate::projection::t3::Snapshot,
    mut versions: Versions,
) -> crate::Result<u64> {
    if !snapshot.lineage.is_valid(&snapshot.threads, &snapshot.runs) {
        return Err(Error::invalid("invalid T3 delegation lineage"));
    }
    versions.transform = ANALYTICS_TRANSFORM_VERSION;
    // Only include observations projected into the warehouse in this digest.
    use crate::projection::t3::{InteractionHour, Lineage, Run, Thread, Wait};

    #[derive(serde::Serialize)]
    struct Projected<'a> {
        threads: &'a [Thread],
        interactions: &'a [InteractionHour],
        waits: &'a [Wait],
        runs: &'a [Run],
        runs_truncated: bool,
        lineage: &'a Lineage,
    }

    let projected = Projected {
        threads: &snapshot.threads,
        interactions: &snapshot.interactions,
        waits: &snapshot.waits,
        runs: &snapshot.runs,
        runs_truncated: snapshot.runs_truncated,
        lineage: &snapshot.lineage,
    };
    let checkpoint = T3SnapshotCheckpoint {
        enrollment_id: enrollment_id.map(str::to_owned),
        sha256: hex::encode(Sha256::digest(serde_json::to_vec(&projected)?)),
    };
    let now = store.now_ms();
    let event_at = snapshot
        .threads
        .iter()
        .map(|thread| thread.created_at.max(thread.updated_at))
        .chain(snapshot.interactions.iter().map(|hour| hour.latest_at))
        .chain(snapshot.waits.iter().flat_map(|wait| {
            [Some(wait.issued_at), wait.resolved_at]
                .into_iter()
                .flatten()
        }))
        .chain(snapshot.runs.iter().flat_map(|run| {
            [Some(run.requested_at), run.started_at, run.completed_at]
                .into_iter()
                .flatten()
        }))
        .chain(
            snapshot
                .wb_messages
                .iter()
                .map(|message| message.observed_at),
        )
        .chain(
            snapshot
                .eta_extracts
                .iter()
                .map(|extract| extract.observed_at),
        )
        .chain(snapshot.prompt_triage.iter().map(|entry| entry.observed_at))
        .chain(snapshot.lineage.dispatches.iter().map(|row| row.updated_at))
        .max();
    let unchanged = if let Some(previous) = store.manifest().t3_snapshots.get(machine) {
        if previous.enrollment_id != checkpoint.enrollment_id {
            return Err(Error::invalid(format!(
                "T3 machine key {machine} belongs to another source"
            )));
        }
        previous == &checkpoint && !store.origin_identity_changed()
    } else {
        false
    };
    if crate::t3_storage::needs_upgrade(store.manifest()) {
        store.sync_rollups()?;
    }
    let mut source = store
        .manifest()
        .source_checkpoints
        .get(machine)
        .and_then(|sources| sources.get("t3"))
        .cloned()
        .unwrap_or_default();
    if unchanged
        && event_at <= source.last_event_at_ms
        && source.pending_backlog == 0
        && source.state == SourceState::Healthy
        && source
            .last_ingested_at_ms
            .is_some_and(|stamp| now.saturating_sub(stamp) < IDLE_CHECKPOINT_INTERVAL_MS)
    {
        return Ok(store.manifest().generation);
    }
    source.observe(event_at, now, 0);
    let source_checkpoints = BTreeMap::from([(
        machine.to_owned(),
        BTreeMap::from([("t3".to_owned(), source)]),
    )]);
    if unchanged {
        store.refresh_source_checkpoints(source_checkpoints)?;
        return Ok(store.manifest().generation);
    }
    store.publish_t3(
        machine,
        checkpoint,
        crate::projection::t3::project(machine, snapshot, now),
        source_checkpoints,
        versions,
    )
}

fn update_for_batch<C: Clock>(
    store: &Store<C>,
    batch: crate::input::AdmittedBatch,
    versions: Versions,
    managed_antigravity: bool,
) -> crate::Result<Update> {
    let source_checkpoints = session_checkpoints(store, &batch, managed_antigravity);
    let mut facts = BTreeMap::<&'static str, Vec<Row>>::new();
    let mut dimensions = BTreeMap::<&'static str, Vec<Row>>::new();
    let mut provenance = BTreeMap::new();
    let mut touched = BTreeSet::new();
    let mut removed = BTreeSet::new();
    let mut source_missing = BTreeMap::new();
    let mut source_restored = BTreeSet::new();
    let mut currently_missing = store.manifest().source_missing.keys().cloned().collect();

    // ReplaceNamespace is a complete input inventory, but only an explicit
    // Removed change authorizes dropping already-published facts.
    for change in batch.changes {
        match change {
            SessionChange::Admitted(session) => {
                if !touched.insert(session.session_uid.clone()) {
                    return Err(Error::invalid("input admits a session more than once"));
                }
                let projected = project(&session)?;
                provenance.insert(
                    session.session_uid.clone(),
                    crate::provenance::Provenance {
                        source_witness: session.source_witness.clone(),
                        derivation: session.derivation.clone(),
                        versions: session.versions.clone(),
                        projected_at: store.now_ms(),
                    },
                );
                for (name, rows) in projected.tables {
                    let table = crate::schema::table(name).ok_or_else(|| {
                        Error::invalid(format!("unknown projection table {name}"))
                    })?;
                    match table.kind {
                        Kind::Session => facts.entry(name).or_default().extend(rows),
                        Kind::Dimension => dimensions.entry(name).or_default().extend(rows),
                        Kind::Append | Kind::OriginSnapshot => {}
                    }
                }
            }
            SessionChange::Pending { .. } => {}
            SessionChange::SourceMissing {
                session_uid,
                retained_at_origin: _,
            } => {
                mark_source_missing(
                    store,
                    &session_uid,
                    &mut currently_missing,
                    &mut source_missing,
                    &mut source_restored,
                );
            }
            SessionChange::SourceRestored { session_uid } => {
                currently_missing.remove(&session_uid);
                source_missing.remove(&session_uid);
                source_restored.insert(session_uid);
            }
            SessionChange::Removed { session_uid } => {
                removed.insert(session_uid);
            }
        }
    }

    if touched.iter().any(|session| removed.contains(session)) {
        return Err(Error::invalid("input both admits and removes a session"));
    }
    for session in &removed {
        source_missing.remove(session);
        source_restored.remove(session);
    }

    if let crate::input::Reconciliation::ReplaceNamespace { session_uids } = batch.reconciliation {
        let namespace_prefix = format!("{}/", encode_component(&batch.namespace));
        let managed_prefix = format!("{namespace_prefix}antigravity/");
        for session_uid in store.live_map().keys() {
            if session_uid.starts_with(&namespace_prefix)
                && session_uid.starts_with(&managed_prefix) == managed_antigravity
                && !session_uids.contains(session_uid)
                && !removed.contains(session_uid)
            {
                mark_source_missing(
                    store,
                    session_uid,
                    &mut currently_missing,
                    &mut source_missing,
                    &mut source_restored,
                );
            }
        }
    }

    let mut tables = dimension_updates(store, &dimensions)?;
    for table in TABLES {
        if table.kind == Kind::Session
            && let Some(rows) = facts.remove(table.name)
        {
            tables.push(TableBatch {
                table,
                batch: rows_to_batch(table, &rows)?,
            });
        }
    }
    let mut checkpoints = BTreeMap::new();
    if !managed_antigravity {
        checkpoints.insert(batch.namespace, batch.checkpoint);
    }
    let durable_revision = crate::durable::append_export(store, &mut tables)?;
    Ok(Update {
        tables,
        provenance,
        touched_sessions: touched.into_iter().collect(),
        removed_sessions: removed.into_iter().collect(),
        source_missing,
        source_restored: source_restored.into_iter().collect(),
        checkpoints,
        source_checkpoints,
        durable_revision,
        versions,
    })
}

fn mark_source_missing<C: Clock>(
    store: &Store<C>,
    session_uid: &str,
    currently_missing: &mut BTreeSet<String>,
    source_missing: &mut BTreeMap<String, SourceMissing>,
    source_restored: &mut BTreeSet<String>,
) {
    if store.live_map().contains_key(session_uid)
        && currently_missing.insert(session_uid.to_owned())
    {
        source_restored.remove(session_uid);
        source_missing.insert(
            session_uid.to_owned(),
            SourceMissing {
                detected_at: store.now_ms(),
            },
        );
    }
}

fn dimension_updates<C: Clock>(
    store: &Store<C>,
    additions: &BTreeMap<&'static str, Vec<Row>>,
) -> crate::Result<Vec<TableBatch>> {
    let mut updates = Vec::new();
    for table in TABLES.iter().filter(|table| table.kind == Kind::Dimension) {
        let Some(additions) = additions.get(table.name) else {
            continue;
        };
        let current = stored_rows(store, table)?;
        let complete = merge_dimension_rows(table, current.clone(), additions.clone())?;
        if complete != current {
            updates.push(TableBatch {
                table,
                batch: rows_to_batch(table, &complete)?,
            });
        }
    }
    Ok(updates)
}

// A host label can change while every admitted session stays current.
fn append_machine_rename<C: Clock>(
    store: &Store<C>,
    namespace: &str,
    name: Option<&str>,
    tables: &mut Vec<TableBatch>,
) -> crate::Result<()> {
    let Some(name) = name else { return Ok(()) };
    let table = &crate::schema::DIM_MACHINE;
    if tables.iter().any(|batch| batch.table.name == table.name) {
        return Ok(());
    }
    let mut rows = stored_rows(store, table)?;
    let key = Cell::Text(Some(namespace.to_owned()));
    let display_name = Cell::Text(Some(name.to_owned()));
    if let Some(row) = rows
        .iter_mut()
        .find(|row| row.get("machine_key") == Some(&key))
        && row.get("display_name") != Some(&display_name)
    {
        row.insert("display_name", display_name);
        tables.push(TableBatch {
            table,
            batch: rows_to_batch(table, &rows)?,
        });
    }
    Ok(())
}

fn stored_rows<C: Clock>(store: &Store<C>, table: &'static Table) -> crate::Result<Vec<Row>> {
    let mut rows = Vec::new();
    for file in store.manifest().files_of(table.name) {
        for batch in read_batches(&store.analytics_dir().join(&file.path), None)? {
            rows.extend(batch_to_rows(table, &batch)?);
        }
    }
    Ok(rows)
}

fn merge_dimension_rows(
    table: &Table,
    mut rows: Vec<Row>,
    additions: Vec<Row>,
) -> crate::Result<Vec<Row>> {
    for row in deduplicate_dimension_rows(table, additions)? {
        match dimension_row_position(table, &rows, &row)? {
            Some(index) if rows[index] == row => {}
            Some(index)
                if table.name == "dim_model"
                    && crate::projection::collapse_model_provider(&mut rows[index], &row) => {}
            Some(index) => rows[index] = row,
            None => rows.push(row),
        }
    }
    Ok(rows)
}

fn deduplicate_dimension_rows(table: &Table, rows: Vec<Row>) -> crate::Result<Vec<Row>> {
    let mut unique = Vec::new();
    for row in rows {
        match dimension_row_position(table, &unique, &row)? {
            Some(index) if unique[index] == row => {}
            Some(index)
                if table.name == "dim_model"
                    && crate::projection::collapse_model_provider(&mut unique[index], &row) => {}
            Some(_) => {
                return Err(Error::invalid(format!(
                    "conflicting {} dimension rows in one input batch",
                    table.name
                )));
            }
            None => unique.push(row),
        }
    }
    Ok(unique)
}

fn dimension_row_position(
    table: &Table,
    rows: &[Row],
    candidate: &Row,
) -> crate::Result<Option<usize>> {
    let key = candidate
        .get(table.columns[0].name)
        .ok_or_else(|| Error::invalid(format!("missing {} key", table.name)))?;
    Ok(rows
        .iter()
        .position(|row| row.get(table.columns[0].name) == Some(key)))
}

/// Align independently dated selectors before DuckDB pivots the catalog.
pub(crate) fn price_batch(
    version: &str,
    rates: &[crate::input::Price],
) -> crate::Result<RecordBatch> {
    use crate::input::Price;
    use crate::schema::DIM_PRICE;
    if version.is_empty() {
        return Err(Error::invalid("empty price version"));
    }
    let mut models = BTreeMap::<_, Vec<&Price>>::new();
    for rate in rates {
        if rate.price_version != version
            || rate.valid_to.is_some_and(|end| end <= rate.valid_from)
            || !rate.usd_per_unit.is_finite()
            || rate.usd_per_unit < 0.0
        {
            return Err(Error::invalid(
                "invalid price catalog version, interval, or amount",
            ));
        }
        models
            .entry((&rate.provider, &rate.model, &rate.service_tier))
            .or_default()
            .push(rate);
    }
    let mut rows = Vec::new();
    for rates in models.values() {
        let endpoints: BTreeSet<_> = rates
            .iter()
            .flat_map(|rate| std::iter::once(rate.valid_from).chain(rate.valid_to))
            .collect();
        let mut endpoints = endpoints.into_iter().peekable();
        while let Some(from) = endpoints.next() {
            let mut selectors = std::collections::HashSet::new();
            for rate in rates.iter().copied().filter(|rate| {
                rate.valid_from <= from && rate.valid_to.is_none_or(|end| from < end)
            }) {
                if !selectors.insert((
                    rate.rate_kind,
                    &rate.tier,
                    &rate.speed,
                    rate.threshold_tokens,
                )) {
                    return Err(Error::invalid("overlapping rates for one price selector"));
                }
                let mut row = crate::projection::price_row(rate)?;
                row.insert("valid_from", Cell::Timestamp(Some(from)));
                row.insert("valid_to", Cell::Timestamp(endpoints.peek().copied()));
                crate::projection::validate(DIM_PRICE.name, &row)?;
                rows.push(row);
            }
        }
    }
    rows_to_batch(&DIM_PRICE, &rows)
}

pub(crate) fn override_batch(
    overrides: &[crate::historical_prices::PriceOverrideRow],
) -> crate::Result<RecordBatch> {
    use crate::schema::DIM_PRICE_OVERRIDE;
    let mut keys = std::collections::HashSet::new();
    let mut rows = Vec::with_capacity(overrides.len());
    for entry in overrides {
        if !keys.insert((&entry.step_uid, &entry.evidence_sha256)) {
            return Err(Error::invalid("duplicate custody price override"));
        }
        let row = crate::projection::price_override_row(entry);
        crate::projection::validate(DIM_PRICE_OVERRIDE.name, &row)?;
        rows.push(row);
    }
    rows_to_batch(&DIM_PRICE_OVERRIDE, &rows)
}

pub(crate) fn rows_to_batch(table: &'static Table, rows: &[Row]) -> crate::Result<RecordBatch> {
    let columns: crate::Result<Vec<ArrayRef>> = table
        .columns
        .iter()
        .map(|column| {
            let cells: crate::Result<Vec<&Cell>> = rows
                .iter()
                .map(|row| {
                    row.get(column.name).ok_or_else(|| {
                        Error::invalid(format!("missing {}.{}", table.name, column.name))
                    })
                })
                .collect();
            cells_to_array(column.data_type, cells?)
        })
        .collect();
    Ok(RecordBatch::try_new(
        Arc::new(table.arrow_schema()),
        columns?,
    )?)
}

fn cells_to_array(data_type: Type, cells: Vec<&Cell>) -> crate::Result<ArrayRef> {
    match data_type {
        Type::Text => Ok(Arc::new(StringArray::from_iter(
            cells
                .into_iter()
                .map(|cell| match cell {
                    Cell::Text(value) => Ok(value.as_deref()),
                    _ => Err(Error::invalid("projection cell has the wrong type")),
                })
                .collect::<crate::Result<Vec<_>>>()?,
        ))),
        Type::Integer => Ok(Arc::new(Int64Array::from(
            cells
                .into_iter()
                .map(|cell| match cell {
                    Cell::Integer(value) => Ok(*value),
                    _ => Err(Error::invalid("projection cell has the wrong type")),
                })
                .collect::<crate::Result<Vec<_>>>()?,
        ))),
        Type::Float => Ok(Arc::new(Float64Array::from(
            cells
                .into_iter()
                .map(|cell| match cell {
                    Cell::Float(value) => Ok(*value),
                    _ => Err(Error::invalid("projection cell has the wrong type")),
                })
                .collect::<crate::Result<Vec<_>>>()?,
        ))),
        Type::Boolean => Ok(Arc::new(BooleanArray::from(
            cells
                .into_iter()
                .map(|cell| match cell {
                    Cell::Boolean(value) => Ok(*value),
                    _ => Err(Error::invalid("projection cell has the wrong type")),
                })
                .collect::<crate::Result<Vec<_>>>()?,
        ))),
        Type::IntegerList => Ok(Arc::new(ListArray::from_iter_primitive::<Int64Type, _, _>(
            cells
                .into_iter()
                .map(|cell| match cell {
                    Cell::IntegerList(values) => Ok(Some(values.iter().copied().map(Some))),
                    _ => Err(Error::invalid("projection cell has the wrong type")),
                })
                .collect::<crate::Result<Vec<_>>>()?,
        ))),
        Type::Timestamp => Ok(Arc::new(
            TimestampMillisecondArray::from(
                cells
                    .into_iter()
                    .map(|cell| match cell {
                        Cell::Timestamp(value) => Ok(*value),
                        _ => Err(Error::invalid("projection cell has the wrong type")),
                    })
                    .collect::<crate::Result<Vec<_>>>()?,
            )
            .with_timezone("UTC"),
        )),
    }
}

pub(crate) fn batch_to_rows(table: &'static Table, batch: &RecordBatch) -> crate::Result<Vec<Row>> {
    batch_columns_to_rows(table.name, table.columns.iter(), batch)
}

pub(crate) fn batch_columns_to_rows<'a>(
    table_name: &str,
    columns: impl Iterator<Item = &'a Column> + Clone,
    batch: &RecordBatch,
) -> crate::Result<Vec<Row>> {
    let mut rows = Vec::with_capacity(batch.num_rows());
    for index in 0..batch.num_rows() {
        let mut row = Row::new();
        for column in columns.clone() {
            let array = batch
                .column_by_name(column.name)
                .ok_or_else(|| Error::invalid(format!("missing {table_name}.{}", column.name)))?;
            let value = match column.data_type {
                Type::Text => array.as_any().downcast_ref::<StringArray>().map(|array| {
                    Cell::Text((!array.is_null(index)).then(|| array.value(index).to_owned()))
                }),
                Type::Integer => array.as_any().downcast_ref::<Int64Array>().map(|array| {
                    Cell::Integer((!array.is_null(index)).then(|| array.value(index)))
                }),
                Type::Float => array
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .map(|array| Cell::Float((!array.is_null(index)).then(|| array.value(index)))),
                Type::Boolean => array.as_any().downcast_ref::<BooleanArray>().map(|array| {
                    Cell::Boolean((!array.is_null(index)).then(|| array.value(index)))
                }),
                Type::IntegerList => array
                    .as_any()
                    .downcast_ref::<ListArray>()
                    .and_then(|array| {
                        let values = array.value(index);
                        let values = values.as_any().downcast_ref::<Int64Array>()?;
                        Some(Cell::IntegerList(values.values().to_vec()))
                    }),
                Type::Timestamp => array
                    .as_any()
                    .downcast_ref::<TimestampMillisecondArray>()
                    .map(|array| {
                        Cell::Timestamp((!array.is_null(index)).then(|| array.value(index)))
                    }),
            }
            .ok_or_else(|| Error::invalid(format!("invalid {table_name}.{} type", column.name)))?;
            row.insert(column.name, value);
        }
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::convert::Infallible;
    use std::sync::Arc;

    use super::*;
    use crate::input::{
        AdmittedBatch, AdmittedSession, BillingUsage, ContextBand, Coverage, Model, ParentMethod,
        Price, PriceUnit, RateKind, Reconciliation, RecordedVersions, Repo, Role, Session,
        SourceWitness, Status, Step, ToolCall, UNKNOWN_REPO_KEY, UsageOwner,
    };
    use crate::schema::{
        AGG_ACTIVITY_DAILY, AGG_SESSION_ACTIVITY, AGG_TASK_USAGE, AGG_USAGE_DAILY, DIM_PRICE,
        DIM_REPO, DIM_TOOL, FACT_STEP, FACT_TOOL_CALL, Kind,
    };
    use crate::store::{Fault, Store, read_live_map, read_manifest};
    use crate::testutil::{FACT_TABLES, TestClock, all_rows, live_steps, update};

    const NAMESPACE: &str = "m";

    struct QueuedInput {
        batches: VecDeque<AdmittedBatch>,
        checkpoints: Vec<Option<String>>,
        budgets: Vec<InputBudget>,
    }

    impl QueuedInput {
        fn new(batches: impl IntoIterator<Item = AdmittedBatch>) -> Self {
            Self {
                batches: batches.into_iter().collect(),
                checkpoints: Vec::new(),
                budgets: Vec::new(),
            }
        }
    }

    impl AnalyticsInput for QueuedInput {
        type Error = Infallible;

        fn read_admitted(
            &mut self,
            checkpoint: Option<&str>,
            budget: InputBudget,
        ) -> std::result::Result<AdmittedBatch, Self::Error> {
            self.checkpoints.push(checkpoint.map(str::to_owned));
            self.budgets.push(budget);
            Ok(self.batches.pop_front().expect("queued batch"))
        }
    }

    // Most tests exercise one small publication. Chunk scheduling tests call
    // the public function explicitly with their selected budget.
    fn publish_cycle<C: Clock, I: AnalyticsInput>(
        store: &mut Store<C>,
        input: &mut I,
        namespace: &str,
        versions: Versions,
    ) -> std::result::Result<u64, PublishError<I::Error>> {
        super::publish_cycle(store, input, namespace, versions, InputBudget::default())
            .map(|progress| progress.generation)
    }

    fn full_reconciliation() -> Reconciliation {
        Reconciliation::ReplaceNamespace {
            session_uids: BTreeSet::new(),
        }
    }

    fn versions() -> Versions {
        Versions {
            transform: 999,
            rules: 7,
        }
    }

    fn batch(
        checkpoint: &str,
        mut reconciliation: Reconciliation,
        changes: Vec<SessionChange>,
    ) -> AdmittedBatch {
        if let Reconciliation::ReplaceNamespace { session_uids } = &mut reconciliation {
            session_uids.extend(changes.iter().filter_map(|change| match change {
                SessionChange::Admitted(session) => Some(session.session_uid.clone()),
                SessionChange::Pending { session_uid }
                | SessionChange::SourceMissing { session_uid, .. }
                | SessionChange::SourceRestored { session_uid } => Some(session_uid.clone()),
                SessionChange::Removed { .. } => None,
            }));
        }
        AdmittedBatch {
            namespace: NAMESPACE.into(),
            checkpoint: checkpoint.into(),
            complete: true,
            reconciliation,
            changes,
        }
    }

    fn session(id: &str, step: Option<&str>, tool: &str) -> AdmittedSession {
        let uid = format!("{NAMESPACE}/codex/{id}");
        AdmittedSession {
            session_uid: uid.clone(),
            last_event_at_ms: None,
            source_witness: SourceWitness::default(),
            derivation: crate::input::Derivation::default(),
            versions: RecordedVersions {
                transform: 3,
                rules: 4,
                taxonomy: None,
                coverage: Coverage::default(),
            },
            session: Session {
                machine: NAMESPACE.into(),
                machine_display_name: None,
                harness: "codex".into(),
                native_session_id: id.into(),
                role: Role::Solo,
                parent_session_uid: None,
                parent_method: ParentMethod::None,
                lane_root_uid: None,
                repo: Repo {
                    key: format!("repo-{id}"),
                    repo_id: Some(format!("example/{id}")),
                    local_path: None,
                    display_name: id.into(),
                },
                branch: None,
                status: Status::Ended,
                started_at: Some(1_700_000_000_000),
                ended_at: Some(1_700_000_001_000),
                reported_usd: None,
            },
            managed_antigravity: None,
            steps: step
                .into_iter()
                .map(|step| Step {
                    step_uid: format!("{uid}/s/{step}"),
                    turn_uid: format!("{uid}/t/turn"),
                    model: Model {
                        key: "model".into(),
                        name: "test".into(),
                        alias: "model".into(),
                        provider: Some("openai".into()),
                    },
                    timestamp: Some(1_700_000_000_100),
                    billing: BillingUsage::default(),
                    usage_owner: UsageOwner::Exclusive,
                    context_tokens: 0,
                    context_band: ContextBand::Under50k,
                    model_ms: None,
                    tool_ms: None,
                    activity: None,
                    waste_kind: None,
                    trigger: None,
                    ok: Some(true),
                    tool_calls: vec![ToolCall {
                        ord: 0,
                        tool: tool.into(),
                        target_path: None,
                        command_tag: None,
                        ok: Some(true),
                        exit_code: Some(0),
                        tool_ms: None,
                    }],
                })
                .collect(),
            compactions: Vec::new(),
            step_coverage: if step.is_some() {
                crate::input::StepCoverage::Response
            } else {
                crate::input::StepCoverage::None
            },
            usage_coverage: if step.is_some() {
                crate::input::UsageCoverage::Response
            } else {
                crate::input::UsageCoverage::None
            },
        }
    }

    fn open(dir: &std::path::Path) -> Store<Arc<TestClock>> {
        Store::open_with_clock(dir, TestClock::new(100)).unwrap()
    }

    fn export_v5_pricing_fixture(
        bundle: &std::path::Path,
        sessions: impl IntoIterator<Item = AdmittedSession>,
        estimates: impl Fn(u64, usize) -> Option<f64>,
    ) -> crate::ExportReceipt {
        use sha2::{Digest, Sha256};
        use std::fs;

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        let identity = temporary.path().join("analytics-namespace");
        fs::write(
            &identity,
            r#"{"format":"semon-producer-1","namespace":"m","origin_incarnation":"producer"}"#,
        )
        .unwrap();
        let mut store = open(&root);
        store.bind_origin(NAMESPACE, "producer").unwrap();
        for (generation, admitted) in sessions.into_iter().enumerate() {
            let mut input = QueuedInput::new([batch(
                &generation.to_string(),
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(admitted))],
            )]);
            publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        }
        drop(store);
        crate::export_snapshot(&root, &identity, NAMESPACE, bundle).unwrap();
        let mut receipt = crate::verify_export(bundle).unwrap();
        let manifest_path = "analytics/manifest.json";
        let manifest = crate::read_manifest(bundle).unwrap().unwrap();
        let live = crate::read_live_map(bundle, &manifest).unwrap();
        let partitions = crate::store::read_partitions(bundle, &manifest).unwrap();
        let mut files: Vec<_> = crate::store::all_files(&manifest, &partitions)
            .filter(|file| file.table == FACT_STEP.name)
            .cloned()
            .collect();
        receipt
            .files
            .retain(|file| file.path == "analytics-namespace");
        for (index, file) in files.iter_mut().enumerate() {
            let path = format!("fact_step/g{}-{index}.parquet", file.generation);
            let input = bundle.join("analytics").join(&file.path);
            let live_batch = read_batches(&input, None).unwrap().remove(0);
            let data = (0..live_batch.num_rows())
                .map(|row| estimates(file.generation, row))
                .collect::<Vec<_>>();
            let schema = crate::migrate::v9_file_schema(&FACT_STEP);
            let columns = schema
                .fields()
                .iter()
                .filter(|field| field.name() != "cache_unknown")
                .map(|field| -> (&str, ArrayRef, bool) {
                    let name = field.name().as_str();
                    let values = match name {
                        "usd_est" | "input_usd" => {
                            Arc::new(Float64Array::from(data.clone())) as ArrayRef
                        }
                        "cache_read_usd" | "cache_write_usd" | "output_usd" => {
                            Arc::new(Float64Array::from(vec![None; data.len()]))
                        }
                        "price_status" => {
                            Arc::new(StringArray::from_iter_values(data.iter().map(|amount| {
                                if amount.is_some() {
                                    "priced"
                                } else {
                                    "unpriced"
                                }
                            })))
                        }
                        "price_version" => Arc::new(StringArray::from(vec!["v5"; data.len()])),
                        _ => Arc::clone(live_batch.column_by_name(name).unwrap()),
                    };
                    (name, values, field.is_nullable())
                });
            let batch = RecordBatch::try_from_iter_with_nullable(columns).unwrap();
            let written =
                crate::parquet_io::write_file(&bundle.join("analytics").join(&path), &batch)
                    .unwrap();
            if input != bundle.join("analytics").join(&path) {
                fs::remove_file(input).unwrap();
            }
            file.bytes = written.bytes;
            file.memory = written.memory;
            file.path = path;
        }
        let live_path = format!("live/g{}.parquet", manifest.generation);
        let live_batch = RecordBatch::try_from_iter([
            (
                "session_uid",
                Arc::new(StringArray::from_iter_values(live.keys())) as ArrayRef,
            ),
            (
                "_gen",
                Arc::new(Int64Array::from_iter_values(live.values().copied())),
            ),
        ])
        .unwrap();
        crate::parquet_io::write_file(&bundle.join("analytics").join(&live_path), &live_batch)
            .unwrap();
        let mut flat = serde_json::to_value(&manifest).unwrap();
        flat["schema_version"] = 5.into();
        flat["files"] = serde_json::to_value(&files).unwrap();
        flat["live_map"] = live_path.clone().into();
        fs::write(
            bundle.join(manifest_path),
            serde_json::to_vec(&flat).unwrap(),
        )
        .unwrap();
        for path in std::iter::once(manifest_path.to_owned()).chain(
            std::iter::once(live_path)
                .chain(files.into_iter().map(|file| file.path))
                .map(|file| format!("analytics/{file}")),
        ) {
            let bytes = fs::read(bundle.join(&path)).unwrap();
            receipt.files.push(crate::export::ExportFile {
                path,
                bytes: bytes.len() as u64,
                sha256: format!("{:x}", Sha256::digest(bytes)),
            });
        }
        fs::write(
            bundle.join("export.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        receipt
    }

    #[test]
    fn model_dimension_collapses_cross_harness_provider_collisions() {
        let table = crate::schema::table("dim_model").unwrap();
        let dimension = |provider: &str| {
            Row::from([
                ("model_key", Cell::Text(Some("shared-model".into()))),
                ("model", Cell::Text(Some("shared-model".into()))),
                ("provider", Cell::Text(Some(provider.into()))),
            ])
        };
        let claude = dimension("anthropic");
        let codex = dimension("openai");
        let mut expected = codex.clone();
        expected.insert("provider", Cell::Text(None));
        let batch = deduplicate_dimension_rows(table, vec![claude.clone(), codex.clone()]).unwrap();
        assert_eq!(batch, vec![expected.clone()]);
        let merged = merge_dimension_rows(table, vec![codex.clone()], vec![claude]).unwrap();
        assert_eq!(merged, vec![expected.clone()]);
        assert_eq!(
            merge_dimension_rows(table, merged, vec![codex]).unwrap(),
            vec![expected]
        );

        let mut projected = session("shared", Some("one"), "shell");
        let mut second = projected.steps[0].clone();
        second.step_uid.push_str("-other");
        second.model.provider = Some("anthropic".into());
        projected.steps.push(second);
        let rows = project(&projected).unwrap().tables;
        assert_eq!(rows["dim_model"].len(), 1);
        assert_eq!(rows["dim_model"][0]["provider"], Cell::Text(None));
    }

    #[test]
    fn historical_prices_read_only_live_v5_costs() {
        use crate::historical_prices::HistoricalPrices;
        use std::fs;

        let temporary = tempfile::tempdir().unwrap();
        let bundle = temporary.path().join("bundle");
        let mut old = session("historical", Some("priced"), "shell");
        old.steps[0].billing.input_tokens = 123;
        let mut unpriced = old.steps[0].clone();
        unpriced.step_uid = format!("{}/s/unpriced", old.session_uid);
        old.steps.push(unpriced);
        let mut dead = old.clone();
        // V10 reuses identical event rows across session generations. Change an
        // event field outside the billing evidence so both generations are written.
        dead.steps[0].ok = Some(false);
        let receipt = export_v5_pricing_fixture(&bundle, [dead, old.clone()], |generation, row| {
            (row == 0).then_some(if generation == 1 { 10.0 } else { 0.125 })
        });

        assert!(crate::verify_export(&bundle).is_err());
        assert!(HistoricalPrices::read(&bundle, NAMESPACE, "foreign").is_err());
        let restored = HistoricalPrices::read(&bundle, NAMESPACE, "producer").unwrap();
        let overrides = restored.override_rows();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].step_uid, old.steps[0].step_uid);
        assert_eq!(overrides[0].input_usd, Some(0.125));
        assert_eq!(overrides[0].usd_est, 0.125);
        assert_eq!(overrides[0].output_usd, None);
        assert_eq!(overrides[0].override_source, "custody_v5");
        assert_eq!(
            overrides[0].evidence_sha256,
            crate::historical_prices::step_evidence_sha256(
                &project(&old).unwrap().tables["fact_step"][0]
            )
            .unwrap()
        );
        let mut changed = old.clone();
        changed.steps[0].billing.input_tokens -= 1;
        let rows = project(&changed).unwrap().tables;
        assert_ne!(
            rows["fact_step"][0]["evidence_sha256"],
            Cell::Text(Some(overrides[0].evidence_sha256.clone())),
        );
        assert!(overrides[0].override_version.starts_with("custody-v5:"));

        let mut step_files = receipt
            .files
            .iter()
            .filter(|file| file.path.starts_with("analytics/fact_step/"));
        let step_file = step_files.next().unwrap();
        assert_eq!(step_files.count(), 1);
        fs::write(bundle.join(&step_file.path), b"changed").unwrap();
        assert!(HistoricalPrices::read(&bundle, NAMESPACE, "producer").is_err());
    }

    #[test]
    fn historical_prices_reject_mixed_price_statuses_for_a_live_step_uid() {
        use crate::historical_prices::HistoricalPrices;

        let temporary = tempfile::tempdir().unwrap();
        let mut old = session("historical", Some("duplicate"), "shell");
        old.steps.push(old.steps[0].clone());
        for (bundle_name, estimates) in [
            ("priced-first", [Some(0.125), None]),
            ("unpriced-first", [None, Some(0.125)]),
        ] {
            let bundle = temporary.path().join(bundle_name);
            export_v5_pricing_fixture(&bundle, [old.clone()], |_, row| estimates[row]);
            assert!(matches!(
                HistoricalPrices::read(&bundle, NAMESPACE, "producer"),
                Err(Error::Invalid(message)) if message == "duplicate live v5 step UID"
            ));
        }
    }

    fn remote_session(id: &str, local_path: &str) -> AdmittedSession {
        let mut admitted = session(id, Some("step"), "shell");
        admitted.session.repo.key = "repo-remote".into();
        admitted.session.repo.repo_id = Some("example/remote".into());
        admitted.session.repo.local_path = Some(local_path.into());
        admitted.session.repo.display_name = "remote".into();
        admitted
    }

    fn unknown_repo_session(id: &str, local_path: &str) -> AdmittedSession {
        let mut admitted = session(id, Some("step"), "shell");
        admitted.session.repo = Repo {
            key: UNKNOWN_REPO_KEY.into(),
            repo_id: None,
            local_path: Some(local_path.into()),
            display_name: "unknown".into(),
        };
        admitted
    }

    fn price(version: &str, rate_kind: RateKind, from: i64) -> Price {
        Price {
            price_version: version.into(),
            provider: "openai".into(),
            model: "model".into(),
            model_alias: "model".into(),
            rate_kind,
            tier: None,
            speed: None,
            service_tier: None,
            threshold_tokens: None,
            unit: PriceUnit::Mtok,
            usd_per_unit: 1.0,
            valid_from: from,
            valid_to: None,
            learned_at: from,
            is_proxy: false,
            rate_status: "available",
            fast_mode: "standard",
            fast_multiplier: None,
            source: "models_dev".into(),
        }
    }

    #[test]
    fn idle_incremental_input_publishes_only_when_labels_are_pending() {
        use crate::durable::{Value, Writer};

        let dir = tempfile::tempdir().unwrap();
        let unchanged_batch = batch("inc:1", Reconciliation::Incremental, Vec::new());
        let mut input = QueuedInput::new([
            unchanged_batch.clone(),
            unchanged_batch.clone(),
            unchanged_batch,
        ]);
        let mut store = open(dir.path());
        let initial_generation =
            publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(store.manifest().durable_revision, 0);
        drop(store);

        let mut writer = Writer::open(dir.path()).unwrap();
        let revision = writer
            .insert(
                "label",
                "label-1",
                BTreeMap::from([
                    ("target_type".into(), Value::Text("lane".into())),
                    ("target_uid".into(), Value::Text("lane/test".into())),
                    ("field".into(), Value::Text("activity".into())),
                    ("value".into(), Value::Text("coding".into())),
                    ("evidence_step_ids".into(), Value::Text("[]".into())),
                    ("labeler".into(), Value::Text("model:test".into())),
                    ("taxonomy_version".into(), Value::Integer(1)),
                    ("created_at".into(), Value::Integer(1)),
                ]),
            )
            .unwrap();
        assert_eq!(revision, 1);
        drop(writer);

        let mut store = open(dir.path());
        let generation = publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(generation, initial_generation + 1);
        assert_eq!(store.manifest().generation, generation);
        assert_eq!(store.manifest().durable_revision, revision);
        assert_eq!(store.manifest().checkpoints[NAMESPACE], "inc:1");
        assert_eq!(store.manifest().files_of("fact_label").count(), 1);

        let before = store.manifest().clone();
        let idle_generation = publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(idle_generation, generation);
        assert_eq!(store.manifest(), &before);
    }

    #[test]
    fn t3_checkpoint_throttles_idle_ingest_and_records_new_message_time() {
        use crate::projection::t3::{Snapshot, WbMessage};

        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(100);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        let mut snapshot = Snapshot::default();
        let generation =
            publish_t3_snapshot(&mut store, "machine", None, snapshot.clone(), versions()).unwrap();
        let initial = store.manifest().clone();
        assert_eq!(
            initial.source_checkpoints["machine"]["t3"].last_ingested_at_ms,
            Some(100)
        );

        clock.advance(IDLE_CHECKPOINT_INTERVAL_MS - 1);
        assert_eq!(
            publish_t3_snapshot(&mut store, "machine", None, snapshot.clone(), versions()).unwrap(),
            generation
        );
        assert_eq!(store.manifest(), &initial);

        clock.advance(1);
        assert_eq!(
            publish_t3_snapshot(&mut store, "machine", None, snapshot.clone(), versions()).unwrap(),
            generation
        );
        let published = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(
            published.source_checkpoints["machine"]["t3"].last_ingested_at_ms,
            Some(clock.now_ms())
        );

        clock.advance(1);
        snapshot.wb_messages.push(WbMessage {
            message_id: "message".into(),
            thread_id: "thread".into(),
            observed_at: clock.now_ms(),
            kind: "handoff".into(),
            wb_id: None,
            re: None,
            from_env: None,
            from_thread: None,
            sender_thread_id: None,
            footer_sent_at: None,
            eta_at: None,
            goal_id: None,
        });
        assert_eq!(
            publish_t3_snapshot(&mut store, "machine", None, snapshot, versions()).unwrap(),
            generation
        );
        let published = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(
            published.source_checkpoints["machine"]["t3"].last_event_at_ms,
            Some(clock.now_ms())
        );
    }

    #[test]
    fn partial_inventory_publishes_one_generation_and_reconciles_complete_uids_only() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(100);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        let mut seed = update(
            &[
                ("m/codex/one", 1),
                ("m/codex/two", 1),
                ("m/codex/absent", 1),
                ("other/codex/kept", 1),
            ],
            "seed",
            0,
        );
        seed.checkpoints.insert("origin".into(), "origin:1".into());
        store.publish(&seed).unwrap();
        let mut recent = session("one", Some("new"), "shell");
        recent.last_event_at_ms = Some(1_700_000_003_000);
        let mut first = batch(
            "inventory:1",
            Reconciliation::Incremental,
            vec![SessionChange::Admitted(Box::new(recent))],
        );
        first.complete = false;
        let last = batch(
            "incremental:2",
            Reconciliation::ReplaceNamespace {
                session_uids: BTreeSet::from(["m/codex/one".into(), "m/codex/two".into()]),
            },
            vec![SessionChange::Admitted(Box::new(session(
                "two",
                Some("two"),
                "git",
            )))],
        );
        let mut input = QueuedInput::new([first, last]);
        let budget = InputBudget {
            max_sessions: 1,
            max_steps: 1,
        };
        let first =
            super::publish_cycle(&mut store, &mut input, NAMESPACE, versions(), budget).unwrap();
        assert_eq!(
            first,
            PublishProgress {
                generation: 2,
                complete: false,
                committed_batch: true,
            }
        );
        assert!(store.manifest().source_missing.is_empty());
        assert_eq!(store.manifest().checkpoints[NAMESPACE], "inventory:1");
        let freshness = &store.manifest().source_checkpoints[NAMESPACE]["codex"];
        assert_eq!(freshness.pending_backlog, 1);
        assert_eq!(freshness.last_ingested_at_ms, Some(100));
        clock.advance(200);
        let last =
            super::publish_cycle(&mut store, &mut input, NAMESPACE, versions(), budget).unwrap();
        assert_eq!(
            last,
            PublishProgress {
                generation: 3,
                complete: true,
                committed_batch: true,
            }
        );
        assert_eq!(input.budgets, vec![budget, budget]);
        let freshness = &store.manifest().source_checkpoints[NAMESPACE]["codex"];
        assert_eq!(freshness.pending_backlog, 0);
        assert_eq!(freshness.last_ingested_at_ms, Some(300));
        assert_eq!(freshness.last_event_at_ms, Some(1_700_000_003_000));
        assert_eq!(input.checkpoints, vec![None, Some("inventory:1".into())]);
        assert_eq!(store.manifest().source_missing.len(), 1);
        assert_eq!(
            store.manifest().source_missing["m/codex/absent"].detected_at,
            300
        );
        assert!(store.live_map().contains_key("m/codex/absent"));
        assert!(
            !store.manifest().source_missing.contains_key("m/codex/one"),
            "a UID from an earlier chunk is still present in the final inventory"
        );
        assert!(store.live_map().contains_key("other/codex/kept"));
        assert_eq!(
            store.manifest().checkpoints["origin"],
            "origin:1",
            "checkpoints for other namespaces are retained"
        );
    }

    #[test]
    fn final_inventory_explicit_removal_does_not_mark_deleted_rows_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        store
            .publish(&update(&[("m/codex/one", 1)], "seed", 0))
            .unwrap();
        let mut input = QueuedInput::new([batch(
            "complete:1",
            full_reconciliation(),
            vec![SessionChange::Removed {
                session_uid: "m/codex/one".into(),
            }],
        )]);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert!(store.live_map().is_empty());
        assert!(store.manifest().source_missing.is_empty());
    }

    #[test]
    fn first_publication_includes_empty_sessions_and_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([batch(
            "inc:1",
            full_reconciliation(),
            vec![
                SessionChange::Admitted(Box::new(session("one", Some("old"), "shell"))),
                SessionChange::Admitted(Box::new(session("empty", None, "unused"))),
            ],
        )]);

        assert_eq!(
            publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap(),
            1
        );
        assert_eq!(input.checkpoints, vec![None]);
        assert_eq!(store.manifest().checkpoints[NAMESPACE], "inc:1");
        assert_eq!(
            store.manifest().versions.transform,
            ANALYTICS_TRANSFORM_VERSION
        );
        assert!(store.live_map().contains_key("m/codex/empty"));
        assert_eq!(live_steps(&store).len(), 1);
    }

    #[test]
    fn incremental_replaces_whole_session_and_retains_pending_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let first = session("one", Some("old"), "shell");
        let changed = session("one", Some("new"), "shell");
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(first))],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(changed))],
            ),
            batch(
                "inc:3",
                Reconciliation::Incremental,
                vec![SessionChange::Pending {
                    session_uid: "m/codex/one".into(),
                }],
            ),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(input.checkpoints[1].as_deref(), Some("inc:1"));
        assert_eq!(
            live_steps(&store),
            [("m/codex/one".into(), 2, "m/codex/one/s/new".into())]
                .into_iter()
                .collect()
        );
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(live_steps(&store).len(), 1);
        assert_eq!(store.manifest().checkpoints[NAMESPACE], "inc:3");
    }

    #[test]
    fn source_loss_restoration_and_explicit_removal_have_distinct_effects() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("s"),
                    "shell",
                )))],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![SessionChange::SourceMissing {
                    session_uid: "m/codex/one".into(),
                    retained_at_origin: true,
                }],
            ),
            batch(
                "inc:3",
                Reconciliation::Incremental,
                vec![SessionChange::SourceRestored {
                    session_uid: "m/codex/one".into(),
                }],
            ),
            batch(
                "inc:4",
                Reconciliation::Incremental,
                vec![SessionChange::Removed {
                    session_uid: "m/codex/one".into(),
                }],
            ),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let rows = live_steps(&store);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(live_steps(&store), rows);
        assert!(store.manifest().source_missing.contains_key("m/codex/one"));
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(live_steps(&store), rows);
        assert!(store.manifest().source_missing.is_empty());
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert!(store.live_map().is_empty());
        assert!(live_steps(&store).is_empty());
    }

    #[test]
    fn source_missing_keeps_its_first_detection_until_a_restore() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(100);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("step"),
                    "shell",
                )))],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![SessionChange::SourceMissing {
                    session_uid: "m/codex/one".into(),
                    retained_at_origin: true,
                }],
            ),
            batch(
                "inc:3",
                Reconciliation::Incremental,
                vec![SessionChange::SourceMissing {
                    session_uid: "m/codex/one".into(),
                    retained_at_origin: true,
                }],
            ),
            batch(
                "inc:4",
                Reconciliation::Incremental,
                vec![SessionChange::SourceRestored {
                    session_uid: "m/codex/one".into(),
                }],
            ),
            batch(
                "inc:5",
                Reconciliation::Incremental,
                vec![SessionChange::SourceMissing {
                    session_uid: "m/codex/one".into(),
                    retained_at_origin: true,
                }],
            ),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(
            store.manifest().source_missing["m/codex/one"].detected_at,
            100
        );

        clock.advance(100);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(
            store.manifest().source_missing["m/codex/one"].detected_at,
            100
        );

        clock.advance(100);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert!(store.manifest().source_missing.is_empty());

        clock.advance(100);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(
            store.manifest().source_missing["m/codex/one"].detected_at,
            400
        );
    }

    #[test]
    fn replace_namespace_marks_absent_sessions_missing_without_removal() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(100);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        store
            .publish(&update(&[("other/codex/one", 1)], "other", 0))
            .unwrap();
        let mut input = QueuedInput::new([
            batch(
                "old:1",
                full_reconciliation(),
                vec![
                    SessionChange::Admitted(Box::new(session("one", Some("old"), "shell"))),
                    SessionChange::Admitted(Box::new(session("frozen", Some("frozen"), "git"))),
                ],
            ),
            batch(
                "new:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("new"),
                    "shell",
                )))],
            ),
            batch(
                "new:2",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("newer"),
                    "shell",
                )))],
            ),
            batch(
                "inc:3",
                Reconciliation::Incremental,
                vec![
                    SessionChange::SourceRestored {
                        session_uid: "m/codex/frozen".into(),
                    },
                    SessionChange::Admitted(Box::new(session("frozen", Some("frozen"), "git"))),
                ],
            ),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert!(store.live_map().contains_key("m/codex/frozen"));
        assert!(
            live_steps(&store)
                .iter()
                .any(|(_, _, step)| step == "m/codex/frozen/s/frozen")
        );
        assert_eq!(
            store.manifest().source_missing["m/codex/frozen"].detected_at,
            100
        );
        assert!(
            !store
                .manifest()
                .source_missing
                .contains_key("other/codex/one")
        );

        clock.advance(100);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(
            store.manifest().source_missing["m/codex/frozen"].detected_at,
            100
        );

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert!(
            !store
                .manifest()
                .source_missing
                .contains_key("m/codex/frozen")
        );
    }

    #[test]
    fn replace_namespace_matches_only_its_encoded_component() {
        let namespaces = ["a/b", "a%2Fb", "a", "a b", "机器"];
        let uids: Vec<_> = namespaces
            .iter()
            .flat_map(|namespace| {
                ["present", "absent"]
                    .map(|id| format!("{}/codex/{id}", encode_component(namespace)))
            })
            .collect();
        let sessions: Vec<_> = uids.iter().map(|uid| (uid.as_str(), 1)).collect();
        for namespace in namespaces {
            let dir = tempfile::tempdir().unwrap();
            let mut store = open(dir.path());
            store.publish(&update(&sessions, "seed", 0)).unwrap();
            let before_live = store.live_map().clone();
            let before_steps = live_steps(&store);
            let prefix = encode_component(namespace);
            let mut input = QueuedInput::new([AdmittedBatch {
                namespace: namespace.into(),
                checkpoint: "new:1".into(),
                complete: true,
                reconciliation: Reconciliation::ReplaceNamespace {
                    session_uids: BTreeSet::from([format!("{prefix}/codex/present")]),
                },
                changes: vec![SessionChange::Pending {
                    session_uid: format!("{prefix}/codex/present"),
                }],
            }]);

            publish_cycle(&mut store, &mut input, namespace, versions()).unwrap();
            assert_eq!(store.live_map(), &before_live);
            assert_eq!(live_steps(&store), before_steps);
            assert_eq!(
                store
                    .manifest()
                    .source_missing
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>(),
                vec![format!("{prefix}/codex/absent")],
                "namespace {namespace:?}",
            );
            assert_eq!(store.manifest().checkpoints[namespace], "new:1");
        }
    }

    #[test]
    fn unknown_repositories_deduplicate_within_and_across_cycles() {
        for separate_cycles in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = open(dir.path());
            let one = SessionChange::Admitted(Box::new(unknown_repo_session("one", "/work/one")));
            let two = SessionChange::Admitted(Box::new(unknown_repo_session("two", "/work/two")));
            let batches = if separate_cycles {
                vec![
                    batch("inc:1", full_reconciliation(), vec![one]),
                    batch("inc:2", Reconciliation::Incremental, vec![two]),
                ]
            } else {
                vec![batch("inc:1", full_reconciliation(), vec![one, two])]
            };
            let mut input = QueuedInput::new(batches);
            publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
            let first_repo_files: Vec<_> = store.manifest().files_of("dim_repo").cloned().collect();
            if separate_cycles {
                publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
            }
            let repos = stored_rows(&store, &DIM_REPO).unwrap();
            assert_eq!(repos.len(), 1);
            assert_eq!(
                repos[0]["repo_key"],
                Cell::Text(Some(UNKNOWN_REPO_KEY.into()))
            );
            assert_eq!(repos[0]["repo_path"], Cell::Text(None));
            assert_eq!(
                store
                    .manifest()
                    .files_of("dim_repo")
                    .cloned()
                    .collect::<Vec<_>>(),
                first_repo_files,
            );
            assert_eq!(store.live_map().len(), 2);
        }
    }

    #[test]
    fn shared_local_repositories_deduplicate_within_and_across_cycles() {
        for separate_cycles in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = open(dir.path());
            // The adapter has mapped both checkouts to their shared origin path.
            let changes = ["one", "two"].map(|id| {
                let mut admitted = session(id, Some("step"), "shell");
                admitted.session.repo = Repo {
                    key: "local-base".into(),
                    repo_id: None,
                    local_path: Some("/srv/base.git".into()),
                    display_name: "local".into(),
                };
                SessionChange::Admitted(Box::new(admitted))
            });
            let batches = if separate_cycles {
                changes
                    .into_iter()
                    .enumerate()
                    .map(|(index, change)| {
                        batch(
                            &format!("inc:{index}"),
                            Reconciliation::Incremental,
                            vec![change],
                        )
                    })
                    .collect()
            } else {
                vec![batch("inc:1", full_reconciliation(), changes.into())]
            };
            let mut input = QueuedInput::new(batches);
            publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
            let first_repo_files: Vec<_> = store.manifest().files_of("dim_repo").cloned().collect();
            if separate_cycles {
                publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
            }
            let repos = stored_rows(&store, &DIM_REPO).unwrap();
            assert_eq!(repos.len(), 1);
            assert_eq!(repos[0]["repo_key"], Cell::Text(Some("local-base".into())));
            assert_eq!(
                repos[0]["repo_path"],
                Cell::Text(Some("/srv/base.git".into()))
            );
            assert_eq!(repos[0]["repo_id"], Cell::Text(None));
            assert_eq!(repos[0]["display_name"], Cell::Text(Some("local".into())));
            assert_eq!(
                store
                    .manifest()
                    .files_of("dim_repo")
                    .cloned()
                    .collect::<Vec<_>>(),
                first_repo_files,
            );
            assert_eq!(store.live_map().len(), 2);
            assert_eq!(live_steps(&store).len(), 2);
        }
    }

    #[test]
    fn rate_publication_replaces_the_catalog_and_preserves_the_session_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([batch(
            "native:1",
            full_reconciliation(),
            vec![SessionChange::Admitted(Box::new(session(
                "one",
                Some("step"),
                "tool",
            )))],
        )]);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let before = store.manifest().clone();
        let live = store.live_map().clone();

        store
            .publish_prices("A", &[price("A", RateKind::Input, 100)])
            .unwrap();
        let a_file = store
            .manifest()
            .files_of("dim_price")
            .next()
            .unwrap()
            .path
            .clone();
        let rates = [
            price("B", RateKind::Input, 100),
            price("B", RateKind::Output, 200),
        ];
        let start = std::time::Instant::now();
        store.publish_prices("B", &rates).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
        let after = store.manifest().clone();
        assert_eq!(after.active_price_version.as_deref(), Some("B"));
        assert_eq!(after.generation, before.generation + 2);
        assert_eq!(after.partitions, before.partitions);
        assert_eq!(after.checkpoints, before.checkpoints);
        assert_eq!(after.durable_revision, before.durable_revision);
        assert_eq!(&live, store.live_map());
        assert!(after.unpublished.contains_key(&a_file));
        assert_eq!(
            stored_rows(&store, &DIM_PRICE)
                .unwrap()
                .iter()
                .map(|row| (row["valid_from"].clone(), row["valid_to"].clone()))
                .collect::<Vec<_>>(),
            vec![
                (Cell::Timestamp(Some(100)), Cell::Timestamp(Some(200))),
                (Cell::Timestamp(Some(200)), Cell::Timestamp(None)),
                (Cell::Timestamp(Some(200)), Cell::Timestamp(None)),
            ],
        );

        assert_eq!(store.publish_prices("B", &[]).unwrap(), after.generation);
        assert_eq!(store.manifest(), &after);
        let conflict = [
            price("C", RateKind::Input, 100),
            price("C", RateKind::Input, 200),
        ];
        assert!(store.publish_prices("C", &conflict).is_err());
        for usd_per_unit in [f64::NAN, f64::INFINITY] {
            let mut rate = price("C", RateKind::Input, 100);
            rate.usd_per_unit = usd_per_unit;
            assert!(store.publish_prices("C", &[rate]).is_err());
        }
        assert_eq!(store.manifest(), &after);
        assert_eq!(read_manifest(dir.path()).unwrap().unwrap(), after);
    }

    #[test]
    fn provenance_changes_only_with_a_complete_admitted_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut first = session("one", Some("step"), "tool");
        first.source_witness.generation = "first".into();
        first.source_witness.sources.push(crate::input::Source {
            native_id: "native".into(),
            local_path: "/private/native.jsonl".into(),
            consumed_offset: 42,
            prefix_sha256: "abc".into(),
        });
        let uid = first.session_uid.clone();
        let mut replacement = first.clone();
        replacement.source_witness.generation = "replacement".into();
        replacement.source_witness.sources[0].consumed_offset = 84;
        let mut input = QueuedInput::new([
            batch(
                "1",
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(first.clone()))],
            ),
            batch(
                "2",
                Reconciliation::Incremental,
                vec![SessionChange::Pending {
                    session_uid: uid.clone(),
                }],
            ),
            batch(
                "3",
                Reconciliation::Incremental,
                vec![SessionChange::SourceMissing {
                    session_uid: uid.clone(),
                    retained_at_origin: true,
                }],
            ),
            batch(
                "4",
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(replacement.clone()))],
            ),
            batch(
                "5",
                Reconciliation::Incremental,
                vec![SessionChange::Removed {
                    session_uid: uid.clone(),
                }],
            ),
        ]);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let original = crate::provenance::read(dir.path(), store.manifest()).unwrap();
        assert_eq!(original[&uid].1.source_witness, first.source_witness);
        assert_eq!(original[&uid].1.versions, first.versions);
        for _ in 0..2 {
            publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
            assert_eq!(
                crate::provenance::read(dir.path(), store.manifest()).unwrap(),
                original
            );
        }
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let current = crate::provenance::read(dir.path(), store.manifest()).unwrap();
        assert_eq!(current[&uid].0, 4);
        assert_eq!(current[&uid].1.source_witness, replacement.source_witness);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert!(
            crate::provenance::read(dir.path(), store.manifest())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unchanged_complete_dimension_state_is_not_republished() {
        let authored_dimension = |file: &&crate::store::FileEntry| {
            file.table != AGG_USAGE_DAILY.name
                && file.table != AGG_ACTIVITY_DAILY.name
                && file.table != AGG_TASK_USAGE.name
                && file.table != AGG_SESSION_ACTIVITY.name
                && crate::schema::table(&file.table)
                    .is_some_and(|table| table.kind == Kind::Dimension)
        };
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let admitted = session("one", Some("step"), "tool");
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(admitted.clone()))],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(admitted))],
            ),
        ]);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let before: Vec<_> = store
            .manifest()
            .global_files
            .iter()
            .filter(authored_dimension)
            .cloned()
            .collect();
        assert!(!before.is_empty());
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let after: Vec<_> = store
            .manifest()
            .global_files
            .iter()
            .filter(authored_dimension)
            .cloned()
            .collect();
        assert_eq!(after, before);
        assert_eq!(store.manifest().checkpoints[NAMESPACE], "inc:2");
    }

    #[test]
    fn sync_rollups_rebuilds_usage_for_a_new_catalog_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([batch(
            "inc:1",
            full_reconciliation(),
            vec![SessionChange::Admitted(Box::new(session(
                "one",
                Some("step"),
                "tool",
            )))],
        )]);
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let before = store.manifest().clone();
        let dt = "2023-11-14";
        let mut rate = price("tiered", RateKind::Input, 0);
        rate.threshold_tokens = Some(100_000);
        let published = store.publish_prices("tiered", &[rate]).unwrap();
        let manifest = store.manifest();
        assert_eq!(
            manifest.price_prompt_thresholds.as_deref(),
            Some(&[100_000][..])
        );
        assert_eq!(manifest.rollup_days[dt], before.rollup_days[dt]);
        assert_eq!(
            manifest.files_of(AGG_USAGE_DAILY.name).next(),
            before.files_of(AGG_USAGE_DAILY.name).next(),
        );
        assert!(manifest.rollups_current());
        assert!(!manifest.rollup_pricing_safe(dt, &manifest.rollup_days[dt]));

        let generation = store.sync_rollups().unwrap();
        assert_eq!(generation, published + 1);
        let manifest = store.manifest();
        assert_eq!(
            manifest.rollup_days[dt].rollup_prompt_thresholds,
            vec![100_000]
        );
        assert!(manifest.rollup_pricing_safe(dt, &manifest.rollup_days[dt]));
        assert_ne!(
            manifest.files_of(AGG_USAGE_DAILY.name).next(),
            before.files_of(AGG_USAGE_DAILY.name).next(),
        );
        assert_eq!(
            manifest.files_of(AGG_ACTIVITY_DAILY.name).next(),
            before.files_of(AGG_ACTIVITY_DAILY.name).next(),
        );
        assert_eq!(manifest.partitions, before.partitions);
        assert_eq!(store.sync_rollups().unwrap(), generation);
    }

    #[test]
    fn matching_remote_repositories_deduplicate_within_one_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([batch(
            "inc:1",
            full_reconciliation(),
            vec![
                SessionChange::Admitted(Box::new(remote_session("one", "/work/one"))),
                SessionChange::Admitted(Box::new(remote_session("two", "/work/two"))),
            ],
        )]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let repos = stored_rows(&store, &DIM_REPO).unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0]["repo_path"], Cell::Text(None));
    }

    #[test]
    fn matching_remote_repositories_stay_stable_across_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(remote_session(
                    "one",
                    "/work/one",
                )))],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(remote_session(
                    "two",
                    "/work/two",
                )))],
            ),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        assert_eq!(stored_rows(&store, &DIM_REPO).unwrap().len(), 1);
    }

    #[test]
    fn dimensions_keep_entries_referenced_only_by_frozen_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![
                    SessionChange::Admitted(Box::new(session("one", Some("old"), "shell"))),
                    SessionChange::Admitted(Box::new(session("frozen", Some("old"), "git"))),
                ],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("new"),
                    "cargo",
                )))],
            ),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let tools = stored_rows(&store, &DIM_TOOL).unwrap();
        assert!(
            tools
                .iter()
                .any(|row| { row.get("tool_key") == Some(&Cell::Text(Some("git".into()))) })
        );
        assert!(
            tools
                .iter()
                .any(|row| { row.get("tool_key") == Some(&Cell::Text(Some("cargo".into()))) })
        );
    }

    #[test]
    fn empty_cycle_does_not_read_fact_files_for_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("step"),
                    "shell",
                )))],
            ),
            batch("inc:2", Reconciliation::Incremental, Vec::new()),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let fact_files: Vec<_> = store
            .files()
            .filter(|file| {
                crate::schema::table(&file.table).is_some_and(|table| table.kind == Kind::Session)
            })
            .map(|file| store.analytics_dir().join(&file.path))
            .collect();
        assert!(!fact_files.is_empty());
        for file in fact_files {
            std::fs::remove_file(file).unwrap();
        }

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
    }

    #[test]
    fn checkpoint_moves_only_with_a_successful_publish() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("old"),
                    "shell",
                )))],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("new"),
                    "shell",
                )))],
            ),
        ]);

        publish_cycle(&mut store, &mut input, NAMESPACE, versions()).unwrap();
        let before = store.manifest().clone();
        let before_live = store.live_map().clone();
        let before_checkpoints = before.checkpoints.clone();
        store.fault = Some(Fault::BeforeRename);
        assert!(matches!(
            publish_cycle(&mut store, &mut input, NAMESPACE, versions()),
            Err(PublishError::Store(_))
        ));
        assert_eq!(store.manifest(), &before);
        assert_eq!(store.live_map(), &before_live);
        let on_disk = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(on_disk, before);
        assert_eq!(on_disk.checkpoints, before_checkpoints);
        assert_eq!(read_live_map(dir.path(), &on_disk).unwrap(), before_live);
    }

    #[test]
    fn incremental_live_rows_equal_one_final_full_refresh() {
        let incremental_dir = tempfile::tempdir().unwrap();
        let full_dir = tempfile::tempdir().unwrap();
        let mut incremental = open(incremental_dir.path());
        let mut full = open(full_dir.path());
        let final_one = session("one", Some("new"), "cargo");
        let final_two = session("two", Some("two"), "git");
        let mut incremental_input = QueuedInput::new([
            batch(
                "inc:1",
                full_reconciliation(),
                vec![SessionChange::Admitted(Box::new(session(
                    "one",
                    Some("old"),
                    "shell",
                )))],
            ),
            batch(
                "inc:2",
                Reconciliation::Incremental,
                vec![
                    SessionChange::Admitted(Box::new(final_one.clone())),
                    SessionChange::Admitted(Box::new(final_two.clone())),
                ],
            ),
        ]);
        let mut full_input = QueuedInput::new([batch(
            "full:1",
            full_reconciliation(),
            vec![
                SessionChange::Admitted(Box::new(final_one)),
                SessionChange::Admitted(Box::new(final_two)),
            ],
        )]);

        publish_cycle(
            &mut incremental,
            &mut incremental_input,
            NAMESPACE,
            versions(),
        )
        .unwrap();
        publish_cycle(
            &mut incremental,
            &mut incremental_input,
            NAMESPACE,
            versions(),
        )
        .unwrap();
        publish_cycle(&mut full, &mut full_input, NAMESPACE, versions()).unwrap();
        // Compare live facts and the dimensions those live sessions and facts
        // reference. Incremental publication deliberately retains unreferenced
        // dimension rows for bounded maintenance rather than pruning them here.
        assert_eq!(
            comparable_fact_rows(&incremental),
            comparable_fact_rows(&full)
        );
        assert_eq!(
            referenced_dimension_rows(&incremental),
            referenced_dimension_rows(&full)
        );
    }

    fn comparable_fact_rows(store: &Store<Arc<TestClock>>) -> Vec<BTreeMap<String, usize>> {
        all_rows(store, &FACT_TABLES)
            .into_iter()
            .map(|rows| {
                rows.into_iter()
                    .map(|(row, count)| (row_without_generation(&row), count))
                    .collect()
            })
            .collect()
    }

    fn referenced_dimension_rows(
        store: &Store<Arc<TestClock>>,
    ) -> BTreeMap<&'static str, Vec<Row>> {
        let sessions = live_rows(store, &crate::schema::DIM_SESSION);
        let steps = live_rows(store, &FACT_STEP);
        let tools = live_rows(store, &FACT_TOOL_CALL);
        let mut dimensions = BTreeMap::new();
        dimensions.insert("dim_session", sessions.clone());
        dimensions.insert(
            "dim_machine",
            dimensions_for_keys(store, "dim_machine", &sessions, "machine_key"),
        );
        dimensions.insert(
            "dim_harness",
            dimensions_for_keys(store, "dim_harness", &sessions, "harness_key"),
        );
        dimensions.insert(
            "dim_repo",
            dimensions_for_keys(store, "dim_repo", &sessions, "repo_key"),
        );
        dimensions.insert(
            "dim_tool",
            dimensions_for_keys(store, "dim_tool", &tools, "tool_key"),
        );
        dimensions.insert(
            "dim_model",
            dimensions_for_keys(store, "dim_model", &steps, "model_key"),
        );
        dimensions.insert(
            "dim_date",
            dimensions_for_keys(store, "dim_date", &steps, "date_key"),
        );
        dimensions
    }

    fn dimensions_for_keys(
        store: &Store<Arc<TestClock>>,
        dimension: &str,
        references: &[Row],
        key: &str,
    ) -> Vec<Row> {
        let keys: Vec<&Cell> = references
            .iter()
            .filter_map(|row| row.get(key))
            .filter(|cell| !matches!(cell, Cell::Integer(None)))
            .collect();
        stored_rows(store, crate::schema::table(dimension).unwrap())
            .unwrap()
            .into_iter()
            .filter(|row| row.get(key).is_some_and(|value| keys.contains(&value)))
            .collect()
    }

    fn live_rows(store: &Store<Arc<TestClock>>, table: &'static Table) -> Vec<Row> {
        let mut rows = Vec::new();
        for file in store.files_of(table.name) {
            let dt = file
                .path
                .split('/')
                .nth(1)
                .unwrap()
                .strip_prefix("dt=")
                .unwrap();
            let live = store.partition_live(dt);
            for batch in read_batches(&store.analytics_dir().join(&file.path), None).unwrap() {
                let sessions = crate::parquet_io::string_column(&batch, "session_uid").unwrap();
                let generations = crate::parquet_io::int_column(&batch, "_gen").unwrap();
                rows.extend(
                    batch_to_rows(table, &batch)
                        .unwrap()
                        .into_iter()
                        .enumerate()
                        .filter_map(|(index, row)| {
                            let generation = live.get(sessions.value(index)).and_then(|entry| {
                                match table.partition {
                                    crate::schema::PartitionKind::EventTime(_) => entry.event_gen,
                                    crate::schema::PartitionKind::SessionGrain(_) => {
                                        entry.session_gen
                                    }
                                    crate::schema::PartitionKind::None
                                    | crate::schema::PartitionKind::DerivedDt => unreachable!(),
                                }
                            });
                            (generation == Some(generations.value(index))).then_some(row)
                        }),
                );
            }
        }
        rows
    }

    fn row_without_generation(row: &str) -> String {
        let row = row.strip_suffix('|').expect("row delimiter");
        row[..row.rfind('|').expect("generation delimiter")].to_owned()
    }
}
