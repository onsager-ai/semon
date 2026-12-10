//! Price-independent daily report inputs derived from the pinned Parquet snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow::array::{
    Array, BooleanArray, Float64Array, Int64Array, StringArray, TimestampMillisecondArray,
};
use arrow::compute::{concat_batches, filter_record_batch};
use arrow::record_batch::RecordBatch;
use serde::{Deserialize, Serialize};

use crate::parquet_io::{int_column, read_batches, string_column, visit_batches};
use crate::projection::{Cell, Row};
use crate::publish::rows_to_batch;
use crate::schema::{
    AGG_ACTIVITY_DAILY, AGG_SESSION_ACTIVITY, AGG_TASK_USAGE, AGG_USAGE_DAILY, DIM_PRICE,
    DIM_PRICE_OVERRIDE, DIM_SESSION, FACT_STEP, GEN_COLUMN, SESSION_COLUMN, UNKNOWN_DT, dt_from_ms,
};
use crate::store::{
    LiveIndex, LivePartition, Manifest, RollupWork, TableBatch, checked_path, read_partition,
    read_partition_live, task_usage_dt, time_column, write_level0,
};
use crate::{Error, Result};

const DAY_MS: i64 = 86_400_000;
const STEP_QUANTITIES: [&str; 6] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_5m_tokens",
    "cache_write_1h_tokens",
    "web_search_requests",
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RollupDay {
    /// Generation of the live map that last changed this day's rollup inputs.
    pub source_generation: u64,
    pub rollup_prompt_thresholds: Vec<i64>,
    #[serde(default)]
    pub price_boundaries: Vec<i64>,
    pub latest_turn_ms: Option<i64>,
}

impl RollupDay {
    pub(crate) fn covers_prompt_thresholds(&self, current: &[i64]) -> bool {
        current.iter().all(|threshold| {
            self.rollup_prompt_thresholds
                .binary_search(threshold)
                .is_ok()
        })
    }
}

pub(crate) fn live_generation(path: &str) -> u64 {
    path.rsplit('/')
        .next()
        .and_then(|name| {
            name.strip_prefix('g')?
                .strip_suffix(".parquet")?
                .parse()
                .ok()
        })
        .expect("validated partition live map")
}

pub(crate) fn source_generation(manifest: &Manifest, dt: &str, live_map: &str) -> u64 {
    manifest
        .rollup_input_generations
        .get(dt)
        .copied()
        .unwrap_or_else(|| live_generation(live_map))
}

pub(crate) fn stale_days(manifest: &Manifest) -> BTreeSet<String> {
    let files_exist = [&AGG_USAGE_DAILY, &AGG_ACTIVITY_DAILY, &AGG_SESSION_ACTIVITY]
        .into_iter()
        .all(|table| manifest.files_of(table.name).next().is_some());
    manifest
        .partitions
        .iter()
        .filter(|(dt, reference)| {
            dt.as_str() != UNKNOWN_DT
                && (!files_exist
                    || manifest.rollup_days.get(*dt).is_none_or(|day| {
                        day.source_generation
                            != source_generation(manifest, dt, &reference.live_map)
                    }))
        })
        .map(|(dt, _)| dt.clone())
        .collect()
}

pub(crate) fn stale_task_usage_days(manifest: &Manifest) -> BTreeSet<String> {
    let old_projection = manifest
        .files_of(AGG_SESSION_ACTIVITY.name)
        .next()
        .is_none();
    let written: HashMap<_, _> = manifest
        .files_of(AGG_TASK_USAGE.name)
        .filter_map(|file| Some((task_usage_dt(file)?, file.generation)))
        .collect();
    manifest
        .partitions
        .iter()
        .filter(|(dt, reference)| {
            dt.as_str() != UNKNOWN_DT
                && (old_projection
                    || written.get(dt.as_str()).is_none_or(|&generation| {
                        generation < source_generation(manifest, dt, &reference.live_map)
                    }))
        })
        .map(|(dt, _)| dt.clone())
        .collect()
}

pub(crate) fn price_metadata(manifest: &mut Manifest, batches: &[RecordBatch]) -> Result<()> {
    let mut midday = BTreeMap::<String, BTreeSet<i64>>::new();
    let mut thresholds = BTreeSet::new();
    for batch in batches {
        for field in ["valid_from", "valid_to"] {
            for ms in time_column(batch, field)?.iter().flatten() {
                let dt = dt_from_ms(Some(ms));
                if dt != UNKNOWN_DT && ms != midnight(ms) {
                    midday.entry(dt).or_default().insert(ms);
                }
            }
        }
        thresholds.extend(int_column(batch, "threshold_tokens")?.iter().flatten());
    }
    manifest.midday_price_dts = midday.keys().cloned().collect();
    manifest.midday_price_boundaries = midday
        .into_iter()
        .map(|(dt, times)| (dt, times.into_iter().collect()))
        .collect();
    manifest.price_prompt_thresholds = Some(thresholds.into_iter().collect());
    Ok(())
}

pub(crate) fn has_price_metadata(manifest: &Manifest) -> bool {
    manifest.price_prompt_thresholds.is_some()
        && manifest.midday_price_dts.len() == manifest.midday_price_boundaries.len()
}

pub(crate) fn valid_boundaries(dt: &str, times: &[i64]) -> bool {
    times.windows(2).all(|pair| pair[0] < pair[1])
        && times
            .iter()
            .all(|&ms| ms != midnight(ms) && dt_from_ms(Some(ms)) == dt)
}

pub(crate) fn ensure_price_metadata(analytics: &Path, manifest: &mut Manifest) -> Result<()> {
    if !has_price_metadata(manifest) {
        let mut active = Vec::new();
        for file in manifest.files_of(DIM_PRICE.name) {
            let path = checked_path(analytics, &file.path)?;
            visit_batches(
                &path,
                Some(&[
                    "price_version",
                    "valid_from",
                    "valid_to",
                    "threshold_tokens",
                ]),
                |batch| {
                    let versions = string_column(&batch, "price_version")?;
                    let mask = BooleanArray::from_iter(versions.iter().map(|version| {
                        Some(
                            version.is_some()
                                && version == manifest.active_price_version.as_deref(),
                        )
                    }));
                    active.push(filter_record_batch(&batch, &mask)?);
                    Ok(())
                },
            )?;
        }
        price_metadata(manifest, &active)?;
    }
    Ok(())
}

type Overrides = HashMap<String, HashMap<String, f64>>;

fn read_overrides(analytics: &Path, manifest: &Manifest) -> Result<Overrides> {
    let mut overrides = Overrides::new();
    for file in manifest.files_of(DIM_PRICE_OVERRIDE.name) {
        let path = checked_path(analytics, &file.path)?;
        visit_batches(
            &path,
            Some(&["step_uid", "evidence_sha256", "usd_est"]),
            |batch| {
                let ids = string_column(&batch, "step_uid")?;
                let digests = string_column(&batch, "evidence_sha256")?;
                let usd = batch
                    .column_by_name("usd_est")
                    .and_then(|array| array.as_any().downcast_ref::<Float64Array>())
                    .ok_or_else(|| Error::invalid("invalid custody override amount column"))?;
                for row in 0..batch.num_rows() {
                    overrides
                        .entry(ids.value(row).to_owned())
                        .or_default()
                        .insert(digests.value(row).to_owned(), usd.value(row));
                }
                Ok(())
            },
        )?;
    }
    Ok(overrides)
}

/// Overrides are keyed by fact identity and evidence, without a date. Locate
/// affected days with a projected step scan, then rebuild only matching days.
pub(crate) fn override_days(
    analytics: &Path,
    before: &Manifest,
    after: &Manifest,
    index: &LiveIndex,
) -> Result<BTreeSet<String>> {
    let old = read_overrides(analytics, before)?;
    let new = read_overrides(analytics, after)?;
    if old == new {
        return Ok(BTreeSet::new());
    }
    let mut dirty = BTreeSet::new();
    // Native UIDs encode the session prefix. Use its indexed days when possible.
    // Custody can contain older opaque UIDs, so an unrecognized prefix needs
    // a projected lookup in each date to prove whether that fact is present.
    let mut candidates = BTreeSet::new();
    for id in old
        .keys()
        .chain(new.keys())
        .filter(|id| old.get(*id) != new.get(*id))
    {
        if let Some(dates) = id
            .split_once("/s/")
            .and_then(|(uid, _)| index.event_dts.get(uid))
        {
            candidates.extend(dates.iter().map(String::as_str));
        } else {
            candidates.extend(after.partitions.keys().map(String::as_str));
            break;
        }
    }
    for dt in candidates.into_iter().filter(|dt| *dt != UNKNOWN_DT) {
        let partition = read_partition(analytics, after.generation, dt, &after.partitions[dt])?;
        let live = &index.by_dt[dt];
        for file in partition
            .files
            .iter()
            .filter(|file| file.table == FACT_STEP.name)
        {
            let path = checked_path(analytics, &file.path)?;
            visit_batches(
                &path,
                Some(&[SESSION_COLUMN, GEN_COLUMN, "step_uid", "evidence_sha256"]),
                |batch| {
                    let sessions = string_column(&batch, SESSION_COLUMN)?;
                    let generations = int_column(&batch, GEN_COLUMN)?;
                    let ids = string_column(&batch, "step_uid")?;
                    let digests = string_column(&batch, "evidence_sha256")?;
                    for row in 0..batch.num_rows() {
                        let id = ids.value(row);
                        let digest = digests.value(row);
                        let old = old.get(id).and_then(|rows| rows.get(digest));
                        let new = new.get(id).and_then(|rows| rows.get(digest));
                        if old != new
                            && event_is_live(live, sessions.value(row), generations.value(row))
                        {
                            dirty.insert(dt.to_owned());
                            break;
                        }
                    }
                    Ok(())
                },
            )?;
            if dirty.contains(dt) {
                break;
            }
        }
    }
    Ok(dirty)
}

#[derive(PartialEq, Eq)]
struct Session {
    machine: String,
    harness: String,
    native_id: String,
    repo: String,
}

fn event_is_live(live: &LivePartition, uid: &str, generation: i64) -> bool {
    live.get(uid).and_then(|entry| entry.event_gen) == Some(generation)
}

fn read_sessions(
    analytics: &Path,
    manifest: &Manifest,
    index: &LiveIndex,
    dirty: &BTreeMap<String, LivePartition>,
    pending: &HashMap<&str, Option<&str>>,
) -> Result<HashMap<String, Session>> {
    let mut needed: BTreeMap<&str, HashSet<&str>> = BTreeMap::new();
    for (uid, _) in dirty
        .values()
        .flat_map(|live| live.iter().filter(|(_, entry)| entry.event_gen.is_some()))
    {
        let dt = pending
            .get(uid.as_str())
            .copied()
            .unwrap_or_else(|| index.session_dt.get(uid).map(String::as_str));
        if let Some(dt) = dt {
            needed.entry(dt).or_default().insert(uid);
        }
    }
    read_session_rows(analytics, manifest, index, dirty, needed, pending)
}

/// Session labels can change independently of the session's stable event
/// slices. Refresh any other date that still references such a session.
pub(crate) fn changed_session_days(
    analytics: &Path,
    manifest: &Manifest,
    index: &LiveIndex,
    sessions: &[(String, Option<String>)],
    tables: &[TableBatch],
    changed_event_days: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let mut needed: BTreeMap<&str, HashSet<&str>> = BTreeMap::new();
    let mut candidates = HashSet::new();
    for (uid, next_dt) in sessions {
        let old_dt = index.session_dt.get(uid);
        if (next_dt.is_some() || old_dt.is_some())
            && index.event_dts.get(uid).is_some_and(|dates| {
                dates
                    .iter()
                    .any(|dt| dt != UNKNOWN_DT && !changed_event_days.contains(dt))
            })
        {
            candidates.insert(uid.as_str());
            if let Some(dt) = old_dt {
                needed.entry(dt).or_default().insert(uid);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut previous = read_session_rows(
        analytics,
        manifest,
        index,
        &BTreeMap::new(),
        needed,
        &HashMap::new(),
    )?;
    let mut changed = BTreeSet::new();
    if let Some(item) = tables
        .iter()
        .find(|item| item.table.name == DIM_SESSION.name)
    {
        let ids = string_column(&item.batch, SESSION_COLUMN)?;
        let machines = string_column(&item.batch, "machine_key")?;
        let harnesses = string_column(&item.batch, "harness_key")?;
        let native_ids = string_column(&item.batch, "native_session_id")?;
        let repos = string_column(&item.batch, "repo_key")?;
        for (row, uid) in ids.iter().enumerate() {
            let Some(uid) = uid.filter(|uid| candidates.contains(uid)) else {
                continue;
            };
            let old = previous.remove(uid);
            if old.is_none_or(|old| {
                old.machine != machines.value(row)
                    || old.harness != harnesses.value(row)
                    || old.native_id != native_ids.value(row)
                    || old.repo != repos.value(row)
            }) {
                changed.insert(uid.to_owned());
            }
        }
    }
    changed.extend(previous.into_keys());
    Ok(changed
        .iter()
        .flat_map(|uid| &index.event_dts[uid])
        .filter(|dt| dt.as_str() != UNKNOWN_DT && !changed_event_days.contains(*dt))
        .cloned()
        .collect())
}

fn read_session_rows(
    analytics: &Path,
    manifest: &Manifest,
    index: &LiveIndex,
    dirty: &BTreeMap<String, LivePartition>,
    needed: BTreeMap<&str, HashSet<&str>>,
    pending: &HashMap<&str, Option<&str>>,
) -> Result<HashMap<String, Session>> {
    let mut sessions = HashMap::new();
    for (dt, needed) in needed {
        let reference = &manifest.partitions[dt];
        let partition = read_partition(analytics, manifest.generation, dt, reference)?;
        let live = if let Some(live) = dirty.get(dt) {
            std::borrow::Cow::Borrowed(live)
        } else if dt != UNKNOWN_DT
            && let Some(entries) = index.by_dt.get(dt)
        {
            std::borrow::Cow::Borrowed(entries)
        } else {
            std::borrow::Cow::Owned(read_partition_live(
                analytics,
                manifest.generation,
                dt,
                reference,
            )?)
        };
        for file in partition
            .files
            .iter()
            .filter(|file| file.table == DIM_SESSION.name)
        {
            let path = checked_path(analytics, &file.path)?;
            visit_batches(
                &path,
                Some(&[
                    SESSION_COLUMN,
                    GEN_COLUMN,
                    "machine_key",
                    "harness_key",
                    "native_session_id",
                    "repo_key",
                ]),
                |batch| {
                    let ids = string_column(&batch, SESSION_COLUMN)?;
                    let generations = int_column(&batch, GEN_COLUMN)?;
                    let machines = string_column(&batch, "machine_key")?;
                    let harnesses = string_column(&batch, "harness_key")?;
                    let native_ids = string_column(&batch, "native_session_id")?;
                    let repos = string_column(&batch, "repo_key")?;
                    for row in 0..batch.num_rows() {
                        let uid = ids.value(row);
                        if !needed.contains(uid) {
                            continue;
                        }
                        // The session row can be staged on a day whose rollups
                        // are current, so its in-memory live entry can be older.
                        let generation = if pending.contains_key(uid) {
                            Some(manifest.generation as i64)
                        } else {
                            live.get(uid).and_then(|entry| entry.session_gen)
                        };
                        if generation == Some(generations.value(row)) {
                            sessions.insert(
                                uid.to_owned(),
                                Session {
                                    machine: machines.value(row).to_owned(),
                                    harness: harnesses.value(row).to_owned(),
                                    native_id: native_ids.value(row).to_owned(),
                                    repo: repos.value(row).to_owned(),
                                },
                            );
                        }
                    }
                    Ok(())
                },
            )?;
        }
    }
    Ok(sessions)
}

#[derive(Default)]
struct Activity {
    last_step: Option<i64>,
    last_turn: Option<i64>,
    last_ingest: Option<i64>,
    steps: i64,
    turns: i64,
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct UsageKey {
    machine: Option<String>,
    harness: String,
    model: String,
    alias: Option<String>,
    provider: Option<String>,
    speed: Option<String>,
    service_tier: Option<String>,
    split_unknown: bool,
    cache_unknown: bool,
    usage_known: bool,
    is_turn: bool,
    prompt_bucket: usize,
    as_of: i64,
    eligible_google_id: Option<String>,
    // A zero quantity costs zero even when that component has no rate.
    nonzero: [bool; 6],
    has_override: bool,
}

#[derive(Default)]
struct Usage {
    min_prompt: Option<i64>,
    max_prompt: Option<i64>,
    quantities: [i64; 6],
    tokens: i64,
    rows: i64,
    override_usd: f64,
}

impl Usage {
    fn add(
        &mut self,
        quantities: [i64; 6],
        tokens: i64,
        prompt: Option<i64>,
        custody: Option<f64>,
    ) -> Result<()> {
        if let Some(prompt) = prompt {
            self.min_prompt = Some(self.min_prompt.map_or(prompt, |min| min.min(prompt)));
            self.max_prompt = self.max_prompt.max(Some(prompt));
        }
        for (sum, quantity) in self.quantities.iter_mut().zip(quantities) {
            add_tokens(sum, quantity)?;
        }
        add_tokens(&mut self.tokens, tokens)?;
        self.rows += 1;
        self.override_usd += custody.unwrap_or(0.0);
        Ok(())
    }
}

fn add_tokens(sum: &mut i64, quantity: i64) -> Result<()> {
    *sum = sum
        .checked_add(quantity)
        .ok_or_else(|| Error::invalid("daily usage exceeds integer range"))?;
    Ok(())
}

fn text(value: &str) -> Cell {
    Cell::Text(Some(value.to_owned()))
}
fn integer(value: i64) -> Cell {
    Cell::Integer(Some(value))
}
fn flag(value: bool) -> Cell {
    Cell::Boolean(Some(value))
}

fn usage_row(dt: &str, key: UsageKey, usage: Usage) -> Row {
    let mut row = Row::from([
        ("dt", text(dt)),
        ("machine_key", Cell::Text(key.machine)),
        ("harness_key", Cell::Text(Some(key.harness))),
        ("model_key", Cell::Text(Some(key.model))),
        ("model_alias", Cell::Text(key.alias)),
        ("provider", Cell::Text(key.provider)),
        ("speed", Cell::Text(key.speed)),
        ("service_tier", Cell::Text(key.service_tier)),
        ("split_unknown", flag(key.split_unknown)),
        ("cache_unknown", flag(key.cache_unknown)),
        ("usage_known", flag(key.usage_known)),
        ("is_turn", flag(key.is_turn)),
        ("min_prompt_tokens", Cell::Integer(usage.min_prompt)),
        ("max_prompt_tokens", Cell::Integer(usage.max_prompt)),
        ("as_of", Cell::Timestamp(Some(key.as_of))),
        ("eligible_google_id", Cell::Text(key.eligible_google_id)),
        ("tokens", integer(usage.tokens)),
        ("row_count", integer(usage.rows)),
        ("has_override", flag(key.has_override)),
        (
            "override_usd",
            Cell::Float(key.has_override.then_some(usage.override_usd)),
        ),
    ]);
    row.extend(
        STEP_QUANTITIES
            .into_iter()
            .zip(usage.quantities.map(integer)),
    );
    row
}

struct TaskRow {
    session_uid: String,
    thread_id: Option<String>,
    repo: Option<String>,
    attributed_at: i64,
    as_of: i64,
    is_turn: bool,
    eligible_google_id: Option<String>,
    model_key: Option<String>,
    model_alias: Option<String>,
    provider: String,
    speed: Option<String>,
    service_tier: Option<String>,
    split_unknown: bool,
    cache_unknown: bool,
    prompt_size_tokens: Option<i64>,
    quantities: [i64; 6],
    tokens: i64,
    override_usd: Option<f64>,
}

fn task_batch(mut rows: Vec<TaskRow>, sessions: &HashMap<String, Session>) -> Result<RecordBatch> {
    rows.sort_unstable_by(|a, b| (&a.session_uid, a.as_of).cmp(&(&b.session_uid, b.as_of)));
    let rows = rows.as_slice();
    let session = |row: &TaskRow| sessions.get(&row.session_uid);
    let times = |get: fn(&TaskRow) -> i64| {
        Arc::new(
            TimestampMillisecondArray::from_iter_values(rows.iter().map(get)).with_timezone("UTC"),
        )
    };
    let quantities = (0..STEP_QUANTITIES.len()).map(|i| {
        Arc::new(Int64Array::from_iter_values(
            rows.iter().map(|r| r.quantities[i]),
        )) as arrow::array::ArrayRef
    });
    let mut columns: Vec<arrow::array::ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|r| r.session_uid.as_str()),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| session(r).map(|s| s.machine.as_str())),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| session(r).map(|s| s.harness.as_str())),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter()
                .map(|r| session(r).map(|s| s.native_id.as_str())),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.thread_id.as_deref()),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.repo.as_deref()),
        )),
        times(|r| r.attributed_at),
        times(|r| r.as_of),
        Arc::new(BooleanArray::from_iter(
            rows.iter().map(|r| Some(r.is_turn)),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.eligible_google_id.as_deref()),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.model_key.as_deref()),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.model_alias.as_deref()),
        )),
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|r| r.provider.as_str()),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.speed.as_deref()),
        )),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.service_tier.as_deref()),
        )),
        Arc::new(BooleanArray::from_iter(
            rows.iter().map(|r| Some(r.split_unknown)),
        )),
        Arc::new(BooleanArray::from_iter(
            rows.iter().map(|r| Some(r.cache_unknown)),
        )),
        Arc::new(Int64Array::from_iter(
            rows.iter().map(|r| r.prompt_size_tokens),
        )),
    ];
    columns.extend(quantities);
    columns.extend([
        Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.tokens)))
            as arrow::array::ArrayRef,
        Arc::new(Float64Array::from_iter(rows.iter().map(|r| r.override_usd))),
    ]);
    Ok(RecordBatch::try_new(
        Arc::new(AGG_TASK_USAGE.arrow_schema()),
        columns,
    )?)
}

#[derive(Default)]
struct Daily {
    usage: BTreeMap<UsageKey, Usage>,
    activity: BTreeMap<(String, String, String), Activity>,
    tasks: Option<Vec<TaskRow>>,
    sessions: Option<BTreeMap<(String, String), SessionActivity>>,
}

#[derive(Default)]
struct SessionActivity {
    events: Vec<i64>,
    steps: i64,
    turns: i64,
    has_cache_unknown: bool,
    last_ingest: Option<i64>,
}

impl SessionActivity {
    fn row(mut self, dt: &str, uid: &str, provider: &str, session: &Session) -> Row {
        self.events.sort_unstable();
        Row::from([
            ("dt", text(dt)),
            ("machine_key", text(&session.machine)),
            ("harness_key", text(&session.harness)),
            ("provider", text(provider)),
            ("session_uid", text(uid)),
            ("min_ts", Cell::Timestamp(self.events.first().copied())),
            ("max_ts", Cell::Timestamp(self.events.last().copied())),
            ("last_ingest", Cell::Timestamp(self.last_ingest)),
            ("has_step", flag(self.steps > 0)),
            ("has_turn", flag(self.turns > 0)),
            ("has_cache_unknown", flag(self.has_cache_unknown)),
            ("exclusive_non_ag_step_count", integer(self.steps)),
            ("turn_count", integer(self.turns)),
            ("event_ms", Cell::IntegerList(self.events)),
        ])
    }
}

impl Daily {
    fn activity(&mut self, session: &Session, provider: &str) -> &mut Activity {
        self.activity
            .entry((
                session.machine.clone(),
                session.harness.clone(),
                provider.to_owned(),
            ))
            .or_default()
    }

    fn steps(
        &mut self,
        batch: &RecordBatch,
        live: &LivePartition,
        sessions: &HashMap<String, Session>,
        overrides: &Overrides,
        selectors: UsageSelectors<'_>,
    ) -> Result<()> {
        let ids = string_column(batch, SESSION_COLUMN)?;
        let generations = int_column(batch, GEN_COLUMN)?;
        let timestamps = time_column(batch, "ts")?;
        let owners = string_column(batch, "usage_owner")?;
        let cache = bool_column(batch, "cache_unknown")?;
        let split = bool_column(batch, "split_unknown")?;
        let model = string_column(batch, "model_key")?;
        let alias = string_column(batch, "model_alias")?;
        let provider = string_column(batch, "provider")?;
        let speed = string_column(batch, "speed")?;
        let tier = string_column(batch, "service_tier")?;
        let prompt = int_column(batch, "prompt_size_tokens")?;
        let step_ids = string_column(batch, "step_uid")?;
        let repos = string_column(batch, "repo_key")?;
        let digests = string_column(batch, "evidence_sha256")?;
        let components = STEP_QUANTITIES
            .map(|name| int_column(batch, name))
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        for (row, ts) in timestamps.iter().enumerate() {
            let uid = ids.value(row);
            let Some((session, ts)) = sessions
                .get(uid)
                .zip(ts)
                .filter(|_| event_is_live(live, uid, generations.value(row)))
            else {
                continue;
            };
            let cache_unknown = cache.value(row);
            let activity_provider = if session.harness == "claude" && cache_unknown {
                "kiro"
            } else {
                &session.harness
            };
            let ingest = matches!(session.harness.as_str(), "codex" | "kiro")
                || (session.harness == "claude" && cache.is_valid(row));
            let exclusive = owners.value(row) == "exclusive" && session.harness != "antigravity";
            if let Some(rows) = &mut self.sessions {
                let row = rows
                    .entry((uid.to_owned(), activity_provider.to_owned()))
                    .or_default();
                row.has_cache_unknown |= cache_unknown;
                if ingest {
                    row.last_ingest = row.last_ingest.max(Some(ts));
                }
                if exclusive {
                    row.steps += 1;
                    row.events.push(ts);
                }
            }
            let activity = self.activity(session, activity_provider);
            if ingest {
                activity.last_ingest = activity.last_ingest.max(Some(ts));
            }
            if !exclusive {
                continue;
            }
            activity.last_step = activity.last_step.max(Some(ts));
            activity.steps += 1;
            // Native placeholders still contribute activity, but never money inputs.
            if model.value(row) == "<synthetic>" {
                continue;
            }
            let quantities: [i64; 6] = std::array::from_fn(|i| components[i].value(row));
            let tokens = quantities[..5].iter().try_fold(0_i64, |sum, &quantity| {
                sum.checked_add(quantity)
                    .ok_or_else(|| Error::invalid("step usage exceeds integer range"))
            })?;
            let custody = (!cache_unknown)
                .then(|| overrides.get(step_ids.value(row)))
                .flatten()
                .and_then(|rows| rows.get(digests.value(row)))
                .copied();
            let prompt = prompt.value(row);
            let key = UsageKey {
                machine: Some(session.machine.clone()),
                harness: session.harness.clone(),
                model: model.value(row).to_owned(),
                alias: Some(alias.value(row).to_owned()),
                provider: Some(provider.value(row).to_owned()),
                speed: optional_text(speed, row),
                service_tier: optional_text(tier, row),
                split_unknown: split.value(row),
                cache_unknown,
                usage_known: true,
                is_turn: false,
                prompt_bucket: selectors
                    .thresholds
                    .partition_point(|&threshold| threshold < prompt),
                as_of: selectors.bucket(ts),
                eligible_google_id: None,
                nonzero: quantities.map(|value| value != 0),
                has_override: custody.is_some(),
            };
            if let Some(tasks) = &mut self.tasks {
                tasks.push(TaskRow {
                    session_uid: uid.to_owned(),
                    thread_id: None,
                    repo: optional_text(repos, row),
                    attributed_at: ts,
                    as_of: ts,
                    is_turn: false,
                    eligible_google_id: None,
                    model_key: Some(key.model.clone()),
                    model_alias: key.alias.clone(),
                    provider: provider.value(row).to_owned(),
                    speed: key.speed.clone(),
                    service_tier: key.service_tier.clone(),
                    split_unknown: key.split_unknown,
                    cache_unknown,
                    prompt_size_tokens: Some(prompt),
                    quantities,
                    tokens,
                    override_usd: custody,
                });
            }
            self.usage
                .entry(key)
                .or_default()
                .add(quantities, tokens, Some(prompt), custody)?;
        }
        Ok(())
    }

    fn turns(
        &mut self,
        batch: &RecordBatch,
        live: &LivePartition,
        sessions: &HashMap<String, Session>,
        selectors: UsageSelectors<'_>,
    ) -> Result<()> {
        let ids = string_column(batch, SESSION_COLUMN)?;
        let generations = int_column(batch, GEN_COLUMN)?;
        let started = time_column(batch, "started_at")?;
        let ended = time_column(batch, "ended_at")?;
        let runs = string_column(batch, "run_id")?;
        let threads = string_column(batch, "thread_id")?;
        let prompt = int_column(batch, "prompt_size_tokens")?;
        let executed = string_column(batch, "executed_model")?;
        let selected = string_column(batch, "selected_model")?;
        let status = string_column(batch, "usage_status")?;
        let providers = string_column(batch, "provider")?;
        let speeds = string_column(batch, "speed")?;
        let tiers = string_column(batch, "service_tier")?;
        let input = int_column(batch, "input_tokens")?;
        let output = int_column(batch, "output_tokens")?;
        let cached = int_column(batch, "cached_input_tokens")?;
        let created = int_column(batch, "cache_creation_tokens")?;
        let reasoning = int_column(batch, "reasoning_tokens")?;
        for (row, ts) in started.iter().enumerate() {
            let uid = ids.value(row);
            let Some(ts) = ts
                .filter(|_| runs.is_valid(row) && event_is_live(live, uid, generations.value(row)))
            else {
                continue;
            };
            let session = sessions.get(uid);
            if let Some(session) = session.filter(|session| session.harness == "antigravity") {
                if let Some(rows) = &mut self.sessions {
                    let row = rows
                        .entry((uid.to_owned(), "antigravity".to_owned()))
                        .or_default();
                    row.turns += 1;
                    row.events.push(ts);
                    row.last_ingest = row.last_ingest.max(Some(ts));
                }
                let activity = self.activity(session, "antigravity");
                activity.last_turn = activity.last_turn.max(Some(ts));
                activity.last_ingest = activity.last_ingest.max(Some(ts));
                activity.turns += 1;
            }
            if !providers.is_valid(row) || providers.value(row) != "google" {
                continue;
            }
            let model = if executed.is_valid(row) {
                executed.value(row)
            } else if selected.is_valid(row) {
                selected.value(row)
            } else {
                "unknown"
            };
            if model == "<synthetic>" {
                continue;
            }
            let google_id = model.strip_prefix("google/").unwrap_or(model);
            let read = if cached.is_valid(row) {
                cached.value(row)
            } else {
                0
            };
            let made = if created.is_valid(row) {
                created.value(row)
            } else {
                0
            };
            let generated = if output.is_valid(row) {
                output.value(row)
            } else {
                0
            };
            let thought = if reasoning.is_valid(row) {
                reasoning.value(row)
            } else {
                0
            };
            let eligible = matches!(
                google_id,
                "gemini-4-neon" | "gemini-4-hydrogen" | "gemini-4-argon" | "gemini-4-carbon"
            ) && status.is_valid(row)
                && status.value(row) == "complete"
                && made == 0
                && input.is_valid(row)
                && cached.is_valid(row)
                && output.is_valid(row)
                && input.value(row) >= read
                && generated >= thought
                && speeds.is_null(row);
            let fresh = if input.is_valid(row) {
                (input.value(row) - read - made).max(0)
            } else {
                0
            };
            let tokens =
                [fresh, generated, read, made]
                    .into_iter()
                    .try_fold(0, |mut sum, value| {
                        add_tokens(&mut sum, value)?;
                        Ok::<_, Error>(sum)
                    })?;
            let as_of = if ended.is_valid(row) {
                ended.value(row)
            } else {
                ts
            };
            // The raw turn view keeps unpriced managed turns in attribution totals.
            if let Some(tasks) = &mut self.tasks {
                tasks.push(TaskRow {
                    session_uid: uid.to_owned(),
                    thread_id: optional_text(threads, row),
                    repo: session.map(|s| s.repo.clone()),
                    attributed_at: ts,
                    as_of,
                    is_turn: true,
                    eligible_google_id: eligible.then(|| google_id.to_owned()),
                    model_key: Some(model.to_owned()),
                    model_alias: None,
                    provider: "google".into(),
                    speed: optional_text(speeds, row),
                    service_tier: optional_text(tiers, row),
                    split_unknown: false,
                    cache_unknown: false,
                    prompt_size_tokens: prompt.is_valid(row).then(|| prompt.value(row)),
                    quantities: [fresh, generated, read, 0, 0, 0],
                    tokens,
                    override_usd: None,
                });
            }
            let key = UsageKey {
                machine: session.map(|session| session.machine.clone()),
                harness: "antigravity".into(),
                model: model.to_owned(),
                alias: None,
                provider: Some("google".into()),
                speed: None,
                service_tier: optional_text(tiers, row),
                split_unknown: false,
                cache_unknown: false,
                usage_known: eligible,
                is_turn: true,
                prompt_bucket: 0,
                // Cross-day turns retain the exact end time, regardless of
                // later changes to the price boundaries on that date.
                as_of: if midnight(as_of) == midnight(ts) {
                    selectors.bucket(as_of)
                } else {
                    as_of
                },
                eligible_google_id: eligible.then(|| google_id.to_owned()),
                nonzero: [false; 6],
                has_override: false,
            };
            self.usage.entry(key).or_default().add(
                [fresh, generated, read, 0, 0, 0],
                tokens,
                None,
                None,
            )?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct UsageSelectors<'a> {
    thresholds: &'a [i64],
    boundaries: &'a [i64],
}

impl UsageSelectors<'_> {
    fn bucket(self, ms: i64) -> i64 {
        self.boundaries
            .partition_point(|&boundary| boundary <= ms)
            .checked_sub(1)
            .map_or_else(|| midnight(ms), |index| self.boundaries[index])
    }
}

fn midnight(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS) * DAY_MS
}

fn optional_text(column: &arrow::array::StringArray, row: usize) -> Option<String> {
    column.is_valid(row).then(|| column.value(row).to_owned())
}

fn bool_column<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a BooleanArray> {
    batch
        .column_by_name(name)
        .and_then(|array| array.as_any().downcast_ref())
        .ok_or_else(|| Error::invalid(format!("column {name} is missing or not boolean")))
}

pub(crate) enum RefreshDays {
    Facts {
        sessions: BTreeSet<String>,
        pricing: BTreeSet<String>,
    },
    Overrides(BTreeSet<String>),
}

pub(crate) fn refresh(
    analytics: &Path,
    manifest: &mut Manifest,
    index: &LiveIndex,
    pending: &[(String, Option<String>)],
    refresh: RefreshDays,
    measure: bool,
) -> Result<RollupWork> {
    let started = measure.then(Instant::now);
    let mut stale = stale_days(manifest);
    let (usage_days, task_days) = match refresh {
        RefreshDays::Facts { sessions, pricing } => {
            let mut task_days = stale_task_usage_days(manifest);
            task_days.extend(sessions.iter().cloned());
            stale.extend(sessions);
            (pricing, task_days)
        }
        RefreshDays::Overrides(mut days) => {
            let usage = days.clone();
            days.extend(stale_task_usage_days(manifest));
            (usage, days)
        }
    };
    let usage_days: BTreeSet<_> = stale.union(&usage_days).cloned().collect();
    let dates: BTreeSet<_> = usage_days.union(&task_days).cloned().collect();
    let mut work = RollupWork::default();
    if measure {
        work.days = dates.len();
    }
    if dates.is_empty() {
        work.elapsed = started.map_or(Duration::ZERO, |started| started.elapsed());
        return Ok(work);
    }
    ensure_price_metadata(analytics, manifest)?;
    let thresholds = manifest
        .price_prompt_thresholds
        .as_deref()
        .unwrap_or_default();
    let live = dates
        .iter()
        .map(|dt| {
            let entries =
                read_partition_live(analytics, manifest.generation, dt, &manifest.partitions[dt])?;
            Ok((dt.clone(), entries))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let pending = pending
        .iter()
        .map(|(uid, dt)| (uid.as_str(), dt.as_deref()))
        .collect();
    let sessions = read_sessions(analytics, manifest, index, &live, &pending)?;
    let overrides = read_overrides(analytics, manifest)?;
    let mut usage = Vec::new();
    let mut activity = Vec::new();
    let mut session_activity = Vec::new();
    if !task_days.is_empty() {
        manifest.global_files.retain(|file| {
            if file.table == AGG_TASK_USAGE.name
                && task_usage_dt(file).is_some_and(|dt| task_days.contains(dt))
            {
                manifest.unpublished.entry(file.path.clone()).or_default();
                false
            } else {
                true
            }
        });
    }
    for (dt, entries) in &live {
        let reference = &manifest.partitions[dt];
        let partition = read_partition(analytics, manifest.generation, dt, reference)?;
        let boundaries = manifest
            .midday_price_boundaries
            .get(dt)
            .map_or(&[][..], Vec::as_slice);
        let selectors = UsageSelectors {
            thresholds,
            boundaries,
        };
        let mut daily = Daily {
            tasks: task_days.contains(dt).then(Vec::new),
            sessions: stale.contains(dt).then(BTreeMap::new),
            ..Daily::default()
        };
        for file in &partition.files {
            let columns = match file.table.as_str() {
                "fact_step" => &[
                    SESSION_COLUMN,
                    GEN_COLUMN,
                    "ts",
                    "usage_owner",
                    "step_uid",
                    "repo_key",
                    "evidence_sha256",
                    "cache_unknown",
                    "split_unknown",
                    "model_key",
                    "model_alias",
                    "provider",
                    "speed",
                    "service_tier",
                    "prompt_size_tokens",
                    "input_tokens",
                    "output_tokens",
                    "cache_read_tokens",
                    "cache_write_5m_tokens",
                    "cache_write_1h_tokens",
                    "web_search_requests",
                ][..],
                "fact_turn" => &[
                    SESSION_COLUMN,
                    GEN_COLUMN,
                    "started_at",
                    "ended_at",
                    "run_id",
                    "thread_id",
                    "prompt_size_tokens",
                    "executed_model",
                    "selected_model",
                    "usage_status",
                    "provider",
                    "speed",
                    "service_tier",
                    "input_tokens",
                    "output_tokens",
                    "cached_input_tokens",
                    "cache_creation_tokens",
                    "reasoning_tokens",
                ][..],
                _ => continue,
            };
            let fragment_started = measure.then(Instant::now);
            let path = checked_path(analytics, &file.path)?;
            visit_batches(&path, Some(columns), |batch| {
                if file.table == FACT_STEP.name {
                    daily.steps(&batch, entries, &sessions, &overrides, selectors)
                } else {
                    daily.turns(&batch, entries, &sessions, selectors)
                }
            })?;
            if let Some(fragment_started) = fragment_started {
                let elapsed = fragment_started.elapsed();
                if file.generation == manifest.generation {
                    work.new_fragments += 1;
                    work.new_fragment_time += elapsed;
                } else {
                    work.reused_fragments += 1;
                    work.reused_fragment_time += elapsed;
                }
            }
        }
        if let Some(tasks) = daily.tasks {
            let generation = manifest.generation;
            manifest.global_files.push(write_level0(
                analytics,
                &AGG_TASK_USAGE,
                &task_batch(tasks, &sessions)?,
                format!("{}/dt={dt}/g{generation}.parquet", AGG_TASK_USAGE.name),
                generation,
            )?);
        }
        if !usage_days.contains(dt) {
            continue;
        }
        let latest_turn_ms = daily
            .activity
            .values()
            .filter_map(|value| value.last_turn)
            .max();
        manifest.rollup_days.insert(
            dt.clone(),
            RollupDay {
                source_generation: source_generation(manifest, dt, &reference.live_map),
                rollup_prompt_thresholds: thresholds.to_vec(),
                price_boundaries: boundaries.to_vec(),
                latest_turn_ms,
            },
        );
        usage.extend(
            daily
                .usage
                .into_iter()
                .map(|(key, value)| usage_row(dt, key, value)),
        );
        if let Some(rows) = daily.sessions {
            session_activity.extend(rows.into_iter().map(|((uid, provider), activity)| {
                activity.row(dt, &uid, &provider, &sessions[&uid])
            }));
            activity.extend(daily.activity.into_iter().map(
                |((machine, harness, provider), value)| {
                    Row::from([
                        ("dt", text(dt)),
                        ("machine_key", Cell::Text(Some(machine))),
                        ("harness_key", Cell::Text(Some(harness))),
                        ("provider", Cell::Text(Some(provider))),
                        ("last_step", Cell::Timestamp(value.last_step)),
                        ("last_turn", Cell::Timestamp(value.last_turn)),
                        ("last_ingest", Cell::Timestamp(value.last_ingest)),
                        ("steps", integer(value.steps)),
                        ("turns", integer(value.turns)),
                    ])
                },
            ));
        }
    }
    for (table, rows, dates) in [
        (&AGG_USAGE_DAILY, usage, &usage_days),
        (&AGG_ACTIVITY_DAILY, activity, &stale),
        (&AGG_SESSION_ACTIVITY, session_activity, &stale),
    ] {
        if dates.is_empty() {
            continue;
        }
        let batch = rows_to_batch(table, &rows)?;
        let schema = batch.schema();
        let mut batches = vec![batch];
        for file in manifest.files_of(table.name) {
            let path = checked_path(analytics, &file.path)?;
            for batch in read_batches(&path, None)? {
                let days = string_column(&batch, "dt")?;
                let keep =
                    BooleanArray::from_iter(days.iter().map(|dt| dt.map(|dt| !dates.contains(dt))));
                let batch = batch.project(&(0..table.columns.len()).collect::<Vec<_>>())?;
                batches.push(filter_record_batch(&batch, &keep)?);
            }
        }
        let batch = concat_batches(&schema, &batches)?;
        let generation = manifest.generation;
        let file = write_level0(
            analytics,
            table,
            &batch,
            format!("{}/g{generation}.parquet", table.name),
            generation,
        )?;
        manifest.global_files.retain(|old| {
            if old.table == table.name {
                manifest.unpublished.entry(old.path.clone()).or_default();
                false
            } else {
                true
            }
        });
        manifest.global_files.push(file);
    }
    work.elapsed = started.map_or(Duration::ZERO, |started| started.elapsed());
    Ok(work)
}
