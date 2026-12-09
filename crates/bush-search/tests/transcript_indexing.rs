use std::{fs, io::Write, path::Path, time::Duration};

use bush_search::{
    query::{SearchRequest, SearchScope, query_status, search},
    schema,
    transcripts::{IndexOptions, index_pass},
};
use rusqlite::Connection;
use semon_push::{
    receiver::{Endpoint, Receiver},
    wire::{Append, base64_encode, head_sha256},
};
use semon_sessions::sealed;
use serde_json::{Value, json};

fn write_jsonl(path: &Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::File::create(path).unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
    }
}

fn receive_jsonl(receiver: &Receiver, host: &str, root: &str, path: &str, records: &[Value]) {
    let mut log = Vec::new();
    for record in records {
        writeln!(&mut log, "{record}").unwrap();
    }
    let append = Append {
        root: root.into(),
        path: path.into(),
        offset: 0,
        redactor_version: semon_push::redact::VERSION,
        replace: true,
        generation: Some("a".repeat(32)),
        relocation: None,
        head_sha256: head_sha256(&log),
        bytes: base64_encode(&log),
    };
    assert_eq!(
        receiver
            .handle(
                host,
                Endpoint::Append,
                &serde_json::to_vec(&append).unwrap()
            )
            .status,
        200
    );
}

fn codex_text(text: &str) -> Value {
    json!({
        "type": "response_item", "timestamp": "2026-01-01T00:00:00Z",
        "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}
    })
}

fn codex_header(id: &str) -> Value {
    json!({"type": "session_meta", "payload": {"id": id, "git": {"repository_url": "fixture/repo"}}})
}

fn claude_text(session: &str, event: &str, text: &str) -> Value {
    json!({
        "type":"user", "sessionId":session, "uuid":event,
        "message":{"role":"user", "content":text}
    })
}

fn in_memory() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
    db
}

fn response(conn: &Connection, term: &str) -> bush_search::query::SearchResponse {
    search(
        conn,
        &SearchRequest {
            query: term,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn local_and_received_extraction_redacts_metadata_and_decoded_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("local-claude");
    let received = dir.path().join("received");
    let secret = ["sk-", &"x".repeat(25)].concat();
    let tool_input = format!("escaped {secret} {}", "文".repeat(600));
    let payload = "QUJD".repeat(40);
    write_jsonl(
        &local.join("projects/fixture/thread-a.jsonl"),
        &[
            claude_text(
                "thread-a",
                "event-a",
                &format!("claude hello {secret} data:image/png;base64,U0VDUkVU {payload}"),
            ),
            json!({
                "type":"assistant", "sessionId":"thread-a", "uuid":"event-b",
                "timestamp":"2026-01-01T00:00:00Z", "repo":format!("fixture/{secret}"),
                "message":{"role":"assistant", "content":[
                    {"type":"text", "text":"claude answer"},
                    {"type":"tool_use","name":"fixture_tool","id":"call-a","input":tool_input},
                    {"type":"thinking","thinking":"hiddenreasoning"}
                ]}
            }),
            json!({
                "type":"user", "sessionId":"thread-a", "uuid":"event-c",
                "message":{"content":[{"type":"tool_result","content":"clauderawoutput"}]}
            }),
        ],
    );
    fs::create_dir_all(&received).unwrap();
    receive_jsonl(
        &Receiver::new(&received).unwrap(),
        "host-b",
        "codex",
        "sessions/rollout-b.jsonl",
        &[
            codex_header("thread-b"),
            codex_text("codex hello"),
            json!({"type": "response_item", "payload":{
                "type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"codex answer"}]
            }}),
            json!({"type":"response_item","payload":{
                "type":"function_call", "name":"fixture_tool", "call_id":"call-a",
                "arguments":format!(r#"{{"decoded":"Bearer {}\u0079"}}"#, "x".repeat(25))
            }}),
            json!({"type":"response_item","payload":{
                "type":"function_call_output","call_id":"call-a","output":"codexrawoutput"
            }}),
        ],
    );
    let mut db = in_memory();
    let options = IndexOptions {
        received_dir: Some(received),
        local_claude_dirs: vec![local],
        local_host: "local-fixture".into(),
        batch_max_bytes: 256,
        batch_yield: Duration::ZERO,
        ..Default::default()
    };
    let mut boundaries = 0;
    assert_eq!(
        index_pass(&mut db, &options, |_| {
            boundaries += 1;
            Ok(())
        })
        .unwrap()
        .indexed,
        2
    );
    assert!(boundaries > 2);
    assert_eq!(response(&db, "hello").total, 2);
    assert_eq!(response(&db, "answer").total, 2);
    assert_eq!(response(&db, "fixture_tool").total, 2);
    for term in [
        "hiddenreasoning",
        "clauderawoutput",
        "codexrawoutput",
        "U0VDUkVU",
        "QUJD",
    ] {
        assert_eq!(response(&db, term).total, 0);
    }
    let tool: String = db
        .query_row(
            "SELECT text FROM documents WHERE kind='tool_call' AND host='local-fixture'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        tool.strip_prefix("fixture_tool ").unwrap().chars().count(),
        500
    );
    assert!(tool.ends_with('…'));
    let stored: String = db
        .query_row(
            "SELECT group_concat(text || coalesce(repo, '')) FROM documents",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!stored.contains(&secret));
    assert!(!stored.contains(&"x".repeat(25)));
    assert!(!stored.contains(&payload));
    assert_eq!(
        response(&db, "codex hello").hits[0].thread.as_deref(),
        Some("thread-b")
    );
    assert_eq!(
        response(&db, "codex hello").hits[0].repo.as_deref(),
        Some("fixture/repo")
    );
    assert_eq!(
        response(&db, "codex hello").hits[0].authored_at_ms,
        Some(1_767_225_600_000)
    );
    assert!(response(&db, "文").hits[0].snippet.chars().count() <= 200);
}

#[test]
fn preserves_long_citation_and_body_paths_while_scrubbing_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let parent = "00000000-0000-4000-8000-000000000001";
    let project = "-fixture".repeat(9);
    let relative = format!("projects/{project}/{parent}/subagents/agent-fixture.jsonl");
    let citation = format!("claude/{relative}");
    let path = format!("/srv/fixtures/{}report.txt", "folder/".repeat(18));
    assert_eq!(citation.len(), 155);
    assert_eq!(path.len(), 150);
    let standard = "QUJD+///".repeat(16);
    let url_safe = "QUJD-___".repeat(16);
    let secret = format!("sk-{}", "x".repeat(25));
    let body = format!("fixture {path} data:image/png;base64,QUJD {standard} {url_safe} {secret}");
    write_jsonl(
        &dir.path().join(relative),
        &[
            claude_text("fixture-agent", "event-a", &body),
            json!({
                "type": "assistant", "sessionId": "fixture-agent", "uuid": "event-b",
                "message": {"content": [
                    {"type": "tool_use", "name": "read", "input": body}
                ]}
            }),
        ],
    );
    let mut db = in_memory();
    let options = IndexOptions {
        local_claude_dirs: vec![dir.path().to_owned()],
        ..Default::default()
    };
    assert_eq!(
        index_pass(&mut db, &options, |_| Ok(())).unwrap().indexed,
        1
    );
    let result = response(&db, "fixture");
    assert_eq!(result.total, 2);
    assert!(
        result
            .hits
            .iter()
            .all(|hit| { hit.path_or_link == citation && hit.thread.as_deref() == Some(parent) })
    );
    let stored: Vec<(String, String)> = db
        .prepare("SELECT kind, text FROM documents ORDER BY kind")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let expected = format!(
        "fixture {path} [blob] [blob] [blob] {}",
        "*".repeat(secret.len())
    );
    assert_eq!(
        stored,
        [
            ("tool_call".to_owned(), format!("read {expected}")),
            ("user".to_owned(), expected)
        ]
    );
}

#[test]
fn appends_ignore_partial_records_and_archive_moves_preserve_native_hits() {
    let dir = tempfile::tempdir().unwrap();
    let active = dir.path().join("sessions/fixture/rollout-fixture.jsonl");
    let archive = dir.path().join("archived_sessions/rollout-fixture.jsonl");
    let prior = codex_text("sameword");
    write_jsonl(&active, &[codex_header("fixture"), prior.clone(), prior]);
    let options = IndexOptions {
        local_codex_dirs: vec![dir.path().into()],
        batch_yield: Duration::ZERO,
        ..Default::default()
    };
    let mut db = in_memory();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    let before = response_ids(&db, "sameword");
    assert_eq!(before.len(), 2);
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response_ids(&db, "sameword"), before);

    let fragment = codex_text("eventually");
    let mut file = fs::OpenOptions::new().append(true).open(&active).unwrap();
    write!(file, "{fragment}").unwrap();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response(&db, "eventually").total, 0);
    writeln!(file).unwrap();
    drop(file);
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response(&db, "eventually").total, 1);

    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::rename(&active, &archive).unwrap();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response_ids(&db, "sameword"), before);
    // A replayed active copy must not increase the number of hits.
    fs::copy(&archive, &active).unwrap();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response(&db, "sameword").total, 2);
    assert_eq!(response(&db, "eventually").total, 1);
    fs::remove_file(&active).unwrap();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response(&db, "sameword").total, 2);
    let hit = &response(&db, "eventually").hits[0];
    assert_eq!(
        hit.path_or_link,
        "codex/archived_sessions/rollout-fixture.jsonl"
    );
}

fn response_ids(conn: &Connection, term: &str) -> Vec<i64> {
    response(conn, term)
        .hits
        .into_iter()
        .map(|hit| hit.id)
        .collect()
}

#[test]
fn a_replaced_carrier_reconciles_the_old_native_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions/rollout-fixture.jsonl");
    write_jsonl(
        &path,
        &[codex_header("previous"), codex_text("replacedword")],
    );
    let options = IndexOptions {
        local_codex_dirs: vec![dir.path().into()],
        batch_yield: Duration::ZERO,
        ..Default::default()
    };
    let mut db = in_memory();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response(&db, "replacedword").total, 1);

    let replacement = dir.path().join("replacement.jsonl");
    write_jsonl(&replacement, &[codex_header("new"), codex_text("newword")]);
    fs::rename(replacement, path).unwrap();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response(&db, "replacedword").total, 0);
    assert_eq!(
        response(&db, "newword").hits[0].thread.as_deref(),
        Some("new")
    );
    let status = query_status(&db, SearchScope::Fleet).unwrap();
    assert_eq!(status.hosts["localhost"].sources.len(), 1);
}

#[test]
fn exclusion_matches_case_insensitive_alias_and_exact_id_and_removes_old_hits() {
    let dir = tempfile::tempdir().unwrap();
    let received = dir.path().join("received");
    let machine = received.join("machines/old-copy");
    fs::create_dir_all(&received).unwrap();
    let receiver = Receiver::new(&received).unwrap();
    receive_jsonl(
        &receiver,
        "old-copy",
        "claude",
        "projects/fixture/thread.jsonl",
        &[claude_text("thread", "event", "staleclone")],
    );
    fs::write(
        machine.join("facts.json"),
        r#"{"hostname":"Fixture-Desktop"}"#,
    )
    .unwrap();
    receive_jsonl(
        &receiver,
        "second",
        "claude",
        "projects/fixture/thread.jsonl",
        &[claude_text("thread", "event", "secondclone")],
    );
    let local = dir.path().join("local");
    write_jsonl(
        &local.join("projects/fixture/thread.jsonl"),
        &[claude_text("thread", "event", "liveoriginal")],
    );
    let mut options = IndexOptions {
        received_dir: Some(received),
        local_claude_dirs: vec![local],
        batch_yield: Duration::ZERO,
        ..Default::default()
    };
    let mut db = in_memory();
    assert_eq!(
        index_pass(&mut db, &options, |_| Ok(())).unwrap().indexed,
        3
    );
    assert_eq!(response(&db, "staleclone").total, 1);
    options.exclude_machines = vec!["fixture-desktop".into(), "second".into()];
    assert_eq!(
        index_pass(&mut db, &options, |_| Ok(())).unwrap().indexed,
        1
    );
    assert_eq!(response(&db, "staleclone").total, 0);
    assert_eq!(response(&db, "secondclone").total, 0);
    assert_eq!(response(&db, "liveoriginal").total, 1);
}

#[test]
fn failed_batch_rolls_back_rows_fts_progress_and_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions/rollout-fixture.jsonl");
    write_jsonl(&path, &[codex_header("fixture"), codex_text("committed")]);
    let options = IndexOptions {
        local_codex_dirs: vec![dir.path().into()],
        batch_yield: Duration::ZERO,
        ..Default::default()
    };
    let mut db = in_memory();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    let before = query_status(&db, SearchScope::Fleet).unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", codex_text("rollbackword")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER deny_progress BEFORE UPDATE ON transcript_progress
         BEGIN SELECT raise(ABORT, 'fixture failure'); END;",
    )
    .unwrap();
    assert!(index_pass(&mut db, &options, |_| Ok(())).is_err());
    assert_eq!(query_status(&db, SearchScope::Fleet).unwrap(), before);
    assert_eq!(response(&db, "rollbackword").total, 0);
    db.execute_batch("DROP TRIGGER deny_progress;").unwrap();
    index_pass(&mut db, &options, |_| Ok(())).unwrap();
    assert_eq!(response(&db, "rollbackword").total, 1);
    assert_eq!(response(&db, "committed").total, 1);
}

#[test]
fn reads_a_qualified_received_rollout_through_sealed_segments() {
    let dir = tempfile::tempdir().unwrap();
    let receiver = Receiver::new(dir.path()).unwrap();
    let path = "sessions/rollout-fixture.jsonl";
    let record = codex_text(&format!("segmentproof {}", "word ".repeat(5000)));
    receive_jsonl(
        &receiver,
        "fixture-host",
        "codex",
        path,
        &[codex_header("fixture"), record],
    );
    let carrier = dir.path().join("machines/fixture-host/codex").join(path);
    if sealed::punch_supported(carrier.parent().unwrap()).unwrap() {
        assert!(sealed::seal(&carrier, 1, u64::MAX).unwrap().punched);
        assert_eq!(fs::read(&carrier).unwrap()[0], 0);
    }
    let mut db = in_memory();
    let options = IndexOptions {
        received_dir: Some(dir.path().into()),
        batch_yield: Duration::ZERO,
        ..Default::default()
    };
    assert_eq!(
        index_pass(&mut db, &options, |_| Ok(()))
            .unwrap()
            .unavailable,
        0
    );
    assert_eq!(response(&db, "segmentproof").total, 1);
    let mut file = fs::OpenOptions::new().append(true).open(&carrier).unwrap();
    writeln!(file, "{}", codex_text("unqualifiedtail")).unwrap();
    assert_eq!(
        index_pass(&mut db, &options, |_| Ok(()))
            .unwrap()
            .unavailable,
        1
    );
    assert_eq!(response(&db, "unqualifiedtail").total, 0);
    assert_eq!(response(&db, "segmentproof").total, 1);
    let status = query_status(&db, SearchScope::Fleet).unwrap();
    assert_eq!(status.hosts["fixture-host"].sources[0].state, "unavailable");
}

#[cfg(unix)]
#[test]
fn database_directory_file_and_sidecars_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("bush");
    let path = state.join("search.sqlite3");
    let db = schema::open(&path).unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&state), 0o700);
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&state.join("search.sqlite3-wal")), 0o600);
    assert_eq!(mode(&state.join("search.sqlite3-shm")), 0o600);
    let reader = schema::open_read_only(&path).unwrap();
    assert_eq!(response(&reader, "empty").total, 0);
    assert_eq!(
        db.pragma_query_value(None, "foreign_keys", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))
            .unwrap(),
        5000
    );
}

#[test]
fn dedicated_writer_pauses_across_batches_and_shuts_down_while_sensor_is_unreadable() {
    use std::{
        cell::Cell,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Instant,
    };

    use bush_search::indexer::{IndexerConfig, run_indexer_loop};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state/search.sqlite3");
    write_jsonl(
        &dir.path().join("codex/sessions/rollout-fixture.jsonl"),
        &[codex_header("fixture"), codex_text("thermalfixture")],
    );
    let config = IndexerConfig {
        database: path.clone(),
        scan_interval: Duration::from_millis(10),
        kb_dir: None,
        memory: Default::default(),
        owner_log: Default::default(),
        transcripts: IndexOptions {
            local_codex_dirs: vec![dir.path().join("codex")],
            batch_max_bytes: 32,
            batch_yield: Duration::ZERO,
            ..Default::default()
        },
    };
    let shutdown = Arc::new(AtomicBool::new(false));
    let setting = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    let thread_shutdown = Arc::clone(&shutdown);
    let thread_setting = Arc::clone(&setting);
    let handle = thread::spawn(move || {
        let mut checks = 0;
        let ticks = Cell::new(0);
        run_indexer_loop(
            &config,
            &thread_shutdown,
            || {
                checks += 1;
                let stage = thread_setting.load(Ordering::Acquire);
                let _ = tx.send((checks, stage, ticks.get()));
                match stage {
                    0 if checks < 3 => Some(64.0),
                    0 => Some(75.0),
                    1 => Some(74.0),
                    2 => Some(65.0),
                    _ => None,
                }
            },
            |_| ticks.set(ticks.get() + 1),
        )
    });

    let wait_for = |expected, min_checks| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (checks, stage, ticks) = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if stage == expected && checks >= min_checks {
                return ticks;
            }
        }
    };
    let before_pause = wait_for(0, 3);
    let db = schema::open_read_only(&path).unwrap();
    assert_eq!(response(&db, "thermalfixture").total, 0);
    setting.store(1, Ordering::Release);
    assert!(wait_for(1, 1) > before_pause);
    assert_eq!(response(&db, "thermalfixture").total, 0);
    setting.store(2, Ordering::Release);
    wait_for(2, 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while response(&db, "thermalfixture").total == 0 {
        assert!(Instant::now() < deadline, "indexer never resumed");
        thread::sleep(Duration::from_millis(10));
    }
    setting.store(3, Ordering::Release);
    wait_for(3, 1);
    shutdown.store(true, Ordering::Release);
    handle.join().unwrap().unwrap();
}
