use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;

use bush_search::{
    owner_log::{OwnerLogFreshness, OwnerLogOptions, OwnerLogReader, index_owner_log},
    query::{SearchRequest, SearchScope, query_status, query_status_with_checks, search},
    schema::{self, Corpus, Cursor, Document},
};
use rusqlite::{Connection, params};

fn search_db(root: &tempfile::TempDir) -> Connection {
    schema::open(&root.path().join("index/search.sqlite3")).unwrap()
}

fn source_db(path: &std::path::Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("PRAGMA recursive_triggers = ON;").unwrap();
    db.execute_batch(semon_sessions::owner_log::OWNER_LOG_SCHEMA)
        .unwrap();
    db
}

fn insert(db: &Connection, id: &str, text: &str, private: i64) {
    db.execute(
        "INSERT INTO owner_log_entries
         (entry_id, source_machine, source_host, source_env_id, thread_id, kind, item_id,
          link, authored_at, authored_at_ms, captured_at, text, sha256, is_private)
         VALUES (?1, 'machine', 'fixture-host', 'env', 'thread', 'message', ?1,
                 't3://fixture/thread', '2026-01-01T00:00:00Z', 1767225600000,
                 '2026-01-01T00:00:00Z', ?2, 'digest', ?3)",
        params![id, text, private],
    )
    .unwrap();
}

fn owner_options(path: &std::path::Path) -> OwnerLogOptions {
    OwnerLogOptions {
        db_path: Some(path.to_owned()),
        ..OwnerLogOptions::default()
    }
}

#[test]
fn owner_log_backfill_is_bounded_and_freshness_waits_for_ready() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    for i in 0..5 {
        insert(&source, &format!("entry-{i}"), &format!("content-{i}"), 0);
    }
    drop(source);
    let mut db = search_db(&root);
    let mut opts = owner_options(&source_path);
    opts.batch_max_rows = 2;
    let mut reader = OwnerLogReader::new();
    let report = reader.index(&mut db, &opts).unwrap();
    assert_eq!(report.indexed, 2);
    assert!(report.more_work);
    Connection::open(&source_path)
        .unwrap()
        .execute_batch("VACUUM")
        .unwrap();
    assert_eq!(
        db.query_row(
            "SELECT state FROM source_cursors WHERE source_id='owner_log'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "pending"
    );
    assert!(
        OwnerLogFreshness::new(source_path.clone())
            .ensure_reconciled(&db)
            .is_err()
    );
    let mut report = report;
    let mut indexed = report.indexed;
    while report.more_work {
        report = reader.index(&mut db, &opts).unwrap();
        indexed += report.indexed;
    }
    assert_eq!(indexed, 5);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        5
    );
    OwnerLogFreshness::new(source_path)
        .ensure_reconciled(&db)
        .unwrap();
}

#[test]
fn revision_change_with_new_sequence_rebuilds_ready_and_backfill_cursors() {
    for initially_ready in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("owner-log.sqlite3");
        let source = source_db(&source_path);
        for i in 0..3 {
            insert(&source, &format!("entry-{i}"), &format!("content-{i}"), 0);
        }
        drop(source);
        let mut db = search_db(&root);
        let mut opts = owner_options(&source_path);
        opts.batch_max_rows = if initially_ready { 10 } else { 2 };
        let mut reader = OwnerLogReader::new();
        let mut report = reader.index(&mut db, &opts).unwrap();
        if initially_ready {
            assert!(!report.more_work);
        } else {
            assert!(report.more_work);
            assert!(indexed_mode(&db).contains("mode=backfill"));
        }
        let source = Connection::open(&source_path).unwrap();
        source
            .execute_batch("DROP TRIGGER owner_log_meta_update;")
            .unwrap();
        source
            .execute(
                "UPDATE owner_log_entries SET text='out-of-band replacement' WHERE entry_id='entry-0'",
                [],
            )
            .unwrap();
        source
            .execute(
                "UPDATE owner_log_meta SET revision=revision+1 WHERE id=1",
                [],
            )
            .unwrap();
        source
            .execute_batch(semon_sessions::owner_log::OWNER_LOG_SCHEMA)
            .unwrap();
        insert(&source, "ordinary-insert", "ordinary insert", 0);
        // Limit each rebuild deletion to one row so the clearing state is
        // observable even when the preceding backfill was already in progress.
        opts.batch_max_rows = 1;
        drop(source);
        report = reader.index(&mut db, &opts).unwrap();
        assert!(report.more_work);
        assert!(indexed_mode(&db).contains("mode=clearing"));
        while report.more_work {
            report = reader.index(&mut db, &opts).unwrap();
            if indexed_mode(&db).contains("mode=backfill") {
                break;
            }
        }
        assert!(indexed_mode(&db).contains("mode=backfill"));
        while report.more_work {
            report = reader.index(&mut db, &opts).unwrap();
        }
        assert!(indexed_mode(&db).contains("mode=ready"));
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM documents WHERE scope='owner_log'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            4
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM documents WHERE scope='owner_log' AND text='out-of-band replacement'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
}

#[test]
fn gap_only_changes_do_not_stale_owner_log_freshness() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    drop(source);
    let mut db = search_db(&root);
    index_owner_log(&mut db, &owner_options(&source_path)).unwrap();
    let mut freshness = OwnerLogFreshness::new(source_path.clone());
    freshness.ensure_reconciled(&db).unwrap();
    let source = Connection::open(source_path).unwrap();
    source.execute("INSERT INTO owner_log_gaps (gap_id,source_machine,source_host,source_env_id,thread_id,from_at,from_at_ms,to_at,to_at_ms,reason,recorded_at) VALUES ('gap','m','h','e','t','a',1,'b',2,'reason','now')",[]).unwrap();
    freshness.ensure_reconciled(&db).unwrap();
}

#[test]
fn incremental_changelog_batches_remove_private_and_deleted_entries() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    for i in 0..4 {
        insert(&source, &format!("entry-{i}"), &format!("text-{i}"), 0);
    }
    drop(source);
    let mut db = search_db(&root);
    let mut opts = owner_options(&source_path);
    opts.batch_max_rows = 1;
    index_owner_log(&mut db, &opts).unwrap();
    let source = Connection::open(&source_path).unwrap();
    let revision_before: i64 = source
        .query_row("SELECT revision FROM owner_log_meta WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    insert(&source, "incremental-insert", "incremental text", 0);
    source
        .execute(
            "UPDATE owner_log_entries SET is_private=1 WHERE entry_id='entry-0'",
            [],
        )
        .unwrap();
    source
        .execute("DELETE FROM owner_log_entries WHERE entry_id='entry-1'", [])
        .unwrap();
    let revision_after: i64 = source
        .query_row("SELECT revision FROM owner_log_meta WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(revision_before, revision_after);
    drop(source);
    let mut reader = OwnerLogReader::new();
    let mut report = reader.index(&mut db, &opts).unwrap();
    assert!(!indexed_mode(&db).contains("mode=clearing"));
    assert!(report.more_work);
    assert_eq!(
        db.query_row(
            "SELECT state FROM source_cursors WHERE source_id='owner_log'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "pending"
    );
    assert!(
        OwnerLogFreshness::new(source_path.clone())
            .ensure_reconciled(&db)
            .is_err()
    );
    while report.more_work {
        report = reader.index(&mut db, &opts).unwrap();
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        3
    );
    OwnerLogFreshness::new(source_path)
        .ensure_reconciled(&db)
        .unwrap();
}

#[test]
fn replace_records_delete_and_insert_and_reconciles_current_row() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "replace-me", "old content", 0);
    drop(source);

    let mut db = search_db(&root);
    let mut reader = OwnerLogReader::new();
    let options = owner_options(&source_path);
    reader.index(&mut db, &options).unwrap();

    let source = Connection::open(&source_path).unwrap();
    source
        .execute_batch("PRAGMA recursive_triggers = ON;")
        .unwrap();
    let previous_seq: i64 = source
        .query_row("SELECT MAX(seq) FROM owner_log_changelog", [], |row| {
            row.get(0)
        })
        .unwrap();
    let previous_revision: i64 = source
        .query_row(
            "SELECT revision FROM owner_log_meta WHERE id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    source
        .execute(
            "INSERT OR REPLACE INTO owner_log_entries
         (entry_id, source_machine, source_host, source_env_id, thread_id, kind, item_id,
          link, authored_at, authored_at_ms, captured_at, text, sha256, is_private)
         VALUES ('replace-me', 'machine', 'fixture-host', 'env', 'thread', 'message', 'replace-me',
                 't3://fixture/thread', '2026-01-01T00:00:00Z', 1767225600000,
                 '2026-01-01T00:00:00Z', 'new content', 'digest', 0)",
            [],
        )
        .unwrap();
    let changes: Vec<String> = source
        .prepare("SELECT entry_id FROM owner_log_changelog WHERE seq>?1 ORDER BY seq")
        .unwrap()
        .query_map([previous_seq], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(changes, ["replace-me", "replace-me"]);
    let revision: i64 = source
        .query_row(
            "SELECT revision FROM owner_log_meta WHERE id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(revision, previous_revision);
    drop(source);

    let report = reader.index(&mut db, &options).unwrap();
    assert!(!report.more_work);
    assert_eq!(
        db.query_row(
            "SELECT text FROM documents WHERE scope='owner_log'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "new content"
    );
}

#[test]
fn owner_check_failure_scrubs_status_watermarks_before_indexer_purge() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "retained", "owner record", 0);
    drop(source);
    let mut db = search_db(&root);
    index_owner_log(&mut db, &owner_options(&source_path)).unwrap();

    let status = query_status_with_checks(
        &db,
        SearchScope::FleetAndOwnerLog,
        &Default::default(),
        |_| Err(std::io::Error::other("owner scope unavailable").into()),
    )
    .unwrap();
    let source = status
        .hosts
        .values()
        .flat_map(|host| &host.sources)
        .find(|source| source.source_kind == "owner_log")
        .unwrap();
    assert_eq!(source.state, "unavailable");
    assert_eq!(source.lag_secs, None);
    assert_eq!(source.received_cursor, None);
    assert_eq!(source.received_at_ms, None);
    assert_eq!(source.indexed_cursor, None);
    assert_eq!(source.indexed_at_ms, None);
}

#[test]
fn backfill_catches_concurrent_write_after_final_batch() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    for i in 0..3 {
        insert(&source, &format!("entry-{i}"), &format!("content-{i}"), 0);
    }
    drop(source);
    let mut db = search_db(&root);
    let mut opts = owner_options(&source_path);
    opts.batch_max_rows = 2;
    let mut reader = OwnerLogReader::new();
    let first = reader.index(&mut db, &opts).unwrap();
    assert!(first.more_work);
    assert!(indexed_mode(&db).contains("mode=backfill"));

    let source = Connection::open(&source_path).unwrap();
    insert(&source, "concurrent-entry", "concurrent content", 0);
    drop(source);

    let second = reader.index(&mut db, &opts).unwrap();
    assert!(second.more_work);
    assert!(indexed_mode(&db).contains("mode=inc"));
    let third = reader.index(&mut db, &opts).unwrap();
    assert!(!third.more_work);
    assert!(indexed_mode(&db).contains("mode=ready"));
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log' AND text='concurrent content'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn oversized_single_entry_is_admitted() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "large", &"x".repeat(100), 0);
    drop(source);
    let mut db = search_db(&root);
    let mut opts = owner_options(&source_path);
    opts.batch_max_bytes = 16;
    let report = index_owner_log(&mut db, &opts).unwrap();
    assert_eq!(report.indexed, 1);
    assert!(!report.more_work);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn backfill_stops_at_byte_cap_and_rebuild_delete_is_chunked() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    for i in 0..4 {
        insert(&source, &format!("entry-{i}"), &"x".repeat(8), 0);
    }
    drop(source);
    let mut db = search_db(&root);
    let mut opts = owner_options(&source_path);
    opts.batch_max_rows = 10;
    opts.batch_max_bytes = 10;
    let mut reader = OwnerLogReader::new();
    let first = reader.index(&mut db, &opts).unwrap();
    assert_eq!(first.indexed, 1);
    assert!(first.more_work);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    while reader.index(&mut db, &opts).unwrap().more_work {}

    Connection::open(&source_path)
        .unwrap()
        .execute(
            "UPDATE owner_log_meta SET instance_id='replacement-instance' WHERE id=1",
            [],
        )
        .unwrap();
    opts.batch_max_rows = 1;
    let mut report = reader.index(&mut db, &opts).unwrap();
    assert!(report.more_work);
    assert!(report.deleted <= 1);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        3
    );
    while report.more_work {
        report = reader.index(&mut db, &opts).unwrap();
        assert!(report.deleted <= 1);
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        4
    );
}

fn indexed_mode(db: &Connection) -> String {
    db.query_row(
        "SELECT indexed_cursor FROM source_cursors WHERE source_id='owner_log' AND scope='owner_log'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn direct_entry_id_rename_reconciles_old_and_new_keys() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "old-id", "rename body", 0);
    drop(source);
    let mut db = search_db(&root);
    index_owner_log(&mut db, &owner_options(&source_path)).unwrap();
    let source = Connection::open(&source_path).unwrap();
    source
        .execute(
            "UPDATE owner_log_entries SET entry_id='new-id' WHERE entry_id='old-id'",
            [],
        )
        .unwrap();
    drop(source);
    index_owner_log(&mut db, &owner_options(&source_path)).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT text FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "rename body"
    );
}

#[test]
fn source_missing_revision_tables_fails_closed_as_unavailable() {
    for table in ["owner_log_meta", "owner_log_changelog"] {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("owner-log.sqlite3");
        let source = source_db(&source_path);
        source
            .execute_batch(&format!("DROP TABLE {table};"))
            .unwrap();
        drop(source);
        let mut db = search_db(&root);
        let report = index_owner_log(&mut db, &owner_options(&source_path)).unwrap();
        assert!(report.unavailable);
        assert_eq!(
            db.query_row(
                "SELECT state FROM source_cursors WHERE source_id='owner_log'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "unavailable"
        );
    }
}

fn fleet_doc(db: &mut Connection) {
    let cursor = Cursor {
        source_id: "fleet-fixture",
        host: "fleet-host",
        source_kind: "transcript",
        corpus: Corpus::Fleet,
        received_cursor: Some("1"),
        received_at_ms: Some(1),
        indexed_cursor: Some("1"),
        indexed_at_ms: Some(1),
        state: "ready",
    };
    schema::apply_batch(
        db,
        &cursor,
        &[Document {
            source_key: "fleet-key",
            kind: "user",
            thread: Some("fleet-thread"),
            repo: None,
            path_or_link: "fleet.jsonl",
            authored_at_ms: Some(1),
            text: "shared fleetneedle text",
        }],
        &[],
    )
    .unwrap();
}

#[test]
fn disabled_is_a_clean_noop_without_opening_the_source() {
    let root = tempfile::tempdir().unwrap();
    let mut db = search_db(&root);
    let missing = root.path().join("does-not-exist.sqlite3");
    let report = index_owner_log(&mut db, &OwnerLogOptions::default()).unwrap();
    assert_eq!(report, Default::default());
    assert!(!missing.exists());
    assert_eq!(
        db.query_row("SELECT count(*) FROM source_cursors", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn admits_only_public_rows_and_redacts_indexed_text() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(
        &source,
        "public",
        "meeting notes sk-abcdefghijklmnopqrstuvwx0123456789ABCDEFGH",
        0,
    );
    insert(&source, "private", "hidden owner-only phrase", 1);
    drop(source);

    let mut db = search_db(&root);
    let report = index_owner_log(&mut db, &owner_options(&source_path)).unwrap();
    assert_eq!(report.indexed, 1);
    assert_eq!(
        db.query_row("SELECT scope, kind, host FROM documents", [], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap(),
        (
            "owner_log".into(),
            "owner_log".into(),
            "fixture-host".into()
        )
    );
    let text: String = db
        .query_row("SELECT text FROM documents", [], |row| row.get(0))
        .unwrap();
    assert!(!text.contains("sk-abcdefghijklmnopqrstuvwx0123456789ABCDEFGH"));
    assert!(text.contains("**********************"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_owner_log_fts", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_fleet_fts", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        search(
            &db,
            &SearchRequest {
                query: "hidden owner-only phrase",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        0
    );
}

#[test]
fn fleet_scope_and_bm25_are_independent_of_owner_log() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(
        &source,
        "owner-a",
        "fleetneedle shared owner corpus long text",
        0,
    );
    insert(
        &source,
        "owner-b",
        "fleetneedle another long long long owner document",
        0,
    );
    drop(source);

    let mut db = search_db(&root);
    fleet_doc(&mut db);
    let request = SearchRequest {
        query: "fleetneedle",
        scope: SearchScope::Fleet,
        ..Default::default()
    };
    let before = search(&db, &request).unwrap();
    index_owner_log(&mut db, &owner_options(&source_path)).unwrap();
    let after = search(&db, &request).unwrap();
    assert_eq!(before, after);
    assert!(after.hits.iter().all(|hit| hit.kind != "owner_log"));
    assert_eq!(
        search(
            &db,
            &SearchRequest {
                query: "fleetneedle",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        3
    );
}

#[test]
fn privacy_changes_and_deletes_reconcile_on_data_version_change() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "entry", "uniqueprivacyneedle owner note", 0);
    drop(source);
    let mut db = search_db(&root);
    let mut reader = OwnerLogReader::new();
    let options = owner_options(&source_path);
    assert_eq!(reader.index(&mut db, &options).unwrap().indexed, 1);

    let source = Connection::open(&source_path).unwrap();
    source
        .execute(
            "UPDATE owner_log_entries SET is_private=1 WHERE entry_id='entry'",
            [],
        )
        .unwrap();
    let mut report = reader.index(&mut db, &options).unwrap();
    while report.more_work {
        report = reader.index(&mut db, &options).unwrap();
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_owner_log_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );

    source
        .execute(
            "UPDATE owner_log_entries SET is_private=0 WHERE entry_id='entry'",
            [],
        )
        .unwrap();
    assert_eq!(reader.index(&mut db, &options).unwrap().indexed, 1);
    source
        .execute("DELETE FROM owner_log_entries WHERE entry_id='entry'", [])
        .unwrap();
    let mut report = reader.index(&mut db, &options).unwrap();
    while report.more_work {
        report = reader.index(&mut db, &options).unwrap();
    }
    assert_eq!(report.deleted, 1);
}

#[test]
fn public_text_updates_replace_old_fts_terms() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "entry", "oldtextneedle public note", 0);
    drop(source);

    let mut db = search_db(&root);
    let mut reader = OwnerLogReader::new();
    let options = owner_options(&source_path);
    reader.index(&mut db, &options).unwrap();
    let source = Connection::open(&source_path).unwrap();
    source
        .execute(
            "UPDATE owner_log_entries SET text='newtextneedle public note' WHERE entry_id='entry'",
            [],
        )
        .unwrap();
    reader.index(&mut db, &options).unwrap();

    let query = |query| SearchRequest {
        query,
        scope: SearchScope::FleetAndOwnerLog,
        ..Default::default()
    };
    assert_eq!(search(&db, &query("oldtextneedle")).unwrap().total, 0);
    assert_eq!(search(&db, &query("newtextneedle")).unwrap().total, 1);
}

#[test]
fn freshness_accepts_indexed_source_and_reuses_verified_data_version() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "entry", "freshness fixture", 0);
    drop(source);
    let mut db = search_db(&root);
    OwnerLogReader::new()
        .index(&mut db, &owner_options(&source_path))
        .unwrap();
    let mut freshness = OwnerLogFreshness::new(source_path);
    freshness.ensure_reconciled(&db).unwrap();
    freshness.ensure_reconciled(&db).unwrap();
}

#[test]
fn freshness_refuses_private_flip_until_reconciled() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "entry", "freshness fixture", 0);
    drop(source);
    let mut db = search_db(&root);
    let options = owner_options(&source_path);
    OwnerLogReader::new().index(&mut db, &options).unwrap();
    let mut freshness = OwnerLogFreshness::new(source_path.clone());
    freshness.ensure_reconciled(&db).unwrap();
    Connection::open(&source_path)
        .unwrap()
        .execute(
            "UPDATE owner_log_entries SET is_private=1 WHERE entry_id='entry'",
            [],
        )
        .unwrap();
    assert!(freshness.ensure_reconciled(&db).is_err());
    OwnerLogReader::new().index(&mut db, &options).unwrap();
    freshness.ensure_reconciled(&db).unwrap();
}

#[cfg(unix)]
#[test]
fn freshness_refuses_inserts_text_edits_deletes_and_replacements() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "entry", "freshness fixture", 0);
    drop(source);
    let mut db = search_db(&root);
    let options = owner_options(&source_path);
    OwnerLogReader::new().index(&mut db, &options).unwrap();
    let mut freshness = OwnerLogFreshness::new(source_path.clone());
    freshness.ensure_reconciled(&db).unwrap();
    let source = Connection::open(&source_path).unwrap();
    insert(&source, "inserted", "another row", 1);
    assert!(freshness.ensure_reconciled(&db).is_err());
    source
        .execute(
            "DELETE FROM owner_log_entries WHERE entry_id='inserted'",
            [],
        )
        .unwrap();
    source
        .execute(
            "UPDATE owner_log_entries SET text='edited text' WHERE entry_id='entry'",
            [],
        )
        .unwrap();
    assert!(freshness.ensure_reconciled(&db).is_err());
    source
        .execute(
            "UPDATE owner_log_entries SET text='freshness fixture' WHERE entry_id='entry'",
            [],
        )
        .unwrap();
    source
        .execute("DELETE FROM owner_log_entries WHERE entry_id='entry'", [])
        .unwrap();
    assert!(freshness.ensure_reconciled(&db).is_err());
    drop(source);
    let replacement = root.path().join("replacement.sqlite3");
    let replacement_db = source_db(&replacement);
    insert(&replacement_db, "entry", "freshness fixture", 0);
    drop(replacement_db);
    fs::rename(replacement, &source_path).unwrap();
    assert!(freshness.ensure_reconciled(&db).is_err());
}

#[test]
fn freshness_refuses_missing_symlinked_sources_and_non_ready_cursors() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "entry", "freshness fixture", 0);
    drop(source);
    let mut db = search_db(&root);
    let options = owner_options(&source_path);
    OwnerLogReader::new().index(&mut db, &options).unwrap();
    let mut freshness = OwnerLogFreshness::new(source_path.clone());
    freshness.ensure_reconciled(&db).unwrap();
    db.execute(
        "UPDATE source_cursors SET state='pending' WHERE source_id='owner_log'",
        [],
    )
    .unwrap();
    assert!(freshness.ensure_reconciled(&db).is_err());
    db.execute(
        "UPDATE source_cursors SET state='ready' WHERE source_id='owner_log'",
        [],
    )
    .unwrap();
    drop(freshness);
    fs::remove_file(&source_path).unwrap();
    let mut missing = OwnerLogFreshness::new(source_path.clone());
    assert!(missing.ensure_reconciled(&db).is_err());
    #[cfg(unix)]
    {
        let target = root.path().join("target.sqlite3");
        let target_db = source_db(&target);
        drop(target_db);
        symlink(&target, &source_path).unwrap();
        let mut linked = OwnerLogFreshness::new(source_path);
        assert!(linked.ensure_reconciled(&db).is_err());
    }
}

#[cfg(unix)]
#[test]
fn unchanged_pass_does_not_write_and_replacement_reconciles() {
    let root = tempfile::tempdir().unwrap();
    let source_path = root.path().join("owner-log.sqlite3");
    let source = source_db(&source_path);
    insert(&source, "old", "old owner record", 0);
    drop(source);
    let mut db = search_db(&root);
    let mut reader = OwnerLogReader::new();
    let options = owner_options(&source_path);
    reader.index(&mut db, &options).unwrap();
    let writes: i64 = db
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .unwrap();
    assert!(reader.index(&mut db, &options).unwrap().unchanged);
    assert_eq!(
        db.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        writes
    );

    let old_identity = fs::metadata(&source_path).unwrap();
    fs::remove_file(&source_path).unwrap();
    let replacement = source_db(&source_path);
    insert(&replacement, "new", "new owner record", 0);
    drop(replacement);
    assert_ne!(
        old_identity.ino(),
        fs::metadata(&source_path).unwrap().ino()
    );
    let mut report = reader.index(&mut db, &options).unwrap();
    while report.more_work {
        report = reader.index(&mut db, &options).unwrap();
    }
    assert_eq!(report.indexed, 1);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn unavailable_owner_source_preserves_fleet_documents() {
    let root = tempfile::tempdir().unwrap();
    let mut db = search_db(&root);
    fleet_doc(&mut db);
    let missing = root.path().join("owner-log.sqlite3");
    let source = source_db(&missing);
    insert(&source, "retained", "owner record retained on outage", 0);
    drop(source);
    let mut reader = OwnerLogReader::new();
    let options = owner_options(&missing);
    reader.index(&mut db, &options).unwrap();
    fs::remove_file(&missing).unwrap();
    assert!(reader.index(&mut db, &options).unwrap().unavailable);
    assert_eq!(
        db.query_row(
            "SELECT state FROM source_cursors WHERE scope='owner_log'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "unavailable"
    );
    assert_eq!(
        query_status(&db, SearchScope::Fleet).unwrap().hosts["fleet-host"]
            .sources
            .len(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT received_cursor, received_at_ms FROM source_cursors WHERE scope='owner_log'",
            [],
            |row| Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?
            ))
        )
        .unwrap(),
        (None, None)
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='fleet'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        search(
            &db,
            &SearchRequest {
                query: "fleetneedle",
                scope: SearchScope::Fleet,
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        1
    );
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "retained",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .is_err()
    );

    #[cfg(unix)]
    {
        let real = root.path().join("real.sqlite3");
        drop(source_db(&real));
        let link = root.path().join("linked.sqlite3");
        symlink(real, &link).unwrap();
        assert!(
            index_owner_log(&mut db, &owner_options(&link))
                .unwrap()
                .unavailable
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM documents WHERE scope='fleet'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    let corrupt = root.path().join("corrupt.sqlite3");
    fs::write(&corrupt, b"not a sqlite database").unwrap();
    assert!(
        index_owner_log(&mut db, &owner_options(&corrupt))
            .unwrap()
            .unavailable
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE scope='fleet'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        search(
            &db,
            &SearchRequest {
                query: "fleetneedle",
                scope: SearchScope::Fleet,
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        1
    );
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "retained",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .is_err()
    );

    let recovered = source_db(&missing);
    insert(&recovered, "fresh", "freshownerneedle public record", 0);
    drop(recovered);
    let mut report = reader.index(&mut db, &options).unwrap();
    while report.more_work {
        report = reader.index(&mut db, &options).unwrap();
    }
    assert_eq!(report.indexed, 1);
    assert_eq!(
        search(
            &db,
            &SearchRequest {
                query: "freshownerneedle",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        1
    );
}

#[test]
fn directory_source_is_unavailable_and_does_not_affect_fleet_search() {
    let root = tempfile::tempdir().unwrap();
    let mut db = search_db(&root);
    fleet_doc(&mut db);
    let directory = root.path().join("owner-log.sqlite3");
    fs::create_dir(&directory).unwrap();
    assert!(
        index_owner_log(&mut db, &owner_options(&directory))
            .unwrap()
            .unavailable
    );
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "fleetneedle",
                scope: SearchScope::Fleet,
                ..Default::default()
            }
        )
        .is_ok()
    );
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "fleetneedle",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .is_err()
    );
}
