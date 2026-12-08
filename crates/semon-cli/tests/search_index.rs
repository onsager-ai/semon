use std::{
    cell::Cell,
    fs,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use bush_search::{
    indexer::{IndexerConfig, run_indexer_loop},
    query::{SearchRequest, search},
    schema,
};
use serde_json::json;

#[test]
fn once_indexes_a_local_transcript_into_a_queryable_database() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("claude");
    let work = home.join("projects/fixture");
    fs::create_dir_all(&work).unwrap();
    let record = json!({
        "type": "user",
        "sessionId": "fixture-thread",
        "uuid": "fixture-event",
        "timestamp": "2026-01-01T00:00:00Z",
        "message": {"role": "user", "content": "A searchable fixture transcript"}
    });
    fs::write(work.join("fixture-thread.jsonl"), format!("{record}\n")).unwrap();
    let db = root.path().join("index/search.sqlite3");
    let output = Command::new(env!("CARGO_BIN_EXE_semon"))
        .arg("search-index")
        .arg("--db")
        .arg(&db)
        .arg("--local-claude-dir")
        .arg(home)
        .args([
            "--local-host",
            "fixture-host",
            "--once",
            "--thermal-sensor",
            "off",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = schema::open_read_only(&db).unwrap();
    let response = search(
        &conn,
        &SearchRequest {
            query: "searchable",
            host: Some("fixture-host"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(response.total, 1);
    assert_eq!(response.hits[0].thread.as_deref(), Some("fixture-thread"));
    assert!(response.index_as_of["fixture-host"].is_some());
}

#[test]
fn once_indexes_kb_markdown_and_glossary_alias() {
    let root = tempfile::tempdir().unwrap();
    let kb = root.path().join("kb");
    fs::create_dir_all(&kb).unwrap();
    fs::write(kb.join("press.md"), "Hydraulic press maintenance guide").unwrap();
    fs::write(
        kb.join("glossary.md"),
        "## Hydraulic Press\nAliases: shop press",
    )
    .unwrap();
    let db = root.path().join("index/search.sqlite3");
    let output = Command::new(env!("CARGO_BIN_EXE_semon"))
        .arg("search-index")
        .arg("--db")
        .arg(&db)
        .arg("--kb-dir")
        .arg(&kb)
        .args([
            "--local-host",
            "fixture-host",
            "--once",
            "--thermal-sensor",
            "off",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = schema::open_read_only(&db).unwrap();
    let response = search(
        &conn,
        &SearchRequest {
            query: "shop press",
            host: Some("fixture-host"),
            kind: Some("kb"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(response.total, 1);
    assert_eq!(response.hits[0].path_or_link, "press.md");
}

#[test]
fn accepts_equals_form_for_kb_dir() {
    let root = tempfile::tempdir().unwrap();
    let kb = root.path().join("kb");
    fs::create_dir_all(&kb).unwrap();
    fs::write(kb.join("press.md"), "hydraulic press").unwrap();
    let db = root.path().join("index/search.sqlite3");
    let output = Command::new(env!("CARGO_BIN_EXE_semon"))
        .arg("search-index")
        .arg("--db")
        .arg(&db)
        .arg(format!("--kb-dir={}", kb.display()))
        .args([
            "--local-host",
            "fixture-host",
            "--once",
            "--thermal-sensor",
            "off",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = schema::open_read_only(&db).unwrap();
    assert_eq!(
        search(
            &conn,
            &SearchRequest {
                query: "hydraulic",
                kind: Some("kb"),
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        1
    );
}

#[test]
fn refuses_empty_or_duplicate_kb_dir() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("search.sqlite3");
    for (args, expected) in [
        (vec!["--kb-dir="], "--kb-dir requires a value"),
        (vec!["--kb-dir", ""], "--kb-dir requires a value"),
        (
            vec!["--kb-dir", "one", "--kb-dir=two"],
            "--kb-dir may be specified once",
        ),
        (
            vec!["--kb-dir=one", "--kb-dir", "two"],
            "--kb-dir may be specified once",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_semon"))
            .arg("search-index")
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
}

#[test]
fn indexer_loop_runs_with_kb_dir_configured() {
    let root = tempfile::tempdir().unwrap();
    let kb = root.path().join("kb");
    fs::create_dir_all(&kb).unwrap();
    fs::write(kb.join("guide.md"), "loop hydraulic fixture").unwrap();
    let db = root.path().join("index/search.sqlite3");
    let config = IndexerConfig {
        database: db.clone(),
        transcripts: Default::default(),
        scan_interval: Duration::from_millis(1),
        kb_dir: Some(kb),
    };
    let shutdown = AtomicBool::new(false);
    let ticks = Cell::new(0);
    run_indexer_loop(
        &config,
        &shutdown,
        || Some(20.0),
        || {
            let n = ticks.get() + 1;
            ticks.set(n);
            if n >= 3 {
                shutdown.store(true, Ordering::Release);
            }
        },
    )
    .unwrap();
    let conn = schema::open_read_only(&db).unwrap();
    assert_eq!(
        search(
            &conn,
            &SearchRequest {
                query: "hydraulic",
                kind: Some("kb"),
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        1
    );
}
