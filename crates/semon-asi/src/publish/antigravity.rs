//! Merge received metadata by its native keys. The warehouse replaces whole
//! sessions, so carry forward every other live row of a touched session.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::{
    Clock, Result, Store,
    antigravity_telemetry::Rows,
    input::{self, Coverage, Derivation, RecordedVersions, SourceWitness},
    parquet_io::{int_column, string_column, visit_batches},
    projection::{Cell, Row},
    provenance::{self, Provenance},
    schema::{
        FACT_ANTIGRAVITY_RUN, FACT_ANTIGRAVITY_TRANSCRIPT_STEP, Kind, PartitionKind, TABLES, Table,
    },
    store::{TableBatch, Update, Versions, checked_path},
};

use super::{batch_to_rows, rows_to_batch};

pub fn publish_received_antigravity<C: Clock>(
    store: &mut Store<C>,
    namespace: &str,
    rows: Rows,
    versions: Versions,
) -> Result<u64> {
    let prefix = format!("{}/antigravity/", input::encode_component(namespace));
    if rows
        .runs
        .iter()
        .any(|row| !row.is_valid() || !row.session_uid.starts_with(&prefix))
        || rows
            .transcript_steps
            .iter()
            .any(|row| !row.is_valid() || !row.session_uid.starts_with(&prefix))
    {
        return Err(crate::Error::invalid(
            "invalid Antigravity metadata for this origin",
        ));
    }
    let run_table = &FACT_ANTIGRAVITY_RUN;
    let step_table = &FACT_ANTIGRAVITY_TRANSCRIPT_STEP;
    let mut runs: BTreeMap<_, _> = rows
        .runs
        .into_iter()
        .map(|run| (run.run_id.clone(), run.row()))
        .collect();
    let mut steps: BTreeMap<_, _> = rows
        .transcript_steps
        .into_iter()
        .map(|step| ((step.session_uid.clone(), step.step_index), step.row()))
        .collect();
    let mut touched = BTreeSet::new();
    let mut old_runs = Vec::new();
    let mut old_steps = Vec::new();
    let in_origin = |uid: &str| uid.starts_with(&prefix);

    if !runs.is_empty() {
        visit_live(store, run_table, in_origin, |row| {
            let run_id = text_cell(&row, "run_id");
            if let Some(current) = runs.get(run_id) {
                if current == &row {
                    runs.remove(run_id);
                } else {
                    touched.insert(text_cell(&row, "session_uid").to_owned());
                }
            }
            old_runs.push(row);
            Ok(())
        })?;
    }
    if !steps.is_empty() {
        visit_live(store, step_table, in_origin, |row| {
            let key = step_key(&row);
            if steps.get(&key) == Some(&row) {
                steps.remove(&key);
            }
            old_steps.push(row);
            Ok(())
        })?;
    }
    touched.extend(
        runs.values()
            .chain(steps.values())
            .map(|row| text_cell(row, "session_uid").to_owned()),
    );
    if touched.is_empty() {
        return Ok(store.manifest().generation);
    }

    let mut tables = Vec::new();
    for table in TABLES.iter().filter(|table| table.kind == Kind::Session) {
        let mut rows = Vec::new();
        if table.name == run_table.name && !runs.is_empty() {
            rows.extend(old_runs.drain(..).filter(|row| {
                touched.contains(text_cell(row, "session_uid"))
                    && !runs.contains_key(text_cell(row, "run_id"))
            }));
            rows.extend(runs.values().cloned());
        } else if table.name == step_table.name && !steps.is_empty() {
            rows.extend(old_steps.drain(..).filter(|row| {
                touched.contains(text_cell(row, "session_uid"))
                    && !steps.contains_key(&step_key(row))
            }));
            rows.extend(steps.values().cloned());
        } else {
            visit_live(
                store,
                table,
                |uid| touched.contains(uid),
                |row| {
                    rows.push(row);
                    Ok(())
                },
            )?;
        }
        if !rows.is_empty() {
            tables.push(TableBatch {
                table,
                batch: rows_to_batch(table, &rows)?,
            });
        }
    }

    let mut provenance = BTreeMap::<String, Provenance>::new();
    visit_live(
        store,
        &provenance::TABLE,
        |uid| touched.contains(uid),
        |row| {
            provenance.insert(
                text_cell(&row, "session_uid").to_owned(),
                serde_json::from_str(text_cell(&row, "record"))?,
            );
            Ok(())
        },
    )?;
    let projected_at = store.now_ms();
    for uid in &touched {
        if !provenance.contains_key(uid) {
            let mut evidence = Sha256::new();
            for row in runs
                .values()
                .chain(steps.values())
                .filter(|row| text_cell(row, "session_uid") == uid)
            {
                evidence.update(serde_json::to_vec(row)?);
            }
            let generation = format!("{:x}", evidence.finalize());
            provenance.insert(
                uid.clone(),
                Provenance {
                    source_witness: SourceWitness {
                        generation: generation.clone(),
                        sources: Vec::new(),
                    },
                    derivation: Derivation {
                        activity_generation: generation,
                        producer_version: "antigravity-telemetry-push/1".into(),
                        ..Derivation::default()
                    },
                    versions: RecordedVersions {
                        transform: input::ANALYTICS_TRANSFORM_VERSION,
                        rules: 0,
                        taxonomy: None,
                        coverage: Coverage {
                            session_count: 1,
                            ..Coverage::default()
                        },
                    },
                    projected_at,
                },
            );
        }
    }

    let durable_revision = crate::durable::append_export(store, &mut tables)?;
    store.publish(&Update {
        tables,
        provenance,
        touched_sessions: touched.into_iter().collect(),
        durable_revision,
        versions,
        ..Update::default()
    })
}

fn text_cell<'a>(row: &'a Row, column: &str) -> &'a str {
    match &row[column] {
        Cell::Text(Some(value)) => value,
        _ => unreachable!("required text column"),
    }
}

fn step_key(row: &Row) -> (String, i64) {
    let Cell::Integer(Some(index)) = row["step_index"] else {
        unreachable!("required step index");
    };
    (text_cell(row, "session_uid").to_owned(), index)
}

fn visit_live<C: Clock>(
    store: &Store<C>,
    table: &'static Table,
    includes: impl Fn(&str) -> bool,
    mut visit: impl FnMut(Row) -> Result<()>,
) -> Result<()> {
    for file in store.files_of(table.name) {
        let dt = file
            .path
            .split('/')
            .nth(1)
            .and_then(|part| part.strip_prefix("dt="))
            .ok_or_else(|| crate::Error::invalid("published session table lacks a partition"))?;
        let live = store.partition_live(dt);
        if !live.keys().any(|uid| includes(uid)) {
            continue;
        }
        visit_batches(
            &checked_path(store.analytics_dir(), &file.path)?,
            None,
            |batch| {
                let uids = string_column(&batch, "session_uid")?;
                let generations = int_column(&batch, "_gen")?;
                let current = |index: usize| {
                    let uid = uids.value(index);
                    includes(uid)
                        && live.get(uid).and_then(|entry| match table.partition {
                            PartitionKind::EventTime(_) => entry.event_gen,
                            _ => entry.session_gen,
                        }) == Some(generations.value(index))
                };
                if (0..batch.num_rows()).any(current) {
                    for (index, row) in batch_to_rows(table, &batch)?.into_iter().enumerate() {
                        if current(index) {
                            visit(row)?;
                        }
                    }
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        antigravity_telemetry::{Run, Timestamp},
        input::{ManagedRun, ManagedTiming},
        schema::{DIM_SESSION, FACT_STEP},
        testutil::{TestClock, update},
    };

    #[test]
    fn received_rows_merge_without_removing_preseeded_facts() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_clock(dir.path(), TestClock::new(100_000)).unwrap();
        let uid = "origin/antigravity/fixture";
        let run = |id: &str| {
            Run::from_native(
                uid,
                &ManagedRun {
                    run_id: id.into(),
                    thread_id: "fixture-thread".into(),
                    provider_instance_id: "fixture-provider".into(),
                    timing: ManagedTiming {
                        started_at: Some(10_000),
                        ..ManagedTiming::default()
                    },
                    selected_model: None,
                    turns: Vec::new(),
                },
                Timestamp::from_ms(20_000),
            )
        };

        let initial = [run("historical"), run("live")];
        let mut export = update(&[(uid, 1)], "preseed", 10_000);
        export.tables.push(TableBatch {
            table: &FACT_ANTIGRAVITY_RUN,
            batch: rows_to_batch(&FACT_ANTIGRAVITY_RUN, &initial.map(|row| row.row())).unwrap(),
        });
        store.publish(&export).unwrap();
        let version = store.manifest().versions.clone();
        let mut completed = run("live");
        completed.ended_at = Some(Timestamp::from_ms(25_000));
        completed.duration_ms = Some(15_000);

        let rows = Rows {
            runs: vec![completed.clone()],
            ..Rows::default()
        };
        let published =
            publish_received_antigravity(&mut store, "origin", rows.clone(), version.clone())
                .unwrap();
        assert_eq!(
            published,
            publish_received_antigravity(&mut store, "origin", rows, version).unwrap()
        );
        let mut found = Vec::new();
        visit_live(
            &store,
            &FACT_ANTIGRAVITY_RUN,
            |_| true,
            |row| {
                found.push(row);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.contains(&run("historical").row()));
        assert!(found.contains(&completed.row()));

        for table in [&DIM_SESSION, &FACT_STEP] {
            let mut found = Vec::new();
            visit_live(
                &store,
                table,
                |_| true,
                |row| {
                    found.push(row);
                    Ok(())
                },
            )
            .unwrap();
            let expected = export
                .tables
                .iter()
                .find(|item| item.table.name == table.name)
                .unwrap();
            assert_eq!(found, batch_to_rows(table, &expected.batch).unwrap());
        }
        assert!(store.manifest().source_missing.is_empty());
    }
}
