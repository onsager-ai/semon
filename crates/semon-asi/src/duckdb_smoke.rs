//! DuckDB reads a generated store through a live-row view and sees only current rows.

use std::sync::Arc;

use arrow::array::StringArray;
use duckdb::{Config, Connection, params};

use crate::schema::{
    AGG_ACTIVITY_DAILY, AGG_SESSION_ACTIVITY, AGG_TASK_USAGE, AGG_USAGE_DAILY, FACT_STEP,
};
use crate::store::Store;
use crate::testutil::{TestClock, replace_column, update};

#[test]
fn a_live_row_view_shows_only_current_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
    store
        .publish(&update(&[("m1/claude/a", 2), ("m1/claude/b", 2)], "old", 0))
        .unwrap();
    let mut next = update(&[("m1/claude/a", 3)], "new", 0);
    next.removed_sessions.push("m1/claude/b".to_owned());
    store.publish(&next).unwrap();

    let analytics = store.analytics_dir();
    let live = analytics.join(
        &store
            .manifest()
            .partitions
            .values()
            .next()
            .unwrap()
            .live_map,
    );
    let files: Vec<String> = store
        .files_of(FACT_STEP.name)
        .map(|file| format!("'{}'", analytics.join(&file.path).display()))
        .collect();
    assert_eq!(files.len(), 2);

    let config = Config::default().enable_autoload_extension(false).unwrap();
    let db = Connection::open_in_memory_with_flags(config).unwrap();
    db.execute_batch("LOAD parquet; LOAD json;").unwrap();
    let json: i64 = db
        .query_row(
            "SELECT json_extract_string('{\"value\": 42}', '$.value')::BIGINT",
            params![],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(json, 42);
    db.execute_batch(&format!(
        "CREATE VIEW live AS SELECT * FROM read_parquet('{live}');
         CREATE VIEW fact_step_files AS SELECT * FROM read_parquet([{files}]);
         CREATE VIEW fact_step AS
             SELECT f.* FROM fact_step_files f
             SEMI JOIN live l ON f.session_uid = l.session_uid AND f._gen = l._gen;",
        live = live.display(),
        files = files.join(", "),
    ))
    .unwrap();

    let count = |sql: &str| -> i64 { db.query_row(sql, params![], |row| row.get(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM fact_step_files"), 7);
    assert_eq!(count("SELECT count(*) FROM fact_step"), 3);
    assert_eq!(
        count("SELECT count(DISTINCT session_uid) FROM fact_step"),
        1
    );
    assert_eq!(count("SELECT count(*) FROM fact_step WHERE _gen = 2"), 3);
    assert_eq!(
        count("SELECT count(*) FROM fact_step WHERE step_uid LIKE '%:old'"),
        0
    );
}

#[test]
fn a_session_metadata_update_keeps_all_rollup_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
    let uid = "m1/claude/a";
    let mut batch = update(&[(uid, 2)], "same-events", 0);
    let first = store.publish(&batch).unwrap();
    let before = store.manifest().clone();

    batch.provenance.get_mut(uid).unwrap().projected_at = 1;
    batch.tables[1].batch = replace_column(
        &batch.tables[1].batch,
        "branch",
        Arc::new(StringArray::from(vec!["new-branch"])),
    );
    let second = store.publish(&batch).unwrap();
    assert!(second > first);
    let after = store.manifest().clone();
    let dt = "1970-01-01";
    assert_ne!(
        before.partitions[dt].live_map,
        after.partitions[dt].live_map
    );

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("LOAD parquet").unwrap();
    let live_gens = |manifest: &crate::Manifest| -> (i64, i64) {
        let path = store
            .analytics_dir()
            .join(&manifest.partitions[dt].live_map);
        db.query_row(
            "SELECT _gen, session_gen FROM read_parquet(?) WHERE session_uid = ?",
            params![path.to_str().unwrap(), uid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(live_gens(&before), (first as i64, first as i64));
    assert_eq!(live_gens(&after), (first as i64, second as i64));
    for table in [
        &AGG_TASK_USAGE,
        &AGG_SESSION_ACTIVITY,
        &AGG_USAGE_DAILY,
        &AGG_ACTIVITY_DAILY,
    ] {
        let original = before.files_of(table.name).collect::<Vec<_>>();
        assert_eq!(original.len(), 1, "{}", table.name);
        assert_eq!(
            after.files_of(table.name).collect::<Vec<_>>(),
            original,
            "{}",
            table.name
        );
    }

    drop(store);
    let mut reopened = Store::open_with_clock(dir.path(), TestClock::new(0)).unwrap();
    assert!(reopened.manifest().rollups_current());
    assert!(reopened.manifest().task_usage_current());
    assert_eq!(reopened.sync_rollups().unwrap(), second);
}
