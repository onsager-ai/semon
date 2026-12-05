//! Explicit v9 Parquet migration. The normal store reader accepts only the current schema.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{Array, UInt32Array};
use arrow::compute::{concat_batches, max, min, take_record_batch};
use arrow::record_batch::RecordBatch;
use serde::Serialize;

use crate::compact::sort_order;
use crate::durable;
use crate::export::open_lock;
use crate::historical_prices::HistoricalPrices;
use crate::parquet_io::{int_column, string_column, visit_batches, with_generation, write_file};
use crate::publish::rows_to_batch;
use crate::schema::{
    ASI_SCHEMA_VERSION, DIM_PRICE_OVERRIDE, GEN_COLUMN, PartitionKind, SESSION_COLUMN, UNKNOWN_DT,
    dt_from_ms,
};
use crate::store::{
    ANALYTICS_DIR, FileEntry, FlatManifest, LiveEntry, LivePartition, Manifest, PartitionManifest,
    Slice, TableBatch, WriterLock, checked_path, choose_session_dt, commit_manifest,
    create_durable_dir, storage_table, sync_dir, time_column, write_live_map, write_partition,
};
use crate::{Cell, Error, Result};

const CHUNK_DTS: usize = 7;

#[derive(Debug, Serialize)]
pub struct MigrateV9Summary {
    pub generation: u64,
    pub sessions: usize,
    pub partitions: usize,
    pub price_overrides: usize,
}

/// Seed an empty destination from the v9 snapshot, leaving its source in place.
pub fn migrate_v9_to_v10(
    from: &Path,
    to: &Path,
    custody_v5: Option<&Path>,
    namespace: Option<&str>,
) -> Result<MigrateV9Summary> {
    let from = from.canonicalize()?;
    let to = destination(&from, to)?;
    let _source = open_lock(&from, false)?;
    let source = from.join(ANALYTICS_DIR);
    let manifest_path = checked_path(&source, "manifest.json")?;
    let flat: FlatManifest = serde_json::from_slice(&fs::read(manifest_path)?)?;
    if flat.schema_version != 9 {
        return Err(Error::invalid(
            "migration source must be an ASI schema v9 store",
        ));
    }
    validate_source_paths(&source, &flat)?;
    let live = flat.read_live(&source)?;
    crate::provenance::validate_flat(&source, &flat.files, &live)?;
    let custody = if let Some(bundle) = custody_v5 {
        let namespace = namespace
            .or_else(|| {
                (flat.origin_incarnations.len() == 1)
                    .then(|| {
                        flat.origin_incarnations
                            .first_key_value()
                            .map(|(key, _)| key.as_str())
                    })
                    .flatten()
            })
            .ok_or_else(|| {
                Error::invalid("supply --namespace for v5 custody in a multi-origin store")
            })?;
        let incarnation = flat
            .origin_incarnations
            .get(namespace)
            .ok_or_else(|| Error::invalid("custody namespace is absent from the v9 store"))?;
        Some(HistoricalPrices::read(bundle, namespace, incarnation)?)
    } else {
        None
    };
    let (session_dates, dates) = discover(&source, &flat, &live)?;

    let _destination = WriterLock::acquire(&to)?;
    if fs::read_dir(&to)?.any(|entry| {
        entry.is_err() || entry.is_ok_and(|entry| entry.file_name() != "analytics.lock")
    }) {
        return Err(Error::invalid(
            "migration destination changed while opening the source",
        ));
    }
    let analytics = to.join(ANALYTICS_DIR);
    create_durable_dir(&analytics)?;
    let mut manifest = Manifest {
        generation: flat.generation,
        schema_version: ASI_SCHEMA_VERSION,
        versions: flat.versions.clone(),
        checkpoints: flat.checkpoints.clone(),
        origin_incarnations: flat.origin_incarnations.clone(),
        origin_identities: flat.origin_identities.clone(),
        t3_snapshots: flat.t3_snapshots.clone(),
        source_checkpoints: flat.source_checkpoints.clone(),
        durable_revision: flat.durable_revision,
        source_missing: flat.source_missing.clone(),
        ..Manifest::empty()
    };
    for file in flat
        .files
        .iter()
        .filter(|file| storage_table(&file.table).is_some_and(|table| !table.is_partitioned()))
    {
        copy_regular(&source, &analytics, &file.path, true)?;
        manifest.global_files.push(file.clone());
    }
    let mut price_overrides = 0;
    if let Some(custody) = custody {
        let rows: Vec<_> = custody
            .override_rows()?
            .into_iter()
            .map(|row| {
                BTreeMap::from([
                    ("step_uid", Cell::Text(Some(row.step_uid))),
                    ("evidence_sha256", Cell::Text(Some(row.evidence_sha256))),
                    ("usd_est", Cell::Float(Some(row.usd_est))),
                    ("input_usd", Cell::Float(row.input_usd)),
                    ("cache_read_usd", Cell::Float(row.cache_read_usd)),
                    ("cache_write_usd", Cell::Float(row.cache_write_usd)),
                    ("output_usd", Cell::Float(row.output_usd)),
                    ("override_version", Cell::Text(Some(row.override_version))),
                    ("override_source", Cell::Text(Some(row.override_source))),
                ])
            })
            .collect();
        if !rows.is_empty() {
            price_overrides = rows.len();
            let batch = rows_to_batch(&DIM_PRICE_OVERRIDE, &rows)?;
            let batch = with_generation(&DIM_PRICE_OVERRIDE, &batch, flat.generation as i64)?;
            manifest.global_files.push(write_l1(
                &analytics,
                DIM_PRICE_OVERRIDE.name,
                None,
                flat.generation,
                &batch,
            )?);
        }
    }

    let mut sessions_by_date: HashMap<&str, LivePartition> = HashMap::new();
    for (uid, date) in &session_dates {
        sessions_by_date.entry(date).or_default().insert(
            uid.clone(),
            LiveEntry {
                session_gen: Some(live[uid]),
                ..LiveEntry::default()
            },
        );
    }
    for chunk in dates.chunks(CHUNK_DTS) {
        let mut days: BTreeMap<&str, DateBatches> = chunk
            .iter()
            .map(|date| (date.as_str(), BTreeMap::new()))
            .collect();
        for file in &flat.files {
            let table = storage_table(&file.table).expect("validated source table");
            if !table.is_partitioned() {
                continue;
            }
            visit_live(&source, file, &live, |batch, uids, rows| {
                let mut indices: HashMap<&str, Vec<u32>> = HashMap::new();
                let times = match table.partition {
                    PartitionKind::EventTime(column) => Some(time_column(batch, column)?),
                    _ => None,
                };
                for row in rows {
                    let event_date;
                    let date = if let Some(times) = times {
                        event_date = dt_from_ms(times.is_valid(row).then(|| times.value(row)));
                        event_date.as_str()
                    } else {
                        session_dates[uids.value(row)].as_str()
                    };
                    if let Some((&date, _)) = days.get_key_value(date) {
                        indices.entry(date).or_default().push(row as u32);
                    }
                }
                for (date, indices) in indices {
                    days.get_mut(date)
                        .expect("selected date")
                        .entry(table.name)
                        .or_default()
                        .push(take_record_batch(batch, &UInt32Array::from(indices))?);
                }
                Ok(())
            })?;
        }
        let mut written_partitions = BTreeMap::new();
        let mut written_live = BTreeMap::new();
        for date in chunk {
            let tables = days.remove(date.as_str()).expect("selected date");
            let mut entries = sessions_by_date.remove(date.as_str()).unwrap_or_default();
            let partition = write_day(
                &analytics,
                date,
                flat.generation,
                tables,
                &live,
                &mut entries,
            )?;
            let live_path = format!("live/dt={date}/g{}.parquet", flat.generation);
            write_live_map(&analytics.join(&live_path), &entries)?;
            let reference = write_partition(&analytics, &partition, live_path)?;
            manifest.partitions.insert(date.clone(), reference);
            written_partitions.insert(date.clone(), partition);
            written_live.insert(date.clone(), entries);
        }
        let session_count = written_live
            .values()
            .flat_map(|entries| entries.values())
            .filter(|entry| entry.session_gen.is_some())
            .count();
        crate::provenance::validate(
            &analytics,
            &written_partitions,
            &written_live,
            session_count,
        )?;
    }

    copy_sidecars(&from, &to, &source, &analytics)?;
    commit_manifest(&analytics, &manifest)?;
    sync_dir(&to)?;
    if let Some(parent) = to.parent() {
        sync_dir(parent)?;
    }
    Ok(MigrateV9Summary {
        generation: manifest.generation,
        sessions: live.len(),
        partitions: manifest.partitions.len(),
        price_overrides,
    })
}

type DateBatches = BTreeMap<&'static str, Vec<RecordBatch>>;

fn destination(from: &Path, to: &Path) -> Result<PathBuf> {
    let name = to
        .file_name()
        .ok_or_else(|| Error::invalid("invalid migration destination"))?;
    let parent = to
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let to = parent.join(name);
    if to.starts_with(from) || from.starts_with(&to) {
        return Err(Error::invalid("migration source and destination overlap"));
    }
    match fs::symlink_metadata(&to) {
        Ok(info) if info.is_dir() && fs::read_dir(&to)?.next().is_none() => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(Error::invalid(
                "migration destination must be absent or an empty directory",
            ));
        }
        Err(error) => return Err(error.into()),
    }
    Ok(to)
}

fn validate_source_paths(source: &Path, flat: &FlatManifest) -> Result<()> {
    let mut paths = BTreeSet::new();
    for file in &flat.files {
        let table = storage_table(&file.table)
            .filter(|table| table.name != DIM_PRICE_OVERRIDE.name)
            .ok_or_else(|| Error::invalid("unknown v9 table"))?;
        let relative = file
            .path
            .strip_prefix(table.name)
            .and_then(|name| name.strip_prefix('/'));
        if !relative.is_some_and(|name| name.ends_with(".parquet") && !name.contains(['/', '\\']))
            || !paths.insert(&file.path)
            || file.generation > flat.generation
            || file.min_row_gen > file.max_row_gen
            || file.max_row_gen > file.generation
        {
            return Err(Error::invalid("invalid v9 file entry"));
        }
        let path = checked_path(source, &file.path)?;
        if fs::metadata(path)?.len() != file.bytes {
            return Err(Error::invalid("v9 file size differs from manifest"));
        }
    }
    if let Some(live) = &flat.live_map {
        if !live
            .strip_prefix("live/")
            .is_some_and(|name| name.ends_with(".parquet") && !name.contains(['/', '\\']))
        {
            return Err(Error::invalid("invalid v9 live map path"));
        }
    } else if flat.generation != 0 {
        return Err(Error::invalid("v9 publication lacks its live map"));
    }
    Ok(())
}

fn visit_live(
    source: &Path,
    file: &FileEntry,
    live: &HashMap<String, i64>,
    mut visit: impl FnMut(&RecordBatch, &arrow::array::StringArray, Vec<usize>) -> Result<()>,
) -> Result<()> {
    let table = storage_table(&file.table).expect("validated source table");
    visit_batches(&checked_path(source, &file.path)?, None, |batch| {
        if batch.schema().as_ref() != &table.file_schema() {
            return Err(Error::invalid(format!(
                "v9 {} does not match its schema",
                file.table
            )));
        }
        let uids = string_column(&batch, SESSION_COLUMN)?;
        let generations = int_column(&batch, GEN_COLUMN)?;
        let mut rows = Vec::new();
        for (row, (uid, generation)) in uids.iter().zip(generations.iter()).enumerate() {
            let (Some(uid), Some(generation)) = (uid, generation) else {
                return Err(Error::invalid(
                    "missing identity or generation in v9 partitioned row",
                ));
            };
            if !(file.min_row_gen..=file.max_row_gen).contains(&(generation as u64)) {
                return Err(Error::invalid("v9 row generation differs from manifest"));
            }
            // v9 rewrote dim_session as a whole table, including retained sessions.
            if live
                .get(uid)
                .is_some_and(|live_gen| file.table == "dim_session" || *live_gen == generation)
            {
                rows.push(row);
            }
        }
        visit(&batch, uids, rows)
    })
}

fn discover(
    source: &Path,
    flat: &FlatManifest,
    live: &HashMap<String, i64>,
) -> Result<(HashMap<String, String>, Vec<String>)> {
    let mut starts = HashMap::<String, (Option<String>, Option<String>)>::new();
    let mut first_event = HashMap::<String, String>::new();
    let mut dates = BTreeSet::new();
    for file in &flat.files {
        let table = storage_table(&file.table).expect("validated source table");
        let column = match table.partition {
            PartitionKind::EventTime(column) => column,
            PartitionKind::SessionGrain(column) if table.name != crate::provenance::TABLE.name => {
                column
            }
            _ => continue,
        };
        visit_live(source, file, live, |batch, uids, rows| {
            let times = time_column(batch, column)?;
            for row in rows {
                let uid = uids.value(row);
                let dt = dt_from_ms(times.is_valid(row).then(|| times.value(row)));
                if matches!(table.partition, PartitionKind::EventTime(_)) {
                    dates.insert(dt.clone());
                    if dt != UNKNOWN_DT {
                        let first = first_event
                            .entry(uid.to_owned())
                            .or_insert_with(|| dt.clone());
                        if dt < *first {
                            *first = dt;
                        }
                    }
                } else if dt != UNKNOWN_DT {
                    let starts = starts.entry(uid.to_owned()).or_default();
                    if table.name == "dim_session" {
                        starts.0 = Some(dt);
                    } else {
                        starts.1 = Some(dt);
                    }
                }
            }
            Ok(())
        })?;
    }
    let session_dates: HashMap<_, _> = live
        .keys()
        .map(|uid| {
            let dt = choose_session_dt(starts.get(uid), first_event.get(uid).map(String::as_str));
            dates.insert(dt.clone());
            (uid.clone(), dt)
        })
        .collect();
    let unknown = dates.remove(UNKNOWN_DT);
    let dates = dates
        .into_iter()
        .rev()
        .chain(unknown.then(|| UNKNOWN_DT.to_owned()))
        .collect();
    Ok((session_dates, dates))
}

fn write_day(
    analytics: &Path,
    date: &str,
    generation: u64,
    tables: DateBatches,
    v9_live: &HashMap<String, i64>,
    live: &mut LivePartition,
) -> Result<PartitionManifest> {
    let mut files = Vec::new();
    let mut event_tables = Vec::new();
    let mut slices: HashMap<String, Slice> = HashMap::new();
    for (name, batches) in tables {
        let table = storage_table(name).expect("validated source table");
        let mut batch = concat_batches(&Arc::new(table.file_schema()), &batches)?;
        drop(batches);
        if name == "dim_session" {
            // Its old generation was a dimension rewrite stamp. Session-grain views
            // bind the row to the session's original published generation instead.
            let uids = string_column(&batch, SESSION_COLUMN)?;
            let generations = arrow::array::Int64Array::from_iter_values(
                uids.iter().map(|uid| v9_live[uid.expect("validated UID")]),
            );
            let mut columns = batch.columns().to_vec();
            *columns.last_mut().expect("generated column") = Arc::new(generations);
            batch = RecordBatch::try_new(batch.schema(), columns)?;
        }
        let order = UInt32Array::from(sort_order(table, &batch)?);
        let sorted = take_record_batch(&batch, &order)?;
        files.push(write_l1(analytics, name, Some(date), generation, &sorted)?);

        if matches!(table.partition, PartitionKind::EventTime(_)) {
            let index = event_tables.len();
            let uids = string_column(&batch, SESSION_COLUMN)?;
            for (row, uid) in uids.iter().enumerate() {
                let uid = uid.expect("validated UID");
                slices
                    .entry(uid.to_owned())
                    .or_default()
                    .0
                    .entry(index)
                    .or_default()
                    .push(row as u32);
            }
            let columns = batch.columns()[..table.columns.len()].to_vec();
            let batch = RecordBatch::try_new(Arc::new(table.arrow_schema()), columns)?;
            event_tables.push(TableBatch { table, batch });
        }
    }
    for (uid, slice) in slices {
        let digest = slice.digest(&event_tables)?;
        let event_gen = v9_live[&uid];
        let entry = live.entry(uid).or_default();
        entry.event_gen = Some(event_gen);
        entry.event_digest = Some(digest);
    }
    Ok(PartitionManifest {
        dt: date.to_owned(),
        partition_version: 1,
        files,
    })
}

fn write_l1(
    analytics: &Path,
    table: &str,
    date: Option<&str>,
    generation: u64,
    batch: &RecordBatch,
) -> Result<FileEntry> {
    let dir = date.map_or_else(|| table.to_owned(), |date| format!("{table}/dt={date}"));
    create_durable_dir(&analytics.join(&dir))?;
    let path = format!("{dir}/g{generation}-0.parquet");
    let written = write_file(&analytics.join(&path), batch)?;
    sync_dir(&analytics.join(dir))?;
    let gens = int_column(batch, GEN_COLUMN)?;
    Ok(FileEntry {
        table: table.to_owned(),
        path,
        level: 1,
        generation,
        min_row_gen: min(gens).ok_or_else(|| Error::invalid("empty migration output"))? as u64,
        max_row_gen: max(gens).ok_or_else(|| Error::invalid("empty migration output"))? as u64,
        rows: written.rows,
        bytes: written.bytes,
        memory: written.memory,
        dead: Some(0),
    })
}

fn copy_sidecars(from: &Path, to: &Path, source: &Path, analytics: &Path) -> Result<()> {
    backup_durable(from, to)?;
    for name in [
        "analytics-namespace",
        "local-t3-telemetry.json",
        "local-t3-cursor.json.zst",
    ] {
        copy_regular(from, to, name, false)?;
    }
    for name in ["received-status.json", "received-rotation"] {
        copy_regular(source, analytics, name, false)?;
    }
    let dir = from.join("t3-telemetry");
    match fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.is_dir() => {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    return Err(Error::invalid("invalid v9 T3 telemetry shard"));
                }
                let name = entry.file_name();
                let name = name
                    .to_str()
                    .ok_or_else(|| Error::invalid("invalid T3 telemetry shard name"))?;
                copy_regular(from, to, &format!("t3-telemetry/{name}"), true)?;
            }
        }
        Ok(_) => return Err(Error::invalid("invalid v9 T3 telemetry directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn backup_durable(from: &Path, to: &Path) -> Result<()> {
    match fs::symlink_metadata(from.join(durable::FILE)) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        result => {
            result?;
        }
    }
    // The shared analytics lock excludes durable writers. Stage the database and
    // WAL together so SQLite can recover or create shared memory without touching
    // any files in the source root.
    let stage = to.join(".migrate-durable");
    fs::create_dir(&stage)?;
    let result = (|| {
        copy_regular(from, &stage, durable::FILE, true)?;
        let wal = format!("{}-wal", durable::FILE);
        copy_regular(from, &stage, &wal, false)?;
        if stage.join(wal).try_exists()? {
            durable::checkpoint_staged(&stage.join(durable::FILE))?;
        }
        durable::Reader::open(&stage)?.backup(&to.join(durable::FILE))
    })();
    let cleanup = fs::remove_dir_all(stage);
    result?;
    cleanup?;
    Ok(())
}

fn copy_regular(source: &Path, target: &Path, relative: &str, required: bool) -> Result<()> {
    let source_path = match checked_path(source, relative) {
        Err(Error::Io(error)) if !required && error.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let target = target.join(relative);
    let parent = target.parent().expect("copy target parent");
    create_durable_dir(parent)?;
    fs::copy(source_path, &target)?;
    File::open(&target)?.sync_all()?;
    sync_dir(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::{ExportFile, ExportReceipt};
    use crate::schema::{DIM_HARNESS, DIM_SESSION, FACT_SESSION, FACT_STEP};
    use crate::testutil::{TestClock, live_steps, provenance, replace_column, sample, update};
    use crate::{Store, TableBatch};
    use arrow::array::{ArrayRef, Int64Array, StringArray, TimestampMillisecondArray};
    use rusqlite::types::Value;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    const UID: &str = "m/claude/session";
    const DAY: i64 = 86_400_000;

    fn fixture_time(batch: &RecordBatch, name: &str, times: Vec<Option<i64>>) -> RecordBatch {
        replace_column(
            batch,
            name,
            Arc::new(TimestampMillisecondArray::from(times).with_timezone("UTC")),
        )
    }

    fn source_fixture(root: &Path) -> serde_json::Value {
        let lock = WriterLock::acquire(root).unwrap();
        let analytics = root.join(ANALYTICS_DIR);
        fs::create_dir_all(analytics.join("live")).unwrap();
        let steps = fixture_time(
            &sample(&FACT_STEP, &[(UID, 3)], "v9", 0),
            "ts",
            vec![Some(0), Some(DAY), None],
        );
        let steps_live = with_generation(&FACT_STEP, &steps, 2).unwrap();
        let old =
            with_generation(&FACT_STEP, &sample(&FACT_STEP, &[(UID, 1)], "dead", 0), 1).unwrap();
        let files = [
            write_l1(&analytics, FACT_STEP.name, None, 1, &old).unwrap(),
            write_l1(&analytics, FACT_STEP.name, None, 2, &steps_live).unwrap(),
            write_l1(
                &analytics,
                FACT_SESSION.name,
                None,
                2,
                &with_generation(
                    &FACT_SESSION,
                    &sample(&FACT_SESSION, &[(UID, 1)], "v9", 0),
                    2,
                )
                .unwrap(),
            )
            .unwrap(),
            write_l1(
                &analytics,
                DIM_SESSION.name,
                None,
                3,
                &with_generation(&DIM_SESSION, &sample(&DIM_SESSION, &[(UID, 1)], "v9", 0), 3)
                    .unwrap(),
            )
            .unwrap(),
            write_l1(
                &analytics,
                DIM_HARNESS.name,
                None,
                3,
                &with_generation(&DIM_HARNESS, &sample(&DIM_HARNESS, &[(UID, 1)], "v9", 0), 3)
                    .unwrap(),
            )
            .unwrap(),
            write_l1(
                &analytics,
                "provenance",
                None,
                2,
                &with_generation(
                    &crate::provenance::TABLE,
                    &crate::provenance::batch(&provenance([UID].into_iter())).unwrap(),
                    2,
                )
                .unwrap(),
            )
            .unwrap(),
        ];
        let live = RecordBatch::try_from_iter([
            (
                SESSION_COLUMN,
                Arc::new(StringArray::from(vec![UID])) as ArrayRef,
            ),
            (GEN_COLUMN, Arc::new(Int64Array::from(vec![2]))),
        ])
        .unwrap();
        write_file(&analytics.join("live/g3.parquet"), &live).unwrap();
        let mut manifest = serde_json::to_value(Manifest::empty()).unwrap();
        manifest["generation"] = json!(3);
        manifest["schema_version"] = json!(9);
        manifest["files"] = json!(files);
        manifest["live_map"] = json!("live/g3.parquet");
        manifest["origin_incarnations"] = json!({"m": "producer"});
        manifest["checkpoints"] = json!({"m": "v9-native-endpoint"});
        fs::write(
            analytics.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("analytics-namespace"),
            r#"{"format":"semon-producer-1","namespace":"m","origin_incarnation":"producer"}"#,
        )
        .unwrap();
        fs::write(root.join("local-t3-telemetry.json"), b"{}").unwrap();
        fs::write(root.join("local-t3-cursor.json.zst"), b"cursor").unwrap();
        fs::create_dir(root.join("t3-telemetry")).unwrap();
        fs::write(root.join("t3-telemetry/1970-01-01.json.zst"), b"shard").unwrap();
        fs::write(analytics.join("received-status.json"), b"{}").unwrap();
        fs::write(analytics.join("received-rotation"), b"m").unwrap();
        drop(lock);
        insert_label(root, "fixture");
        manifest
    }

    fn insert_label(root: &Path, id: &str) {
        let mut writer = durable::Writer::open(root).unwrap();
        writer
            .insert(
                "label",
                id,
                BTreeMap::from([
                    ("target_type".to_owned(), Value::Text("session".into())),
                    ("target_uid".to_owned(), Value::Text(UID.into())),
                    ("field".to_owned(), Value::Text("topic".into())),
                    ("value".to_owned(), Value::Text("migration".into())),
                    ("labeler".to_owned(), Value::Text("human:fixture".into())),
                    ("evidence_step_ids".to_owned(), Value::Text("[]".into())),
                    ("taxonomy_version".to_owned(), Value::Integer(1)),
                    ("created_at".to_owned(), Value::Integer(0)),
                ]),
            )
            .unwrap();
    }

    fn custody_fixture(source: &Path, bundle: &Path, mut manifest: serde_json::Value) {
        fs::create_dir(bundle).unwrap();
        manifest["schema_version"] = json!(5);
        let mut paths = vec![
            "analytics-namespace".to_owned(),
            "analytics/live/g3.parquet".to_owned(),
        ];
        for entry in manifest["files"].as_array().unwrap() {
            paths.push(format!("analytics/{}", entry["path"].as_str().unwrap()));
        }
        for path in &paths {
            copy_regular(source, bundle, path, true).unwrap();
        }
        let path = "analytics/manifest.json";
        fs::write(bundle.join(path), serde_json::to_vec(&manifest).unwrap()).unwrap();
        paths.push(path.to_owned());
        let files = paths
            .into_iter()
            .map(|path| {
                let bytes = fs::read(bundle.join(&path)).unwrap();
                ExportFile {
                    path,
                    bytes: bytes.len() as u64,
                    sha256: format!("{:x}", Sha256::digest(bytes)),
                }
            })
            .collect();
        let receipt = ExportReceipt {
            format_version: 1,
            source_namespace: "m".into(),
            manifest_generation: 3,
            files,
        };
        fs::write(
            bundle.join("export.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
    }

    fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in dir.read_dir().unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_owned(),
                        fs::read(path).unwrap(),
                    );
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(root, root, &mut files);
        files
    }

    #[test]
    fn migrates_uncheckpointed_durable_rows_without_writing_to_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("v9");
        let destination = dir.path().join("v10");
        source_fixture(&source);

        let reader = rusqlite::Connection::open_with_flags(
            source.join(durable::FILE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let label_count: i64 = reader
            .query_row("SELECT count(*) FROM label", [], |row| row.get(0))
            .unwrap();
        assert_eq!(label_count, 1);
        insert_label(&source, "wal-fixture");
        let wal = source.join(format!("{}-wal", durable::FILE));
        assert!(fs::metadata(wal).unwrap().len() > 32);
        let before = snapshot(&source);

        migrate_v9_to_v10(&source, &destination, None, None).unwrap();

        assert_eq!(snapshot(&source), before);
        let label = durable::Reader::open(&destination)
            .unwrap()
            .body("label", "wal-fixture")
            .unwrap();
        assert!(label.is_some());
        reader.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn preserves_live_event_generations_custody_and_incremental_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("v9");
        let destination = dir.path().join("v10");
        let bundle = dir.path().join("custody");
        let manifest = source_fixture(&source);
        custody_fixture(&source, &bundle, manifest);
        let before = snapshot(&source);
        let summary = migrate_v9_to_v10(&source, &destination, Some(&bundle), Some("m")).unwrap();
        assert_eq!(snapshot(&source), before);
        assert_eq!(
            (
                summary.generation,
                summary.sessions,
                summary.partitions,
                summary.price_overrides
            ),
            (3, 1, 3, 3)
        );
        let mut store = Store::open_with_clock(&destination, TestClock::new(0)).unwrap();
        assert_eq!(store.manifest().checkpoints["m"], "v9-native-endpoint");
        assert_eq!(
            crate::provenance::read(&destination, store.manifest()).unwrap()[UID].0,
            2
        );
        assert_eq!(
            store
                .manifest()
                .files_of(DIM_PRICE_OVERRIDE.name)
                .next()
                .unwrap()
                .rows,
            3
        );
        assert_eq!(live_steps(&store).len(), 3);
        assert!(
            live_steps(&store)
                .iter()
                .all(|(_, generation, step)| *generation == 2 && step.ends_with(":v9"))
        );
        assert_eq!(
            fs::read(destination.join("t3-telemetry/1970-01-01.json.zst")).unwrap(),
            b"shard"
        );
        durable::Reader::open(&destination).unwrap();

        let mut delta = update(&[(UID, 3)], "v9", 0);
        delta.tables[0].batch =
            fixture_time(&delta.tables[0].batch, "ts", vec![Some(0), Some(DAY), None]);
        delta.tables.push(TableBatch {
            table: &DIM_SESSION,
            batch: sample(&DIM_SESSION, &[(UID, 1)], "v9", 0),
        });
        delta
            .checkpoints
            .insert("m".into(), "next-native-endpoint".into());
        let event_files = store.files_of(FACT_STEP.name).count();
        let historical = store.manifest().partitions["1970-01-02"].clone();
        assert_eq!(store.publish(&delta).unwrap(), 4);
        assert_eq!(store.manifest().partitions["1970-01-02"], historical);
        assert_eq!(store.files_of(FACT_STEP.name).count(), event_files);
        assert!(
            live_steps(&store)
                .iter()
                .all(|(_, generation, _)| *generation == 2)
        );
        assert_eq!(store.manifest().checkpoints["m"], "next-native-endpoint");
    }
}
