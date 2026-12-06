//! Tiered compaction (asi-store.md, Generations, publication and versions).
//!
//! Cycle files are level 0. When a table has more than `level0_max_files` of them they
//! are merged into level-1 files. A level-1 file is rewritten only when more than
//! `dead_row_percent` of its rows are dead, together with the adjacent level-1 files
//! that also hold dead rows. Only live rows are copied, and they keep their `_gen`,
//! so the live map is untouched and the live rows are the same before and after.
//! Compaction publishes as another generation; a run with nothing to do publishes
//! nothing.
//!
//! A run is bounded. It takes files in order (level 0 oldest first, then the dirty
//! level-1 files) until their decoded size would pass `max_input_bytes`, always at
//! least one file, and leaves the rest to later runs. Peak memory is about three
//! times the cap (input, merged rows, sorted rows), plus the file that exceeds it
//! when a single file is larger than the cap. Every output file is sorted by
//! namespace and start time.
//!
//! Output files hold at most `level1_max_bytes`, footer included. Oversized row
//! groups are subdivided; a single row larger than the cap is an error.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use arrow::array::{BooleanArray, TimestampMillisecondArray, UInt32Array};
use arrow::compute::{concat_batches, filter_record_batch, max, min, take_record_batch};
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;

use crate::error::{Error, Result};
use crate::parquet_io::{OutFile, Written, int_column, read_batches, string_column, visit_batches};
use crate::schema::{
    FACT_LABEL, GEN_COLUMN, PartitionKind, SESSION_COLUMN, TABLES, Table, UNKNOWN_DT, dt_from_ms,
};
use crate::store::{
    ANALYTICS_DIR, Clock, FileEntry, LivePartition, LockGuard, Manifest, PartitionManifest,
    RETIREMENT_DELAY_MS, Store, WriterLock, checked_path, commit_manifest, discard_uncommitted,
    read_manifest_in, read_partition, read_partition_live, sync_dir, write_partition,
};

/// Room kept for the Parquet footer: a base, plus a share per row group.
const FOOTER_BASE_BYTES: u64 = 64 * 1024;
const FOOTER_PER_GROUP_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug)]
pub struct CompactionPolicy {
    /// Merge level-0 files once a table has more than this many.
    pub level0_max_files: usize,
    pub cold_partition_max_files: usize,
    /// No output file is larger than this, footer included (see the module docs).
    pub level1_max_bytes: u64,
    /// Rewrite a level-1 file when more than this share of its rows is dead.
    pub dead_row_percent: u64,
    /// Rows per row group of an output file.
    pub chunk_rows: usize,
    /// Decoded bytes one run reads per table (see the module docs).
    pub max_input_bytes: u64,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            level0_max_files: 16,
            cold_partition_max_files: 1,
            level1_max_bytes: 128 * 1024 * 1024,
            dead_row_percent: 30,
            chunk_rows: 4096,
            max_input_bytes: 256 * 1024 * 1024,
        }
    }
}

impl<C: Clock> Store<C> {
    pub fn compact(&mut self, policy: &CompactionPolicy) -> Result<Option<u64>> {
        self.compact_with_progress(policy, || false, || {})
    }

    /// Compact from the writer's pinned snapshot. A run is bounded to one table and date.
    pub fn compact_with_progress(
        &mut self,
        policy: &CompactionPolicy,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(),
    ) -> Result<Option<u64>> {
        let mut proceed = || tick(&cancelled, &mut on_progress);
        let today = dt_from_ms(Some(self.now_ms()));
        let Some(plan) = select(
            &self.analytics,
            &self.manifest,
            self.partitions.values().cloned().map(Ok),
            |dt| Ok(Cow::Borrowed(self.partition_live(dt))),
            &today,
            policy,
            &mut proceed,
        )?
        else {
            return Ok(None);
        };
        let staging = Staging::new(&self.analytics)?;
        let Some(outputs) = stage_outputs(&self.analytics, &staging, &plan, policy, &mut proceed)?
        else {
            return Ok(None);
        };
        if !proceed() {
            return Ok(None);
        }
        self.prepare_files()?;
        let mut manifest = self.manifest.clone();
        let (partition, dropped) =
            install_outputs(&self.analytics, &staging, &mut manifest, plan, outputs)?;
        let generation = manifest.generation;
        let staged = self.compaction_stage(manifest, partition, dropped)?;
        self.install(staged)?;
        Ok(Some(generation))
    }
}

/// Read and merge one dirty table partition without writer ownership. Commit only
/// if its partition version (or the label file list) still matches the pinned input.
pub fn compact_off_lock(
    root: &Path,
    clock: &impl Clock,
    policy: &CompactionPolicy,
    lock_wait: Duration,
    cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(),
) -> Result<Option<u64>> {
    let analytics = root.join(ANALYTICS_DIR);
    let Some(snapshot) = read_manifest_in(&analytics)? else {
        return Ok(None);
    };
    let today = dt_from_ms(Some(clock.now_ms()));
    let mut proceed = || tick(&cancelled, &mut on_progress);
    let partitions = snapshot
        .partitions
        .iter()
        .map(|(dt, reference)| read_partition(&analytics, snapshot.generation, dt, reference));
    let Some(plan) = select(
        &analytics,
        &snapshot,
        partitions,
        |dt| {
            read_partition_live(
                &analytics,
                snapshot.generation,
                dt,
                &snapshot.partitions[dt],
            )
            .map(Cow::Owned)
        },
        &today,
        policy,
        &mut proceed,
    )?
    else {
        return Ok(None);
    };
    let staging = Staging::new(&analytics)?;
    let Some(outputs) = stage_outputs(&analytics, &staging, &plan, policy, &mut proceed)? else {
        return Ok(None);
    };
    if !proceed() {
        return Ok(None);
    }
    let lock = match WriterLock::acquire_with_wait_until(root, lock_wait, &cancelled) {
        Err(Error::Io(error)) if error.kind() == ErrorKind::Interrupted && cancelled() => {
            return Ok(None);
        }
        result => result?,
    };
    if cancelled() {
        return Ok(None);
    }
    let Some(mut current) = read_manifest_in(&analytics)? else {
        return Ok(None);
    };
    discard_uncommitted(&analytics, &current)?;
    let matches = match &plan.partition {
        Some(partition) => current
            .partitions
            .get(&partition.dt)
            .is_some_and(|reference| reference == &snapshot.partitions[&partition.dt]),
        None => snapshot
            .files_of(FACT_LABEL.name)
            .eq(current.files_of(FACT_LABEL.name)),
    };
    if !matches {
        return Ok(None);
    }
    let (partition, mut dropped) =
        install_outputs(&analytics, &staging, &mut current, plan, outputs)?;
    if let Some(partition) = partition {
        let previous = &current.partitions[&partition.dt];
        let reference = write_partition(&analytics, &partition, previous.live_map.clone())?;
        dropped.push(previous.manifest_path.clone());
        current.partitions.insert(partition.dt, reference);
    }
    for path in dropped {
        current.unpublished.entry(path).or_default();
    }
    commit_manifest(&analytics, &current)?;
    if current.unpublished.values().any(Option::is_none) {
        // Start the grace period after the replacement manifest is visible.
        current.stamp_unpublished_at(clock.now_ms());
        commit_manifest(&analytics, &current)?;
    }
    drop(lock);
    Ok(Some(current.generation))
}

fn tick(cancelled: &impl Fn() -> bool, on_progress: &mut impl FnMut()) -> bool {
    if cancelled() {
        return false;
    }
    on_progress();
    !cancelled()
}

struct Plan {
    table: &'static Table,
    partition: Option<PartitionManifest>,
    live: Option<LivePartition>,
    inputs: Vec<FileEntry>,
}

fn select<'a>(
    analytics: &Path,
    manifest: &Manifest,
    partitions: impl Iterator<Item = Result<PartitionManifest>>,
    load_live: impl Fn(&str) -> Result<Cow<'a, LivePartition>>,
    today: &str,
    policy: &CompactionPolicy,
    proceed: &mut impl FnMut() -> bool,
) -> Result<Option<Plan>> {
    let inputs = choose_inputs(manifest.files_of(FACT_LABEL.name), false, policy);
    if !inputs.is_empty() && proceed() {
        return Ok(Some(Plan {
            table: &FACT_LABEL,
            partition: None,
            live: None,
            inputs,
        }));
    }
    let mut manifests = Vec::new();
    let mut candidates = Vec::new();
    for partition in partitions {
        if !proceed() {
            return Ok(None);
        }
        let partition = partition?;
        for table in TABLES
            .iter()
            .copied()
            .chain([&crate::provenance::TABLE])
            .filter(|table| table.uses_live_map())
        {
            let mut level0 = 0;
            let mut present = false;
            for file in partition
                .files
                .iter()
                .filter(|file| file.table == table.name)
            {
                present = true;
                level0 += usize::from(file.level == 0);
            }
            if present {
                candidates.push((manifests.len(), table, level0));
            }
        }
        manifests.push(partition);
    }

    // Rank from manifest metadata before reading live maps or Parquet. A
    // recurring cold merge must yield to a table over the level-0 threshold.
    candidates.sort_unstable_by_key(|&(index, table, level0)| {
        (Reverse(level0), &manifests[index].dt, table.name)
    });
    for (index, table, level0) in candidates {
        if !proceed() {
            return Ok(None);
        }
        let partition = &mut manifests[index];
        let cold = partition.dt != UNKNOWN_DT && partition.dt.as_str() < today;
        let mut files: Vec<_> = partition
            .files
            .iter_mut()
            .filter(|file| file.table == table.name)
            .collect();
        let cold_merge = cold
            && files.len() > policy.cold_partition_max_files
            && (level0 != 0
                || (files.iter().map(|file| file.memory).sum::<u64>() <= policy.max_input_bytes
                    && files.iter().map(|file| file.bytes).sum::<u64>()
                        <= policy.level1_max_bytes));
        let mut live = None;
        let mut counted = false;
        let mut memory = 0u64;
        if !cold_merge {
            for file in files
                .iter_mut()
                .filter(|file| file.level == 1 && file.dead.is_none())
            {
                if counted && memory.saturating_add(file.memory) > policy.max_input_bytes {
                    break;
                }
                if !proceed() {
                    return Ok(None);
                }
                if live.is_none() {
                    live = Some(load_live(&partition.dt)?);
                }
                let Some(dead) = count_dead(
                    analytics,
                    file,
                    table,
                    live.as_deref().expect("loaded partition"),
                    proceed,
                )?
                else {
                    return Ok(None);
                };
                file.dead = Some(dead);
                counted = true;
                memory = memory.saturating_add(file.memory);
            }
        }
        let inputs = choose_inputs(files.iter().map(|file| &**file), cold_merge, policy);
        if !inputs.is_empty() || counted {
            let live = if inputs.is_empty() {
                None
            } else {
                Some(match live {
                    Some(live) => live.into_owned(),
                    None => load_live(&partition.dt)?.into_owned(),
                })
            };
            return Ok(Some(Plan {
                table,
                partition: Some(manifests.swap_remove(index)),
                live,
                inputs,
            }));
        }
    }
    Ok(None)
}

fn choose_inputs<'a>(
    files: impl Iterator<Item = &'a FileEntry>,
    cold_merge: bool,
    policy: &CompactionPolicy,
) -> Vec<FileEntry> {
    let (mut level0, level1): (Vec<_>, Vec<_>) = files.partition(|file| file.level == 0);
    if !cold_merge && level0.len() <= policy.level0_max_files {
        level0.clear();
    }
    level0.sort_by_key(|file| file.generation);
    let dirty = |file: &FileEntry| {
        dead_of(file).saturating_mul(100) > file.rows.saturating_mul(policy.dead_row_percent)
    };
    level0.extend(level1.iter().enumerate().filter_map(|(index, &file)| {
        let nearby = index
            .checked_sub(1)
            .and_then(|i| level1.get(i))
            .is_some_and(|f| dirty(f))
            || level1.get(index + 1).is_some_and(|f| dirty(f));
        (cold_merge || dirty(file) || (dead_of(file) > 0 && nearby)).then_some(file)
    }));
    let mut inputs = Vec::new();
    let mut memory = 0u64;
    for file in level0 {
        memory = memory.saturating_add(file.memory);
        if !inputs.is_empty() && memory > policy.max_input_bytes {
            break;
        }
        inputs.push(file.clone());
    }
    inputs
}

fn count_dead(
    analytics: &Path,
    file: &FileEntry,
    table: &Table,
    live: &LivePartition,
    proceed: &mut impl FnMut() -> bool,
) -> Result<Option<u64>> {
    let mut dead = 0;
    let mut stopped = false;
    visit_batches(
        &checked_path(analytics, &file.path)?,
        Some(&[SESSION_COLUMN, GEN_COLUMN]),
        |batch| {
            if !proceed() {
                stopped = true;
            }
            if !stopped {
                dead += live_flags(&batch, table, live)?
                    .into_iter()
                    .filter(|live| !live)
                    .count() as u64;
            }
            Ok(())
        },
    )?;
    Ok((!stopped).then_some(dead))
}

fn live_flags(batch: &RecordBatch, table: &Table, live: &LivePartition) -> Result<Vec<bool>> {
    let sessions = string_column(batch, SESSION_COLUMN)?;
    let generations = int_column(batch, GEN_COLUMN)?;
    Ok((0..batch.num_rows())
        .map(|row| {
            live.get(sessions.value(row))
                .and_then(|entry| match table.partition {
                    PartitionKind::EventTime(_) => entry.event_gen,
                    PartitionKind::SessionGrain(_) => entry.session_gen,
                    PartitionKind::None | PartitionKind::DerivedDt => None,
                })
                == Some(generations.value(row))
        })
        .collect())
}

fn stage_outputs(
    analytics: &Path,
    staging: &Staging,
    plan: &Plan,
    policy: &CompactionPolicy,
    proceed: &mut impl FnMut() -> bool,
) -> Result<Option<Vec<FileEntry>>> {
    let schema: SchemaRef = Arc::new(plan.table.file_schema());
    let mut batches = Vec::new();
    for file in &plan.inputs {
        if !proceed() {
            return Ok(None);
        }
        for batch in read_batches(&checked_path(analytics, &file.path)?, None)? {
            if !proceed() {
                return Ok(None);
            }
            let batch = if let Some(live) = &plan.live {
                let flags = BooleanArray::from(live_flags(&batch, plan.table, live)?);
                filter_record_batch(&batch, &flags)?
            } else {
                batch
            };
            batches.push(batch);
        }
    }
    let merged = concat_batches(&schema, &batches)?;
    drop(batches);
    if merged.num_rows() == 0 {
        return Ok(Some(Vec::new()));
    }
    let order = UInt32Array::from(sort_order(plan.table, &merged)?);
    let sorted = take_record_batch(&merged, &order)?;
    drop(merged);
    let total = sorted.num_rows();
    let step = policy.chunk_rows.max(1);
    let mut groups: Vec<(usize, usize)> = (0..total)
        .step_by(step)
        .map(|offset| (offset, step.min(total - offset)))
        .collect();
    let mut outputs = Vec::new();
    let mut next = 0;
    while next < groups.len() {
        if !proceed() {
            return Ok(None);
        }
        let path = format!("{}.parquet", outputs.len());
        let run = WriteRun {
            path: staging.path.join(&path),
            schema: &schema,
            sorted: &sorted,
            groups: &groups[next..],
            cap: policy.level1_max_bytes,
        };
        let Some((written, taken, low, high)) = run.write()? else {
            let (offset, len) = groups[next];
            if len == 1 {
                return Err(Error::invalid(
                    "a single row exceeds the compaction output cap",
                ));
            }
            let first = len / 2;
            groups[next] = (offset, first);
            groups.insert(next + 1, (offset + first, len - first));
            continue;
        };
        next += taken;
        outputs.push(FileEntry {
            table: plan.table.name.to_owned(),
            path,
            level: 1,
            generation: 0,
            min_row_gen: low as u64,
            max_row_gen: high as u64,
            rows: written.rows,
            bytes: written.bytes,
            memory: written.memory,
            dead: Some(0),
        });
    }
    sync_dir(&staging.path)?;
    Ok(Some(outputs))
}

fn install_outputs(
    analytics: &Path,
    staging: &Staging,
    manifest: &mut Manifest,
    mut plan: Plan,
    outputs: Vec<FileEntry>,
) -> Result<(Option<PartitionManifest>, Vec<String>)> {
    let generation = manifest.generation + 1;
    let mut directory = plan.table.name.to_owned();
    let files = if let Some(partition) = &mut plan.partition {
        directory.push_str(&format!("/dt={}", partition.dt));
        partition.partition_version += 1;
        &mut partition.files
    } else {
        &mut manifest.global_files
    };
    let dropped: HashSet<_> = plan.inputs.into_iter().map(|file| file.path).collect();
    files.retain(|file| !dropped.contains(&file.path));
    if !outputs.is_empty() {
        let output_dir = analytics.join(&directory);
        for mut output in outputs {
            let path = format!("{directory}/g{generation}-{}", output.path);
            fs::rename(staging.path.join(&output.path), analytics.join(&path))?;
            output.path = path;
            output.generation = generation;
            files.push(output);
        }
        sync_dir(&output_dir)?;
    }
    if !dropped.is_empty() {
        manifest.generation = generation;
    }
    Ok((plan.partition, dropped.into_iter().collect()))
}

const COMPACT_STAGING: &str = ".compact-staging";

struct Staging {
    path: PathBuf,
    _lock: LockGuard,
}

impl Staging {
    fn new(analytics: &Path) -> Result<Self> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let parent = analytics.join(COMPACT_STAGING);
        fs::create_dir_all(&parent)?;
        loop {
            let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("pid-{}-{seq}", std::process::id()));
            match fs::create_dir(&path) {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                result => result?,
            }
            let file = File::create(path.join(".lock"))?;
            return Ok(Self {
                path,
                _lock: LockGuard::acquire(file, true)?,
            });
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn retire_staging(analytics: &Path) -> Result<()> {
    let parent = analytics.join(COMPACT_STAGING);
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || entry
                .metadata()?
                .modified()?
                .elapsed()
                .unwrap_or_default()
                .as_millis()
                < RETIREMENT_DELAY_MS as u128
        {
            continue;
        }
        let path = entry.path();
        let lock = match OpenOptions::new().write(true).open(path.join(".lock")) {
            Ok(file) => match LockGuard::acquire(file, true) {
                Ok(lock) => Some(lock),
                Err(Error::WriterBusy) => continue,
                Err(error) => return Err(error),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        match fs::remove_dir_all(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            result => result?,
        }
        drop(lock);
    }
    Ok(())
}

fn dead_of(file: &FileEntry) -> u64 {
    file.dead.unwrap_or(0)
}

/// One output file: as many of the next row groups as fit under the byte cap.
struct WriteRun<'a> {
    path: std::path::PathBuf,
    schema: &'a SchemaRef,
    sorted: &'a RecordBatch,
    groups: &'a [(usize, usize)],
    cap: u64,
}

impl WriteRun<'_> {
    /// Writes the file and returns what it holds, how many row groups it took and
    /// the range of `_gen` it covers.
    ///
    /// Before each row group the bytes so far and a prediction from the average row
    /// size are checked against the cap. The prediction can be wrong for variable
    /// data, so the finished file is measured, footer included; if it is over the
    /// cap, the file is written again with one row group fewer. An oversized first
    /// group is returned to the caller for subdivision.
    fn write(&self) -> Result<Option<(Written, usize, i64, i64)>> {
        let mut limit = self.groups.len();
        loop {
            let mut out = OutFile::create(&self.path, self.schema.clone())?;
            let (mut low, mut high) = (i64::MAX, i64::MIN);
            let mut taken = 0;
            for &(offset, len) in &self.groups[..limit] {
                if taken > 0 {
                    let predicted = out.size() * len as u64 / out.rows().max(1);
                    let footer = FOOTER_BASE_BYTES + FOOTER_PER_GROUP_BYTES * (taken as u64 + 1);
                    if out.size() + predicted + footer > self.cap {
                        break;
                    }
                }
                let slice = self.sorted.slice(offset, len);
                let generations = int_column(&slice, GEN_COLUMN)?;
                low = low.min(min(generations).unwrap_or(i64::MAX));
                high = high.max(max(generations).unwrap_or(i64::MIN));
                // Materialize the slice so its buffers reflect the rows in this group.
                let indices = UInt32Array::from_iter_values(0..len as u32);
                let materialized = take_record_batch(&slice, &indices)?;
                out.write_group(&materialized, materialized.get_array_memory_size() as u64)?;
                taken += 1;
            }
            let written = out.finish()?;
            if written.bytes > self.cap {
                if taken == 1 {
                    return Ok(None);
                }
                limit = taken - 1;
                continue;
            }
            return Ok(Some((written, taken, low, high)));
        }
    }
}

/// Row order by namespace (the first UID component), then the table's start time.
/// Equal keys keep their input order, so a repeated merge is deterministic.
pub(crate) fn sort_order(table: &Table, batch: &RecordBatch) -> Result<Vec<u32>> {
    let sessions = match table.column(SESSION_COLUMN) {
        Some(_) => Some(string_column(batch, SESSION_COLUMN)?),
        None => None,
    };
    let times = match table.sort_time {
        Some(name) => Some(
            batch
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<TimestampMillisecondArray>())
                .ok_or_else(|| Error::invalid(format!("column {name} is not a timestamp")))?,
        ),
        None => None,
    };
    let namespace = |row: usize| {
        sessions.map_or("", |sessions| {
            let uid = sessions.value(row);
            uid.split('/').next().unwrap_or(uid)
        })
    };
    let time = |row: usize| times.map_or(0, |times| times.value(row));
    let mut order: Vec<u32> = (0..batch.num_rows() as u32).collect();
    order.sort_by(|a, b| {
        let (a, b) = (*a as usize, *b as usize);
        namespace(a)
            .cmp(namespace(b))
            .then_with(|| time(a).cmp(&time(b)))
    });
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parquet_io::READS;
    use crate::schema::FACT_STEP;
    use crate::store::{RETIREMENT_DELAY_MS, SourceMissing, TableBatch, Update, read_manifest};
    use crate::testutil::{
        FACT_TABLES, TestClock, all_rows, live_steps, noise, replace_column, rows_of, sample,
        update, update_all,
    };

    fn open(dir: &std::path::Path) -> Store<Arc<TestClock>> {
        Store::open_with_clock(dir, TestClock::new(0)).unwrap()
    }

    fn policy() -> CompactionPolicy {
        CompactionPolicy {
            level0_max_files: 2,
            cold_partition_max_files: 1,
            level1_max_bytes: u64::MAX,
            dead_row_percent: 30,
            chunk_rows: 2,
            max_input_bytes: u64::MAX,
        }
    }

    /// One row group per file: every row group is its own level-1 file.
    fn one_group_per_file(chunk_rows: usize) -> CompactionPolicy {
        CompactionPolicy {
            level1_max_bytes: 64 * 1024,
            chunk_rows,
            ..policy()
        }
    }

    fn levels(store: &Store<Arc<TestClock>>, level: u8) -> Vec<FileEntry> {
        store
            .files_of(FACT_STEP.name)
            .filter(|file| file.level == level)
            .cloned()
            .collect()
    }

    fn session(index: usize) -> String {
        format!("m1/claude/s{index:03}")
    }

    /// Publishes sessions `range` (one row each) as one generation.
    fn publish_range(store: &mut Store<Arc<TestClock>>, range: std::ops::Range<usize>, tag: &str) {
        let names: Vec<String> = range.map(session).collect();
        let sessions: Vec<(&str, usize)> = names.iter().map(|name| (name.as_str(), 1)).collect();
        let mut update = update(&sessions, tag, 0);
        update
            .tables
            .retain(|item| item.table.name == FACT_STEP.name);
        store.publish(&update).unwrap();
    }

    #[test]
    fn largest_level0_backlog_precedes_cold_merges() {
        let partition = |dt: &str, level0: u64, level1: u64| PartitionManifest {
            dt: dt.into(),
            partition_version: 1,
            files: (0..level0 + level1)
                .map(|index| FileEntry {
                    table: FACT_STEP.name.into(),
                    path: format!("fact_step/dt={dt}/g{index}.parquet"),
                    level: u8::from(index >= level0),
                    generation: index,
                    min_row_gen: index,
                    max_row_gen: index,
                    rows: 1,
                    bytes: 1,
                    memory: 1,
                    dead: Some(0),
                })
                .collect(),
        };
        let select_dates = |dates: Vec<PartitionManifest>| {
            select(
                Path::new(""),
                &Manifest::empty(),
                dates.into_iter().map(Ok),
                |_| Ok(Cow::Owned(LivePartition::new())),
                "2026-12-06",
                &policy(),
                &mut || true,
            )
            .unwrap()
            .unwrap()
        };
        let cold = partition("2026-11-30", 1, 1);
        let plan = select_dates(vec![
            cold.clone(),
            partition("2026-12-04", 3, 0),
            partition("2026-12-05", 4, 0),
            partition("2026-12-06", 4, 0),
        ]);
        assert_eq!(plan.partition.unwrap().dt, "2026-12-05");
        assert_eq!(plan.inputs.len(), 4);

        let plan = select_dates(vec![
            cold.clone(),
            partition("2026-12-05", 3, 0),
            partition("2026-12-06", 4, 0),
        ]);
        assert_eq!(plan.partition.unwrap().dt, "2026-12-06");
        assert_eq!(plan.inputs.len(), 4);

        let plan = select_dates(vec![cold, partition("2026-12-06", 2, 0)]);
        assert_eq!(plan.partition.unwrap().dt, "2026-11-30");
        assert_eq!(plan.inputs.len(), 2);
    }

    #[test]
    fn cold_date_converges_without_rereading_clean_partitions() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(172_800_000);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        for suffix in ["a", "b"] {
            store
                .publish(&update(&[(&format!("m1/claude/{suffix}"), 1)], suffix, 0))
                .unwrap();
        }
        let uncommitted_generation = store.manifest().generation + 1;
        let orphan = store
            .analytics_dir()
            .join("fact_step/dt=1970-01-01")
            .join(format!("g{uncommitted_generation}-orphan.parquet"));
        fs::write(&orphan, b"incomplete").unwrap();
        drop(store);
        while compact_off_lock(
            dir.path(),
            &clock,
            &CompactionPolicy::default(),
            Duration::ZERO,
            || false,
            || {},
        )
        .unwrap()
        .is_some()
        {}
        assert!(!orphan.exists());
        READS.with(|reads| reads.set(0));
        assert_eq!(
            compact_off_lock(
                dir.path(),
                &clock,
                &CompactionPolicy::default(),
                Duration::ZERO,
                || false,
                || {}
            )
            .unwrap(),
            None
        );
        assert_eq!(READS.with(|reads| reads.get()), 0);
        let store = Store::open_with_clock(dir.path(), clock).unwrap();
        let unpublished = &store.manifest().unpublished;
        assert!(!unpublished.is_empty());
        assert!(unpublished.values().all(|at| *at == Some(store.now_ms())));
        assert_eq!(levels(&store, 1).len(), 1);
        assert!(levels(&store, 0).is_empty());
        assert_eq!(live_steps(&store).len(), 2);
    }

    #[test]
    fn concurrent_publish_to_the_compacted_date_defers_installation() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(172_800_000);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        for suffix in ["a", "b"] {
            store
                .publish(&update(&[(&format!("m1/claude/{suffix}"), 1)], suffix, 0))
                .unwrap();
        }
        let staging = store.analytics_dir().join(COMPACT_STAGING);
        drop(store);
        let mut published = false;
        let result = compact_off_lock(
            dir.path(),
            &clock,
            &CompactionPolicy::default(),
            Duration::ZERO,
            || false,
            || {
                if !published
                    && staging
                        .read_dir()
                        .is_ok_and(|mut dirs| dirs.next().is_some())
                {
                    let mut writer = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
                    writer
                        .publish(&update(&[("m1/claude/a", 2)], "concurrent", 0))
                        .unwrap();
                    published = true;
                }
            },
        )
        .unwrap();
        assert!(published);
        assert_eq!(result, None);
        assert!(staging.read_dir().unwrap().next().is_none());
        let store = Store::open_with_clock(dir.path(), clock).unwrap();
        assert!(levels(&store, 1).is_empty());
        assert_eq!(store.manifest().generation, 3);
        assert_eq!(live_steps(&store).len(), 3);
    }

    #[test]
    fn retirement_keeps_an_active_staging_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let active = Staging::new(store.analytics_dir()).unwrap();
        let old = std::time::SystemTime::now()
            - Duration::from_millis(RETIREMENT_DELAY_MS as u64 + 1_000);
        let abandoned = active.path.with_file_name("pid-abandoned");
        fs::create_dir(&abandoned).unwrap();
        File::create(abandoned.join(".lock")).unwrap();
        for path in [&active.path, &abandoned] {
            File::open(path).unwrap().set_modified(old).unwrap();
        }
        store.retire().unwrap();
        assert!(active.path.is_dir());
        assert!(!abandoned.exists());
    }

    #[test]
    fn cancellation_during_compaction_keeps_the_published_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for index in 0..3 {
            publish_range(&mut store, index..index + 1, &format!("checkpoint-{index}"));
        }
        let generation = store.manifest().generation;
        let ticks = std::cell::Cell::new(0);
        assert_eq!(
            store
                .compact_with_progress(
                    &policy(),
                    || ticks.get() >= 5,
                    || ticks.set(ticks.get() + 1)
                )
                .unwrap(),
            None
        );
        assert_eq!(ticks.get(), 5);
        assert_eq!(store.manifest().generation, generation);
        assert!(store.compact(&policy()).unwrap().is_some());
    }

    #[test]
    fn level_zero_merges_only_above_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        store
            .publish(&update(&[("m1/claude/a", 1)], "a", 0))
            .unwrap();
        store
            .publish(&update(&[("m1/claude/b", 1)], "b", 0))
            .unwrap();
        assert_eq!(store.compact(&policy()).unwrap(), None);
        assert_eq!(store.manifest().generation, 2);

        store
            .publish(&update(&[("m1/claude/c", 1)], "c", 0))
            .unwrap();
        assert_eq!(store.compact(&CompactionPolicy::default()).unwrap(), None);
        assert_eq!(store.compact(&policy()).unwrap(), Some(4));
        assert_eq!(store.compact(&policy()).unwrap(), Some(5));
        assert!(levels(&store, 0).is_empty());
        assert_eq!(levels(&store, 1).len(), 1);
    }

    #[test]
    fn complete_row_multisets_are_identical_before_and_after_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let names = ["m1/claude/a", "m1/claude/b", "m1/claude/c"];
        store
            .publish(&update_all(&[(names[0], 2), (names[1], 2)], "old", 0))
            .unwrap();
        store
            .publish(&update_all(&[(names[0], 3)], "new", 10))
            .unwrap();
        let mut last = update_all(&[(names[2], 1)], "c", 20);
        last.removed_sessions.push(names[1].to_owned());
        store.publish(&last).unwrap();
        store
            .publish(&update_all(&[("m1/claude/d", 2)], "d", 30))
            .unwrap();

        let before = all_rows(&store, &FACT_TABLES);
        assert_eq!(before[0].values().sum::<usize>(), 3 + 1 + 2);
        // Labels are append-only: all four publishes' labels stay.
        assert_eq!(before[5].values().sum::<usize>(), 4);

        while store.compact(&policy()).unwrap().is_some() {}
        assert_eq!(all_rows(&store, &FACT_TABLES), before);
        for table in FACT_TABLES {
            let files: Vec<_> = store.files_of(table.name).collect();
            assert!(!files.is_empty());
            assert!(files.iter().all(|file| file.level == 1), "{}", table.name);
        }
        let reopened = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(&reopened, store.manifest());
    }

    #[test]
    fn managed_antigravity_fact_compaction_preserves_live_rows() {
        use crate::schema::{FACT_ANTIGRAVITY_RUN, FACT_ANTIGRAVITY_TRANSCRIPT_STEP};

        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let tables = [&FACT_ANTIGRAVITY_RUN, &FACT_ANTIGRAVITY_TRANSCRIPT_STEP];
        let uid = "m1/antigravity/a";
        for (tag, time) in [("first", 1), ("second", 2), ("current", 3)] {
            let sessions = [(uid, 2)];
            let mut update = update(&sessions, tag, time);
            update.tables.extend(tables.iter().map(|&table| TableBatch {
                table,
                batch: sample(table, &sessions, tag, time),
            }));
            store.publish(&update).unwrap();
        }
        let before = all_rows(&store, &tables);
        assert!(before.iter().all(|rows| rows.values().sum::<usize>() == 2));

        while store.compact(&policy()).unwrap().is_some() {}

        assert_eq!(all_rows(&store, &tables), before);
        for table in tables {
            let files: Vec<_> = store.files_of(table.name).collect();
            assert_eq!(files.len(), 1, "{}", table.name);
            assert_eq!(files[0].level, 1, "{}", table.name);
        }
    }

    #[test]
    fn a_repeated_compaction_is_a_no_op_that_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for (index, session) in ["a", "b", "c", "d"].into_iter().enumerate() {
            let uid = format!("m1/claude/{session}");
            store
                .publish(&update_all(&[(uid.as_str(), 2)], "x", index as i64))
                .unwrap();
        }
        while store.compact(&policy()).unwrap().is_some() {}
        let first = store.manifest().generation;
        let manifest = store.manifest().clone();

        READS.with(|reads| reads.set(0));
        assert_eq!(store.compact(&policy()).unwrap(), None);
        assert_eq!(READS.with(|reads| reads.get()), 0);
        assert_eq!(store.manifest(), &manifest);
        assert_eq!(store.manifest().generation, first);
        assert_eq!(read_manifest(dir.path()).unwrap().as_ref(), Some(&manifest));
    }

    #[test]
    fn level_one_files_are_sorted_by_namespace_then_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        store
            .publish(&update(&[("z/claude/a", 2)], "x", 50))
            .unwrap();
        store
            .publish(&update(&[("a/claude/b", 2)], "x", 40))
            .unwrap();
        store
            .publish(&update(&[("a/claude/c", 2)], "x", 10))
            .unwrap();
        while store.compact(&policy()).unwrap().is_some() {}

        let files = levels(&store, 1);
        let batches = read_batches(&store.analytics_dir().join(&files[0].path), None).unwrap();
        let mut order = Vec::new();
        for batch in &batches {
            let sessions = string_column(batch, SESSION_COLUMN).unwrap();
            order.extend((0..batch.num_rows()).map(|row| sessions.value(row).to_owned()));
        }
        let expected = ["a/claude/c", "a/claude/c", "a/claude/b", "a/claude/b"];
        assert_eq!(&order[..4], &expected);
        assert_eq!(order[4], "z/claude/a");
    }

    #[test]
    fn a_level_one_file_is_rewritten_only_above_thirty_percent_dead() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let wide = CompactionPolicy {
            chunk_rows: 1000,
            ..policy()
        };
        publish_range(&mut store, 0..40, "x");
        publish_range(&mut store, 40..80, "x");
        publish_range(&mut store, 80..100, "x");
        while store.compact(&wide).unwrap().is_some() {}
        let merged = levels(&store, 1);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].rows, 100);

        // Exactly 30 of 100 rows dead: not rewritten.
        publish_range(&mut store, 0..30, "y");
        let generation = store.manifest().generation;
        assert_eq!(store.compact(&wide).unwrap(), Some(generation));
        while store.compact(&wide).unwrap().is_some() {}
        assert_eq!(store.manifest().generation, generation);
        assert_eq!(levels(&store, 1)[0].path, merged[0].path);
        assert_eq!(levels(&store, 1)[0].dead, Some(30));

        // 31 of 100: rewritten, with only live rows.
        publish_range(&mut store, 30..31, "y");
        let before = all_rows(&store, &FACT_TABLES);
        store.compact(&wide).unwrap().expect("a generation");
        let rewritten = levels(&store, 1);
        assert_eq!(rewritten.len(), 1);
        assert_ne!(rewritten[0].path, merged[0].path);
        assert_eq!((rewritten[0].rows, rewritten[0].dead), (69, Some(0)));
        assert_eq!(all_rows(&store, &FACT_TABLES), before);
        while store.compact(&wide).unwrap().is_some() {}
    }

    #[test]
    fn dirty_files_are_rewritten_with_their_dead_row_neighbours_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for start in [0, 10, 20] {
            publish_range(&mut store, start..start + 10, "x");
        }
        let split = one_group_per_file(10);
        while store.compact(&split).unwrap().is_some() {}
        let files = levels(&store, 1);
        assert_eq!(files.len(), 3);

        // File A loses 4 of 10 rows, B loses 1, C none.
        let names: Vec<String> = (0..4).chain(10..11).map(session).collect();
        let rows: Vec<(&str, usize)> = names.iter().map(|name| (name.as_str(), 1)).collect();
        store.publish(&update_all(&rows, "y", 0)).unwrap();

        let before = all_rows(&store, &FACT_TABLES);
        store.compact(&split).unwrap().expect("a generation");
        let paths: Vec<String> = levels(&store, 1).into_iter().map(|f| f.path).collect();
        assert!(paths.contains(&files[2].path), "the clean file is kept");
        assert!(!paths.contains(&files[0].path));
        assert!(!paths.contains(&files[1].path));
        assert_eq!(all_rows(&store, &FACT_TABLES), before);
    }

    #[test]
    fn recount_of_invalidated_files_is_bounded_and_makes_progress() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for start in [0, 10, 20] {
            publish_range(&mut store, start..start + 10, "x");
        }
        let split = one_group_per_file(10);
        while store.compact(&split).unwrap().is_some() {}
        publish_range(&mut store, 0..30, "new");
        let before = store
            .files()
            .filter(|f| f.level == 1 && f.dead.is_none())
            .count();
        assert!(before > 1);
        let bounded = CompactionPolicy {
            max_input_bytes: 1,
            ..policy()
        };
        store.compact(&bounded).unwrap();
        let after = store
            .files()
            .filter(|f| f.level == 1 && f.dead.is_none())
            .count();
        assert_eq!(after, before - 1);
    }

    #[test]
    fn a_large_selection_is_processed_in_bounded_passes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for start in 0..6 {
            publish_range(&mut store, start..start + 1, "x");
        }
        let before = all_rows(&store, &FACT_TABLES);
        let bounded = CompactionPolicy {
            max_input_bytes: 1,
            ..policy()
        };

        // Each pass takes one file from the larger step or provenance backlog.
        let mut passes = 0;
        let mut taken = Vec::new();
        while store.compact(&bounded).unwrap().is_some() {
            passes += 1;
            taken.push(levels(&store, 0).len());
            assert!(passes < 10, "compaction does not converge");
        }
        assert_eq!(passes, 8);
        assert_eq!(taken, [5, 5, 4, 4, 3, 3, 2, 2]);
        assert_eq!(levels(&store, 1).len(), 4);
        assert_eq!(all_rows(&store, &FACT_TABLES), before);

        // With room for everything, one pass does it.
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for start in 0..6 {
            publish_range(&mut store, start..start + 1, "x");
        }
        store
            .compact(&policy())
            .unwrap()
            .expect("a step generation");
        store
            .compact(&policy())
            .unwrap()
            .expect("a provenance generation");
        assert_eq!(store.compact(&policy()).unwrap(), None);
    }

    #[test]
    fn output_files_stay_under_the_byte_cap_with_variable_length_data() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let cap = 300_000;
        for part in 0..3u64 {
            let name = session(part as usize);
            let rows = 2_000;
            let mut batch = sample(&FACT_STEP, &[(name.as_str(), rows)], "x", 0);
            batch = replace_column(
                &batch,
                "step_uid",
                noise(rows, 100 + part as usize * 60, 7 + part),
            );
            batch = replace_column(&batch, "turn_uid", noise(rows, 80, 99 + part));
            store
                .publish(&Update {
                    tables: vec![TableBatch {
                        table: &FACT_STEP,
                        batch,
                    }],
                    provenance: crate::testutil::provenance(std::iter::once(name.as_str())),
                    touched_sessions: vec![name],
                    ..Update::default()
                })
                .unwrap();
        }
        let before = rows_of(
            store.analytics_dir(),
            store.manifest(),
            store.live_map(),
            &FACT_STEP,
        )
        .unwrap();
        let capped = CompactionPolicy {
            level1_max_bytes: cap,
            chunk_rows: 400,
            ..policy()
        };
        store.compact(&capped).unwrap().expect("a generation");

        let files = levels(&store, 1);
        assert!(files.len() >= 2, "{} files", files.len());
        assert_eq!(files.iter().map(|file| file.rows).sum::<u64>(), 6_000);
        for file in &files {
            let actual = fs::metadata(store.analytics_dir().join(&file.path))
                .unwrap()
                .len();
            assert_eq!(file.bytes, actual);
            assert!(actual <= cap, "{} is {actual} bytes", file.path);
        }
        let after = rows_of(
            store.analytics_dir(),
            store.manifest(),
            store.live_map(),
            &FACT_STEP,
        )
        .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn single_row_larger_than_the_cap_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for start in 0..3 {
            publish_range(&mut store, start * 4..start * 4 + 4, "x");
        }
        let tiny = CompactionPolicy {
            level1_max_bytes: 1,
            chunk_rows: 4,
            ..policy()
        };
        assert!(store.compact(&tiny).is_err());
        assert_eq!(store.manifest().generation, 3);
    }

    #[test]
    fn compaction_unpublishes_its_inputs_for_later_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        for session in ["a", "b", "c"] {
            let uid = format!("m1/claude/{session}");
            store
                .publish(&update(&[(uid.as_str(), 1)], "x", 0))
                .unwrap();
        }
        let inputs = levels(&store, 0);
        while store.compact(&policy()).unwrap().is_some() {}
        for file in &inputs {
            assert!(store.manifest().unpublished.contains_key(&file.path));
            assert!(store.analytics_dir().join(&file.path).is_file());
        }
    }

    #[test]
    fn a_reader_on_an_older_manifest_is_undisturbed_by_compaction_and_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(0);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        for start in 0..3 {
            publish_range(&mut store, start..start + 1, "x");
        }
        let snapshot = read_manifest(dir.path()).unwrap().unwrap();
        let analytics = dir.path().join("analytics");
        let live = crate::store::read_live_map(dir.path(), &snapshot).unwrap();
        let read = || {
            FACT_TABLES
                .iter()
                .map(|table| rows_of(&analytics, &snapshot, &live, table).unwrap())
                .collect::<Vec<_>>()
        };
        let before = read();

        store.compact(&policy()).unwrap().expect("a generation");
        assert_eq!(read(), before);
        clock.advance(RETIREMENT_DELAY_MS - 1);
        store.retire().unwrap();
        assert_eq!(read(), before);
        assert_eq!(all_rows(&store, &FACT_TABLES), before);

        // The snapshot's cycle files are gone ten minutes after compaction dropped
        // them; the current manifest reads fine.
        clock.advance(1);
        assert!(!store.retire().unwrap().is_empty());
        assert!(rows_of(&analytics, &snapshot, &live, &FACT_STEP).is_err());
        assert_eq!(all_rows(&store, &FACT_TABLES), before);
    }

    #[test]
    fn source_missing_sessions_survive_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        let mut first = update(&[("m1/claude/a", 1)], "a", 0);
        first
            .source_missing
            .insert("m1/claude/a".to_owned(), SourceMissing { detected_at: 5 });
        store.publish(&first).unwrap();
        store
            .publish(&update(&[("m1/claude/b", 1)], "b", 0))
            .unwrap();
        store
            .publish(&update(&[("m1/claude/c", 1)], "c", 0))
            .unwrap();
        let expected = store.manifest().source_missing.clone();
        assert_eq!(expected.len(), 1);

        store.compact(&policy()).unwrap().expect("a generation");
        assert_eq!(store.manifest().source_missing, expected);
        let reopened = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(reopened.source_missing, expected);
    }

    #[test]
    fn live_steps_still_agree_after_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path());
        publish_range(&mut store, 0..2, "old");
        publish_range(&mut store, 0..1, "new");
        publish_range(&mut store, 2..3, "x");
        let before = live_steps(&store);
        store.compact(&policy()).unwrap().expect("a generation");
        assert_eq!(live_steps(&store), before);
    }
}
