use std::{fs, process::Command};

use bush_search::{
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
