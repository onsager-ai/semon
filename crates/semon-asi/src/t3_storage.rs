//! Live-resolved T3 files, independent of the native session partitions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::parquet_io::read_batches;
use crate::publish::{batch_to_rows, rows_to_batch};
use crate::schema::{DIM_T3_SOURCE, Kind, Table, dt_from_ms, is_valid_dt, table};
use crate::store::{FileEntry, Manifest, checked_path, write_level0};
use crate::{Cell, Error, Result, Row};

pub(crate) fn is_snapshot(file: &FileEntry) -> bool {
    table(&file.table).is_some_and(|table| table.kind == Kind::OriginSnapshot)
}

fn legacy(file: &FileEntry) -> bool {
    is_snapshot(file) && file.path == format!("{}/g{}.parquet", file.table, file.generation)
}

pub(crate) fn needs_upgrade(manifest: &Manifest) -> bool {
    manifest.global_files.iter().any(legacy)
}

/// The file name records both the slice identity and the digest of its normalized
/// row multiset. Reading and filtering a table never depends on this metadata.
fn identity(file: &FileEntry) -> Option<(&str, &str, &str)> {
    let (_, name) = file.path.split_once('/')?;
    let (generation, rest) = name.strip_suffix(".parquet")?.split_once("-m")?;
    if generation.strip_prefix('g')?.parse::<u64>().ok()? != file.generation {
        return None;
    }
    let (machine, rest) = rest.split_once('-')?;
    let (dt, digest) = rest.rsplit_once('-')?;
    Some((machine, dt, digest))
}

pub(crate) fn validate(files: &[FileEntry]) -> Result<()> {
    let mut flat = BTreeSet::new();
    let mut sliced = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for file in files.iter().filter(|file| is_snapshot(file)) {
        if legacy(file) && flat.insert(file.table.as_str()) {
            continue;
        }
        let date_column = table(&file.table).and_then(Table::snapshot_date_column);
        let valid = identity(file).is_some_and(|(machine, dt, digest)| {
            is_digest(machine)
                && is_digest(digest)
                && (if date_column.is_some() {
                    is_valid_dt(dt)
                } else {
                    dt == "all"
                })
                && seen.insert((file.table.as_str(), machine, dt))
                && file.level == 0
        });
        if !valid {
            return Err(Error::invalid("invalid or duplicate T3 snapshot slice"));
        }
        sliced.insert(file.table.as_str());
    }
    if !flat.is_disjoint(&sliced) {
        return Err(Error::invalid("mixed T3 snapshot layouts"));
    }
    Ok(())
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn machine_hash(machine: &str) -> String {
    hex::encode(Sha256::digest(machine.as_bytes()))
}

fn rows_by_date(table: &Table, rows: Vec<Row>) -> Result<BTreeMap<String, Vec<Row>>> {
    let mut slices = BTreeMap::<_, Vec<_>>::new();
    for row in rows {
        let dt = if let Some(column) = table.snapshot_date_column() {
            let Some(Cell::Timestamp(stamp)) = row.get(column) else {
                return Err(Error::invalid("T3 snapshot row has no partition timestamp"));
            };
            dt_from_ms(*stamp)
        } else {
            "all".to_owned()
        };
        slices.entry(dt).or_default().push(row);
    }
    Ok(slices)
}

fn row_digest(rows: &[Row]) -> Result<String> {
    let mut encoded = rows
        .iter()
        .map(serde_json::to_vec)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    encoded.sort_unstable();
    let mut hasher = Sha256::new();
    for row in encoded {
        hasher.update(row);
        hasher.update(b"\n");
    }
    Ok(hex::encode(hasher.finalize()))
}

fn same_source_coverage(analytics: &Path, path: &str, rows: &[Row]) -> Result<bool> {
    let observed = &rows[0];
    let published = read_batches(&checked_path(analytics, path)?, None)?;
    let [batch] = published.as_slice() else {
        return Err(Error::invalid("invalid T3 source coverage slice"));
    };
    let mut prior = batch_to_rows(&DIM_T3_SOURCE, batch)?;
    let [row] = prior.as_mut_slice() else {
        return Err(Error::invalid("invalid T3 source coverage slice"));
    };
    row.insert("materialized_at", observed["materialized_at"].clone());
    Ok(*row == *observed)
}

fn write_slice(
    analytics: &Path,
    table: &'static Table,
    rows: &[Row],
    suffix: &str,
    generation: u64,
) -> Result<FileEntry> {
    write_level0(
        analytics,
        table,
        &rows_to_batch(table, rows)?,
        format!("{}/g{generation}-m{suffix}.parquet", table.name),
        generation,
    )
}

pub(crate) fn replace_machine(
    analytics: &Path,
    manifest: &mut Manifest,
    machine: &str,
    [
        source,
        thread,
        interaction,
        wait,
        run,
        lineage_source,
        dispatch,
        child_run,
    ]: [(&'static Table, Vec<Row>); 8],
) -> Result<bool> {
    let machine = machine_hash(machine);
    let mut changed = false;
    // Compare facts first so source freshness follows changes anywhere in the snapshot.
    for (table, rows) in [
        thread,
        interaction,
        wait,
        run,
        dispatch,
        child_run,
        lineage_source,
        source,
    ] {
        let mut old: BTreeMap<_, _> = manifest
            .files_of(table.name)
            .filter_map(|file| {
                let (owner, dt, digest) = identity(file)?;
                (owner == machine)
                    .then_some((dt.to_owned(), (digest.to_owned(), file.path.clone())))
            })
            .collect();
        let mut added = Vec::new();
        for (dt, rows) in rows_by_date(table, rows)? {
            let digest = row_digest(&rows)?;
            // Refresh materialized_at when coverage or dated observations change.
            if let Some((previous, path)) = old.get(&dt)
                && (previous == &digest
                    || (table.name == DIM_T3_SOURCE.name
                        && !changed
                        && same_source_coverage(analytics, path, &rows)?))
            {
                old.remove(&dt);
                continue;
            }
            added.push(write_slice(
                analytics,
                table,
                &rows,
                &format!("{machine}-{dt}-{digest}"),
                manifest.generation,
            )?);
        }
        changed |= !old.is_empty() || !added.is_empty();
        if !old.is_empty() {
            let removed: BTreeSet<_> = old.into_values().map(|(_, path)| path).collect();
            manifest
                .global_files
                .retain(|file| !removed.contains(&file.path));
            manifest
                .unpublished
                .extend(removed.into_iter().map(|path| (path, None)));
        }
        manifest.global_files.extend(added);
    }
    Ok(changed)
}

/// Convert the prior v10 layout (also used by v9). Read published rows so machines
/// whose sidecars are currently unavailable keep their full snapshot and checkpoint.
pub(crate) fn repartition(
    source: &Path,
    target: &Path,
    files: &[FileEntry],
    generation: u64,
) -> Result<Vec<FileEntry>> {
    let mut output = Vec::new();
    for file in files.iter().filter(|file| is_snapshot(file)) {
        let table = table(&file.table).expect("known snapshot table");
        let mut machines = BTreeMap::<_, Vec<_>>::new();
        let path = checked_path(source, &file.path)?;
        if std::fs::metadata(&path)?.len() != file.bytes {
            return Err(Error::invalid(
                "published T3 file size differs from manifest",
            ));
        }
        for batch in read_batches(&path, None)? {
            for row in batch_to_rows(table, &batch)? {
                let Some(Cell::Text(Some(machine))) = row.get("machine_key") else {
                    return Err(Error::invalid("T3 snapshot row has no machine key"));
                };
                machines.entry(machine.clone()).or_default().push(row);
            }
        }
        for (machine, rows) in machines {
            let machine = machine_hash(&machine);
            for (dt, rows) in rows_by_date(table, rows)? {
                let digest = row_digest(&rows)?;
                output.push(write_slice(
                    target,
                    table,
                    &rows,
                    &format!("{machine}-{dt}-{digest}"),
                    generation,
                )?);
            }
        }
    }
    validate(&output)?;
    Ok(output)
}

pub(crate) fn upgrade(analytics: &Path, manifest: &mut Manifest) -> Result<()> {
    let old: Vec<_> = manifest
        .global_files
        .iter()
        .filter(|file| legacy(file))
        .cloned()
        .collect();
    let added = repartition(analytics, analytics, &old, manifest.generation)?;
    manifest.global_files.retain(|file| !legacy(file));
    manifest
        .unpublished
        .extend(old.into_iter().map(|file| (file.path, None)));
    manifest.global_files.extend(added);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::t3::{InteractionHour, Run, Snapshot, Thread, Wait, project};
    use crate::publish::publish_t3_snapshot;
    use crate::store::{Store, Versions, commit_manifest, read_manifest};
    use crate::testutil::TestClock;

    const TODAY: i64 = 86_400_000;

    fn observations(stamp: i64) -> Snapshot {
        let id = stamp.to_string();
        Snapshot {
            threads: vec![Thread {
                thread_id: id.clone(),
                project_id: "project".into(),
                parent_thread_id: None,
                root_thread_id: Some(id.clone()),
                relationship_to_parent: None,
                repo_key: "unknown".into(),
                project_title: None,
                workspace_root: None,
                created_at: stamp,
                updated_at: stamp,
            }],
            runs: vec![Run {
                run_id: id.clone(),
                thread_id: id.clone(),
                ordinal: 1,
                provider: "codex".into(),
                provider_instance_id: None,
                native_session_id: None,
                status: "completed".into(),
                selected_model: None,
                executed_model: None,
                requested_at: stamp,
                started_at: Some(stamp),
                completed_at: Some(stamp),
            }],
            waits: vec![Wait {
                request_id: id.clone(),
                thread_id: id,
                run_id: None,
                kind: "user_input".into(),
                status: "pending".into(),
                has_answers: false,
                issued_at: stamp,
                resolved_at: None,
            }],
            interactions: vec![InteractionHour {
                hour_start: stamp,
                first_at: stamp,
                latest_at: stamp,
                typed_messages: 1,
                user_input_issued: 0,
                user_input_answered: 0,
                secret_prompts: 0,
                secret_saved: 0,
            }],
            ..Snapshot::default()
        }
    }

    #[test]
    fn only_changed_machine_dates_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(TODAY);
        let mut store = Store::open_with_clock(dir.path(), clock.clone()).unwrap();
        let mut a = observations(0);
        let today = observations(TODAY);
        a.threads.extend(today.threads);
        a.runs.extend(today.runs);
        a.waits.extend(today.waits);
        a.interactions.extend(today.interactions);
        let publish = |store: &mut _, machine, snapshot: &Snapshot| {
            publish_t3_snapshot(store, machine, None, snapshot.clone(), Versions::default())
                .unwrap()
        };
        publish(&mut store, "a", &a);
        publish(&mut store, "b", &a);
        let before = read_manifest(dir.path()).unwrap().unwrap();
        let mut new = observations(TODAY + 3_600_000);
        a.threads.append(&mut new.threads);
        a.runs.append(&mut new.runs);
        a.waits.append(&mut new.waits);
        a.interactions.append(&mut new.interactions);
        let updated = publish(&mut store, "a", &a);
        let after = read_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(after.global_files.len(), 20);
        assert_eq!(after.generation, before.generation + 1);
        let a_hash = machine_hash("a");
        for file in &before.global_files {
            let (machine, dt, _) = identity(file).unwrap();
            let changed = machine == a_hash
                && file.table != "dim_t3_lineage_source"
                && matches!(dt, "all" | "1970-01-02");
            assert_eq!(after.global_files.contains(file), !changed, "{}", file.path);
            assert_eq!(after.unpublished.contains_key(&file.path), changed);
            assert!(store.analytics_dir().join(&file.path).is_file());
        }
        assert_eq!(
            after
                .global_files
                .iter()
                .filter(|f| f.generation == updated)
                .count(),
            5
        );
        let parquet_count = |store: &Store<_>| {
            crate::schema::TABLES
                .iter()
                .filter(|table| table.kind == Kind::OriginSnapshot)
                .map(|table| {
                    let path = store.analytics_dir().join(table.name);
                    if matches!(table.name, "fact_t3_delegation" | "fact_t3_delegation_run") {
                        assert!(!path.exists(), "empty input wrote {}", table.name);
                        return 0;
                    }
                    std::fs::read_dir(path).unwrap().count()
                })
                .sum::<usize>()
        };
        let count = parquet_count(&store);
        assert_eq!(publish(&mut store, "a", &a), updated);
        assert_eq!(store.manifest().global_files, after.global_files);
        assert_eq!(parquet_count(&store), count);

        a.runs[0].status = "failed".into();
        let status_change = publish(&mut store, "a", &a);
        assert_eq!(status_change, updated + 1);
        assert_eq!(
            store
                .manifest()
                .global_files
                .iter()
                .filter(|file| file.generation == status_change)
                .map(|file| file.table.as_str())
                .collect::<Vec<_>>(),
            ["fact_t3_run"]
        );
        let after_status = store.manifest().global_files.clone();
        let count = parquet_count(&store);
        clock.advance(1);
        a.runs.reverse();
        assert_eq!(publish(&mut store, "a", &a), status_change);
        assert_eq!(store.manifest().global_files, after_status);
        assert_eq!(parquet_count(&store), count);

        // Removing a slice retires its old file and leaves other dates in place.
        a.waits.retain(|wait| wait.issued_at < TODAY);
        publish(&mut store, "a", &a);
        let waits: Vec<_> = store.manifest().files_of("fact_t3_wait").collect();
        assert_eq!(waits.len(), 3);
        assert!(waits.iter().all(|file| {
            let (machine, dt, _) = identity(file).unwrap();
            (machine != a_hash || dt != "1970-01-02") && after.global_files.contains(file)
        }));
    }

    #[test]
    fn refresh_repartitions_flat_t3_rows_without_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let analytics = dir.path().join("analytics");
        let mut flat = Manifest {
            generation: 1,
            ..Manifest::empty()
        };
        for ((table, mut a), (_, b)) in project("a", observations(0), TODAY)
            .into_iter()
            .zip(project("b", observations(TODAY), TODAY))
        {
            a.extend(b);
            if a.is_empty() || table.name == "dim_t3_lineage_source" {
                continue;
            }
            flat.global_files.push(
                write_level0(
                    &analytics,
                    table,
                    &rows_to_batch(table, &a).unwrap(),
                    format!("{}/g1.parquet", table.name),
                    1,
                )
                .unwrap(),
            );
        }
        commit_manifest(&analytics, &flat).unwrap();
        let mut store = Store::open_with_clock(dir.path(), TestClock::new(TODAY)).unwrap();
        assert_eq!(store.sync_rollups().unwrap(), 2);
        let migrated = read_manifest(dir.path()).unwrap().unwrap();
        for old in &flat.global_files {
            let table = table(&old.table).unwrap();
            let slices: Vec<_> = migrated.files_of(&old.table).collect();
            assert_eq!(slices.len(), 2);
            let rows = |file: &FileEntry| {
                read_batches(&analytics.join(&file.path), None)
                    .unwrap()
                    .into_iter()
                    .flat_map(|batch| batch_to_rows(table, &batch).unwrap())
                    .collect::<Vec<_>>()
            };
            let mut actual: Vec<_> = slices.into_iter().flat_map(rows).collect();
            let mut expected = rows(old);
            let key = |row: &Row| serde_json::to_string(&row["machine_key"]).unwrap();
            actual.sort_by_cached_key(key);
            expected.sort_by_cached_key(key);
            assert_eq!(actual, expected);
            assert_eq!(migrated.unpublished[&old.path], Some(TODAY));
        }
        assert_eq!(store.sync_rollups().unwrap(), 2);
    }
}
