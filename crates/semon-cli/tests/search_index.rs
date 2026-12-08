use std::{
    fs,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use bush_search::{
    indexer::{IndexerConfig, run_indexer_loop},
    query::{SearchRequest, SearchScope, search},
    schema,
};
use rusqlite::Connection;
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

fn owner_log_fixture(path: &std::path::Path) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE owner_log_entries (
            entry_id TEXT PRIMARY KEY, source_machine TEXT NOT NULL,
            source_host TEXT NOT NULL, source_env_id TEXT NOT NULL,
            thread_id TEXT NOT NULL, kind TEXT NOT NULL, item_id TEXT NOT NULL,
            link TEXT NOT NULL, authored_at TEXT NOT NULL, authored_at_ms INTEGER NOT NULL,
            captured_at TEXT NOT NULL, text TEXT NOT NULL, sha256 TEXT NOT NULL,
            card_answer_json TEXT, preview_annotation_json TEXT,
            is_private INTEGER NOT NULL DEFAULT 0, privacy_updated_at TEXT
        );
        INSERT INTO owner_log_entries
        (entry_id, source_machine, source_host, source_env_id, thread_id, kind,
         item_id, link, authored_at, authored_at_ms, captured_at, text, sha256)
        VALUES ('owner-fixture', 'machine', 'fixture-host', 'env', 'thread', 'message',
                'item', 't3://fixture/thread', '2026-01-01T00:00:00Z', 1767225600000,
                '2026-01-01T00:00:00Z', 'optin ownerlog searchable', 'digest');",
    )
    .unwrap();
}

#[test]
fn once_indexes_owner_log_with_separate_opt_in_flag_forms() {
    for equals in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let owner_db = root.path().join("owner-log.sqlite3");
        owner_log_fixture(&owner_db);
        let db = root.path().join("index/search.sqlite3");
        let mut command = Command::new(env!("CARGO_BIN_EXE_semon"));
        command.arg("search-index").arg("--db").arg(&db);
        if equals {
            command.arg(format!("--owner-log-db={}", owner_db.display()));
        } else {
            command.arg("--owner-log-db").arg(&owner_db);
        }
        let output = command
            .args(["--once", "--thermal-sensor", "off"])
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
                    query: "optin ownerlog",
                    scope: SearchScope::FleetAndOwnerLog,
                    ..Default::default()
                }
            )
            .unwrap()
            .total,
            1
        );
    }
}

#[test]
fn refuses_empty_or_duplicate_owner_log_db() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("index/search.sqlite3");
    for args in [
        vec!["--owner-log-db="],
        vec!["--owner-log-db", ""],
        vec!["--owner-log-db", "one", "--owner-log-db=two"],
        vec!["--owner-log-db=one", "--owner-log-db", "two"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_semon"))
            .arg("search-index")
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("--owner-log-db"), "{error}");
    }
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
    let db = root.path().join("index/search.sqlite3");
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
fn memory_policy_cli_is_opt_in_and_exclusive_with_legacy_selection() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("index/search.sqlite3");
    let policy_dir = root.path().join("policy-dir");
    fs::create_dir(&policy_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&policy_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let policy = policy_dir.join("policy.json");
    fs::write(
        &policy,
        br#"{"version":1,"default_scope":"deny","rules":[]}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&policy, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_semon"))
            .arg("search-index")
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!run(&["--memory-policy="]).status.success());
    assert!(
        !run(&[
            "--memory-policy",
            policy.to_str().unwrap(),
            "--memory-machine",
            "machine-a"
        ])
        .status
        .success()
    );
    assert!(
        !run(&[
            "--memory-policy",
            policy.to_str().unwrap(),
            "--memory-project",
            "project-a"
        ])
        .status
        .success()
    );
    assert!(
        !run(&[
            "--memory-policy",
            root.path().join("missing.json").to_str().unwrap()
        ])
        .status
        .success()
    );
    fs::write(
        &policy,
        br#"{"version":1,"default_scope":"fleet","rules":[]}"#,
    )
    .unwrap();
    assert!(
        !run(&["--memory-policy", policy.to_str().unwrap()])
            .status
            .success()
    );
    fs::write(
        &policy,
        br#"{"version":1,"default_scope":"deny","rules":[]}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&policy, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let output = run(&[
        "--memory-policy",
        policy.to_str().unwrap(),
        "--once",
        "--thermal-sensor",
        "off",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn broken_startup_policy_marks_existing_memory_cursors_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("index/search.sqlite3");
    let policy_dir = root.path().join("policy-dir");
    fs::create_dir(&policy_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&policy_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let policy = policy_dir.join("policy.json");
    fs::write(
        &policy,
        br#"{"version":1,"default_scope":"deny","rules":[]}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&policy, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let run = |path: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_semon"))
            .args(["search-index", "--db"])
            .arg(&db)
            .args(["--once", "--thermal-sensor", "off", "--memory-policy"])
            .arg(path)
            .output()
            .unwrap()
    };
    assert!(run(&policy).status.success());
    let conn = Connection::open(&db).unwrap();
    conn.execute("INSERT INTO source_cursors(source_id,host,source_kind,scope,state,indexed_cursor) VALUES('memory:received:machine-a','machine-a','memory','fleet','ready','rev-1')", []).unwrap();
    drop(conn);

    fs::write(&policy, b"broken").unwrap();
    assert!(!run(&policy).status.success());
    let conn = schema::open_read_only(&db).unwrap();
    let memory: String = conn
        .query_row(
            "SELECT state FROM source_cursors WHERE source_kind='memory' AND scope='fleet'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let policy: String = conn
        .query_row(
            "SELECT state FROM source_cursors WHERE source_kind='memory_policy' AND scope='fleet'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(memory, "unavailable");
    assert_eq!(policy, "unavailable");
}

#[test]
fn indexer_loop_runs_with_kb_dir_configured() {
    let root = tempfile::tempdir().unwrap();
    let kb = root.path().join("kb");
    fs::create_dir_all(&kb).unwrap();
    fs::write(kb.join("guide.md"), "loop hydraulic fixture").unwrap();
    let db = root.path().join("index/search.sqlite3");
    let owner_db = root.path().join("owner-log.sqlite3");
    owner_log_fixture(&owner_db);
    let config = IndexerConfig {
        database: db.clone(),
        transcripts: Default::default(),
        scan_interval: Duration::from_millis(1),
        kb_dir: Some(kb),
        memory: Default::default(),
        owner_log: bush_search::owner_log::OwnerLogOptions {
            db_path: Some(owner_db),
        },
    };
    let shutdown = AtomicBool::new(false);
    run_indexer_loop(
        &config,
        &shutdown,
        || Some(20.0),
        |phase| {
            if phase == bush_search::indexer::IndexerPhase::Idle {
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
    assert_eq!(
        search(
            &conn,
            &SearchRequest {
                query: "optin ownerlog",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        1
    );
}

#[cfg(unix)]
#[test]
fn daemon_reports_ready_indexing_idle_and_stopping() {
    use std::{io, os::unix::net::UnixDatagram, process::Child, time::Instant};

    fn recv_until(
        notify: &UnixDatagram,
        deadline: Instant,
        mut expected: impl FnMut(&[u8]) -> bool,
    ) -> Vec<u8> {
        let mut bytes = [0; 128];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "notification deadline expired");
            notify.set_read_timeout(Some(remaining)).unwrap();
            match notify.recv(&mut bytes) {
                Ok(size) if expected(&bytes[..size]) => return bytes[..size].to_vec(),
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    panic!("notification deadline expired")
                }
                Err(error) => panic!("notify socket: {error}"),
            }
        }
    }

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let root = tempfile::tempdir().unwrap();
    let socket_dir = tempfile::tempdir().unwrap();
    let socket = socket_dir.path().join("notify");
    let notify = UnixDatagram::bind(&socket).unwrap();
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_semon"))
            .args([
                "search-index",
                "--db",
                root.path().join("index/search.sqlite3").to_str().unwrap(),
                "--local-host",
                "fixture-host",
                "--poll-interval-secs",
                "1",
                "--thermal-sensor",
                "off",
            ])
            .env("NOTIFY_SOCKET", socket)
            .env("WATCHDOG_USEC", "30000000")
            .spawn()
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    recv_until(&notify, deadline, |message| {
        message == b"READY=1\nSTATUS=ready"
    });
    recv_until(&notify, deadline, |message| {
        message == b"WATCHDOG=1\nSTATUS=indexing"
    });
    recv_until(&notify, deadline, |message| {
        message == b"WATCHDOG=1\nSTATUS=idle"
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    recv_until(&notify, deadline, |message| {
        message == b"WATCHDOG=1\nSTATUS=indexing"
    });

    // SAFETY: the test signals only its own child process.
    assert_eq!(
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    recv_until(&notify, deadline, |message| message == b"STOPPING=1");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child did not exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn once_indexes_received_memory() {
    let root = tempfile::tempdir().unwrap();
    let received = root.path().join("received");
    let memory = received.join("machines/machine-a/memory");
    fs::create_dir_all(memory.join("claude/project-a")).unwrap();
    let received_body = b"receiver memory phrase";
    fs::write(memory.join("claude/project-a/NOTE.md"), received_body).unwrap();
    fs::write(memory.join("manifest.json"), serde_json::to_vec(&json!({
        "version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,
        "entries":[{"path":"claude/project-a/NOTE.md","sha256":"38d154d4da0e07d4d299c1c4f45ee5ee10fd756c8e11d9e538a0d997722b55ac","bytes":received_body.len(),"mtime_ms":1}]
    })).unwrap()).unwrap();
    let db = root.path().join("index/search.sqlite3");
    let output = Command::new(env!("CARGO_BIN_EXE_semon"))
        .args(["search-index", "--db"])
        .arg(&db)
        .arg("--received-dir")
        .arg(&received)
        .args([
            "--memory-machine",
            "machine-a",
            "--memory-project=project-a",
        ])
        .args(["--once", "--thermal-sensor", "off"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("search index: indexed="));
    let conn = schema::open_read_only(&db).unwrap();
    assert_eq!(
        search(
            &conn,
            &SearchRequest {
                query: "receiver",
                kind: Some("memory"),
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        1
    );
}

#[test]
fn rejects_empty_and_unsafe_memory_flags() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("index/search.sqlite3");
    for args in [
        vec!["--memory-machine="],
        vec!["--memory-machine", ""],
        vec!["--memory-project="],
        vec!["--memory-project", ""],
        vec!["--memory-project", "../private"],
        vec!["--memory-project", ".hidden"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_semon"))
            .arg("search-index")
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
}
