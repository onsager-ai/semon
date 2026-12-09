use std::{fs, path::Path};

use bush_search::{
    memory::{MemoryOptions, index_memory},
    query::{
        MemoryPolicyExpectation, SearchRequest, SearchScope, query_status_with_checks, search,
        search_with_checks,
    },
    schema,
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn db() -> rusqlite::Connection {
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        schema::SCHEMA_VERSION
    );
    db
}

fn manifest(root: &Path, entries: &[(&str, &[u8], i64)]) {
    let memory = root.join("machines/machine-a/memory");
    fs::create_dir_all(&memory).unwrap();
    let entries: Vec<_> = entries.iter().map(|(path, body, mtime)| {
        let file = memory.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, body).unwrap();
        json!({"path":path,"sha256":hex::encode(Sha256::digest(body)),"bytes":body.len(),"mtime_ms":mtime})
    }).collect();
    fs::write(
        memory.join("manifest.json"),
        serde_json::to_vec(&json!({
            "version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":entries
        }))
        .unwrap(),
    )
    .unwrap();
}

fn received(root: &Path, projects: &[&str]) -> MemoryOptions {
    MemoryOptions {
        received_dir: Some(root.into()),
        allowed_received_machines: vec!["machine-a".into()],
        allowed_projects: projects.iter().map(|s| (*s).into()).collect(),
        ..Default::default()
    }
}

fn hits(db: &rusqlite::Connection, needle: &str) -> i64 {
    let expectation = policy_expectation(db);
    search_with_checks(
        db,
        &SearchRequest {
            query: needle,
            kind: Some("memory"),
            ..Default::default()
        },
        &expectation,
        |_| Ok(()),
    )
    .unwrap()
    .total
}

fn write_policy(path: &Path, rules: serde_json::Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        path,
        serde_json::to_vec(&json!({"version":1,"default_scope":"deny","rules":rules})).unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn scoped_hits(db: &rusqlite::Connection, needle: &str, scope: SearchScope) -> i64 {
    let expectation = policy_expectation(db);
    search_with_checks(
        db,
        &SearchRequest {
            query: needle,
            kind: Some("memory"),
            scope,
            ..Default::default()
        },
        &expectation,
        |_| Ok(()),
    )
    .unwrap()
    .total
}

fn assert_memory_purged(db: &rusqlite::Connection) {
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE kind='memory'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_fleet_memory_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    let (state, indexed): (String, Option<String>) = db.query_row(
        "SELECT state,indexed_cursor FROM source_cursors WHERE source_kind='memory' AND scope='fleet'", [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    assert_eq!(state, "unavailable");
    assert_eq!(indexed, None);
}

fn policy_expectation(db: &rusqlite::Connection) -> MemoryPolicyExpectation {
    let read = |scope: &str| {
        db.query_row("SELECT indexed_cursor FROM source_cursors WHERE source_id='memory:policy' AND scope=?1", [scope], |r| r.get::<_, Option<String>>(0)).ok().flatten()
    };
    let fleet_revision = read("fleet");
    let owner_revision = read("owner_log");
    MemoryPolicyExpectation {
        configured: fleet_revision.is_some() || owner_revision.is_some(),
        fleet_revision,
        owner_revision,
    }
}

#[test]
fn live_policy_verification_gates_memory_queries_until_reindex() {
    let temp = tempfile::tempdir().unwrap();
    manifest(
        temp.path(),
        &[("claude/project-a/NOTE.md", b"secret memory phrase", 1)],
    );
    let policy_path = temp.path().join("policy-dir/policy.json");
    write_policy(
        &policy_path,
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"}]),
    );
    let mut options = received(temp.path(), &[]);
    options.policy_path = Some(policy_path.clone());
    let mut db = db();
    index_memory(&mut db, &options).unwrap();
    for (key, text) in [
        ("transcript-1", "common word"),
        ("transcript-2", "common common word"),
    ] {
        db.execute("INSERT INTO documents(source_key,source_id,kind,scope,host,path_or_link,text) VALUES(?1,'transcript-source','user','fleet','host',?1,?2)", [key, text]).unwrap();
        let id = db.last_insert_rowid();
        db.execute(
            "INSERT INTO documents_fleet_fts(rowid,text) VALUES(?1,?2)",
            rusqlite::params![id, text],
        )
        .unwrap();
    }
    let (fleet_revision, owner_revision) =
        bush_search::memory::verified_policy_revisions(&policy_path).unwrap();
    let expected = MemoryPolicyExpectation {
        configured: true,
        fleet_revision: Some(fleet_revision.clone()),
        owner_revision: Some(owner_revision),
    };
    assert_eq!(
        search_with_checks(
            &db,
            &SearchRequest {
                query: "secret",
                kind: Some("memory"),
                ..Default::default()
            },
            &expected,
            |_| Ok(())
        )
        .unwrap()
        .total,
        1
    );
    fs::write(&policy_path, b"broken").unwrap();
    let owner_failed = MemoryPolicyExpectation {
        configured: true,
        fleet_revision: Some(fleet_revision.clone()),
        owner_revision: None,
    };
    assert!(
        search_with_checks(
            &db,
            &SearchRequest {
                query: "secret",
                kind: Some("memory"),
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            },
            &owner_failed,
            |_| Ok(())
        )
        .is_err()
    );
    assert!(
        search_with_checks(
            &db,
            &SearchRequest {
                query: "common",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            },
            &owner_failed,
            |_| Ok(())
        )
        .is_err()
    );
    assert_eq!(
        search_with_checks(
            &db,
            &SearchRequest {
                query: "secret",
                kind: Some("memory"),
                ..Default::default()
            },
            &owner_failed,
            |_| Ok(())
        )
        .unwrap()
        .total,
        1
    );
    let fleet_failed = MemoryPolicyExpectation {
        configured: true,
        fleet_revision: None,
        owner_revision: None,
    };
    let status =
        query_status_with_checks(&db, SearchScope::Fleet, &fleet_failed, |_| Ok(())).unwrap();
    let source = status
        .hosts
        .values()
        .flat_map(|host| &host.sources)
        .find(|source| source.source_kind == "memory" && source.scope == "fleet")
        .unwrap();
    assert_eq!(source.state, "unavailable");
    assert_eq!(source.lag_secs, None);
    assert_eq!(source.received_cursor, None);
    assert_eq!(source.received_at_ms, None);
    assert_eq!(source.indexed_cursor, None);
    assert_eq!(source.indexed_at_ms, None);
    assert_eq!(
        search_with_checks(
            &db,
            &SearchRequest {
                query: "secret",
                ..Default::default()
            },
            &fleet_failed,
            |_| Ok(())
        )
        .unwrap()
        .total,
        0
    );
    assert!(
        search_with_checks(
            &db,
            &SearchRequest {
                query: "secret",
                kind: Some("memory"),
                scope: SearchScope::Fleet,
                ..Default::default()
            },
            &fleet_failed,
            |_| Ok(())
        )
        .is_err()
    );
    let valid_non_memory = search_with_checks(
        &db,
        &SearchRequest {
            query: "common",
            ..Default::default()
        },
        &expected,
        |_| Ok(()),
    )
    .unwrap()
    .hits
    .into_iter()
    .filter(|hit| hit.kind == "user")
    .map(|hit| (hit.id, hit.score))
    .collect::<Vec<_>>();
    let failed_non_memory = search_with_checks(
        &db,
        &SearchRequest {
            query: "common",
            ..Default::default()
        },
        &fleet_failed,
        |_| Ok(()),
    )
    .unwrap()
    .hits
    .into_iter()
    .filter(|hit| hit.kind == "user")
    .map(|hit| (hit.id, hit.score))
    .collect::<Vec<_>>();
    assert_eq!(valid_non_memory, failed_non_memory);
    index_memory(&mut db, &options).unwrap();
    let after_indexer_failure = search_with_checks(
        &db,
        &SearchRequest {
            query: "common",
            ..Default::default()
        },
        &fleet_failed,
        |_| Ok(()),
    )
    .unwrap()
    .hits
    .into_iter()
    .filter(|hit| hit.kind == "user")
    .map(|hit| (hit.id, hit.score))
    .collect::<Vec<_>>();
    assert_eq!(valid_non_memory, after_indexer_failure);
}

#[test]
fn owner_policy_edits_leave_fleet_revision_and_watermark_unchanged() {
    use bush_search::memory::MemoryPolicy;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[
            ("claude/project-a/PUBLIC.md", b"public phrase", 1),
            ("claude/project-a/PRIVATE.md", b"private phrase", 2),
        ],
    );
    let path = root.join("policy-dir/policy.json");
    let policy_rules = json!([
        {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"},
        {"origin":"machine-a","harness":"claude","project":"project-a","file":"PRIVATE.md","scope":"owner_log"}
    ]);
    write_policy(&path, policy_rules.clone());
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.policy_path = Some(path.clone());
    let mut db = schema::open(&root.join("index/search.sqlite3")).unwrap();
    index_memory(&mut db, &options).unwrap();
    let fleet_before: (Option<String>, Option<String>, Option<i64>, Option<i64>) = db.query_row(
        "SELECT received_cursor,indexed_cursor,received_at_ms,indexed_at_ms FROM source_cursors WHERE source_kind='memory' AND scope='fleet'", [],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    ).unwrap();
    let digest_before = MemoryPolicy::load(&path).unwrap().fleet_policy_digest();

    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"},
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"PRIVATE.md","scope":"deny"},
            {"origin":"machine-a","harness":"claude","project":"project-c","scope":"owner_log"}
        ]),
    );
    let digest_after = MemoryPolicy::load(&path).unwrap().fleet_policy_digest();
    assert_eq!(digest_before, digest_after);
    index_memory(&mut db, &options).unwrap();
    let fleet_after: (Option<String>, Option<String>, Option<i64>, Option<i64>) = db.query_row(
        "SELECT received_cursor,indexed_cursor,received_at_ms,indexed_at_ms FROM source_cursors WHERE source_kind='memory' AND scope='fleet'", [],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    ).unwrap();
    assert_eq!(fleet_before, fleet_after);
}

#[test]
fn adding_owner_log_file_rule_does_not_change_file_level_fleet_revision() {
    use bush_search::memory::MemoryPolicy;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[
            ("claude/project-a/PUBLIC.md", b"public phrase", 1),
            ("claude/project-a/PRIVATE.md", b"private phrase", 2),
        ],
    );
    let path = root.join("policy-dir/policy.json");
    write_policy(
        &path,
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","file":"PUBLIC.md","scope":"fleet"}]),
    );
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.policy_path = Some(path.clone());
    let mut db = schema::open(&root.join("index/search.sqlite3")).unwrap();
    index_memory(&mut db, &options).unwrap();
    let fleet_before: (Option<String>, Option<String>, Option<i64>, Option<i64>) = db.query_row(
        "SELECT received_cursor,indexed_cursor,received_at_ms,indexed_at_ms FROM source_cursors WHERE source_kind='memory' AND scope='fleet'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).unwrap();
    let digest_before = MemoryPolicy::load(&path).unwrap().fleet_policy_digest();

    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"PUBLIC.md","scope":"fleet"},
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"PRIVATE.md","scope":"owner_log"}
        ]),
    );
    assert_eq!(
        digest_before,
        MemoryPolicy::load(&path).unwrap().fleet_policy_digest()
    );
    index_memory(&mut db, &options).unwrap();
    let fleet_after: (Option<String>, Option<String>, Option<i64>, Option<i64>) = db.query_row(
        "SELECT received_cursor,indexed_cursor,received_at_ms,indexed_at_ms FROM source_cursors WHERE source_kind='memory' AND scope='fleet'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).unwrap();
    assert_eq!(fleet_before, fleet_after);
}

#[test]
fn policy_revocation_deletes_denied_file_before_snapshot_failure() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[
            ("claude/project-a/A.md", b"keep this fleet phrase", 1),
            ("claude/project-a/B.md", b"revoke this fleet phrase", 2),
        ],
    );
    let path = root.join("policy-dir/policy.json");
    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"}
        ]),
    );
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.policy_path = Some(path.clone());
    let mut db = schema::open(&root.join("index/search.sqlite3")).unwrap();
    index_memory(&mut db, &options).unwrap();

    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"},
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"B.md","scope":"deny"}
        ]),
    );
    fs::write(
        root.join("machines/machine-a/memory/manifest.json"),
        b"broken",
    )
    .unwrap();
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 1);
    assert_eq!(db.query_row("SELECT count(*) FROM documents WHERE kind='memory' AND path_or_link='claude/project-a/B.md'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents_fleet_memory_fts WHERE text MATCH 'revoke'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let policy_state: String = db
        .query_row(
            "SELECT state FROM source_cursors WHERE source_kind='memory_policy' AND scope='fleet'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(policy_state, "ready");
}

#[test]
fn broken_owner_memory_file_keeps_fleet_scope_ready_and_fresh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[
            ("claude/project-a/FLEET.md", b"fleet searchable phrase", 1),
            ("claude/project-a/OWNER.md", b"owner private phrase", 2),
        ],
    );
    let policy_path = root.join("policy-dir/policy.json");
    write_policy(
        &policy_path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"FLEET.md","scope":"fleet"},
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"OWNER.md","scope":"owner_log"}
        ]),
    );
    let mut options = received(root, &[]);
    options.policy_path = Some(policy_path);
    let mut db = schema::open(&root.join("index/search.sqlite3")).unwrap();
    index_memory(&mut db, &options).unwrap();
    let request = SearchRequest {
        query: "fleet searchable",
        kind: Some("memory"),
        scope: SearchScope::Fleet,
        ..Default::default()
    };
    let before = search_with_checks(&db, &request, &policy_expectation(&db), |_| Ok(())).unwrap();
    fs::remove_file(root.join("machines/machine-a/memory/claude/project-a/OWNER.md")).unwrap();
    let report = index_memory(&mut db, &options).unwrap();
    assert_eq!(report.unavailable, 1);
    let after = search_with_checks(&db, &request, &policy_expectation(&db), |_| Ok(())).unwrap();
    assert_eq!(after.total, 1);
    assert_eq!(after.index_as_of, before.index_as_of);
    assert_eq!(scoped_hits(&db, "fleet searchable", SearchScope::Fleet), 1);
    assert_eq!(
        db.query_row(
            "SELECT state FROM source_cursors WHERE source_kind='memory' AND scope='fleet'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "ready"
    );
    assert_eq!(
        db.query_row(
            "SELECT state FROM source_cursors WHERE source_kind='memory' AND scope='owner_log'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "unavailable"
    );
}

#[test]
fn policy_restricts_and_reconciles_memory_between_corpora() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[
            ("claude/project-a/MEMORY.md", b"alpha policy text", 1),
            ("claude/project-a/other.md", b"beta policy text", 2),
        ],
    );
    let path = root.join("policy-dir/policy.json");
    let fleet =
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"}]);
    write_policy(&path, fleet.clone());
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.allowed_projects.clear();
    options.policy_path = Some(path.clone());
    let mut db = schema::open(&root.join("index/search.sqlite3")).unwrap();
    index_memory(&mut db, &options).unwrap();
    assert_eq!(scoped_hits(&db, "alpha", SearchScope::Fleet), 1);
    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"},
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"MEMORY.md","scope":"owner_log"}
        ]),
    );
    index_memory(&mut db, &options).unwrap();
    assert_eq!(scoped_hits(&db, "alpha", SearchScope::Fleet), 0);
    assert_eq!(scoped_hits(&db, "alpha", SearchScope::FleetAndOwnerLog), 1);
    assert_eq!(scoped_hits(&db, "beta", SearchScope::Fleet), 1);
    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"owner_log"},
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"MEMORY.md","scope":"fleet"}
        ]),
    );
    index_memory(&mut db, &options).unwrap();
    assert_eq!(scoped_hits(&db, "alpha", SearchScope::Fleet), 0);
    assert_eq!(scoped_hits(&db, "alpha", SearchScope::FleetAndOwnerLog), 1);
    write_policy(&path, fleet.clone());
    index_memory(&mut db, &options).unwrap();
    assert_eq!(scoped_hits(&db, "alpha", SearchScope::Fleet), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_owner_log_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    write_policy(
        &path,
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","file":"MEMORY.md","scope":"deny"}]),
    );
    index_memory(&mut db, &options).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE kind='memory'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_fleet_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_fleet_memory_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents_owner_log_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn missing_privileged_memory_source_marks_only_owner_scope_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[("claude/project-a/MEMORY.md", b"owner classified text", 1)],
    );
    let path = root.join("policy-dir/policy.json");
    write_policy(
        &path,
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"owner_log"}]),
    );
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.allowed_projects.clear();
    options.policy_path = Some(path);
    fs::remove_file(root.join("machines/machine-a/memory/manifest.json")).unwrap();
    let mut db = schema::open(&root.join("index/search.sqlite3")).unwrap();
    let report = index_memory(&mut db, &options).unwrap();
    assert_eq!(report.unavailable, 1);
    assert_eq!(
        db.query_row(
            "SELECT state FROM source_cursors WHERE scope='owner_log' AND source_kind='memory'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "unavailable"
    );
    assert_eq!(scoped_hits(&db, "anything", SearchScope::Fleet), 0);
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "owner",
                kind: Some("memory"),
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE kind='memory'",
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
}

#[test]
fn invalid_runtime_policy_marks_owner_scope_unavailable_and_recovers() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[("claude/project-a/MEMORY.md", b"private owner phrase", 1)],
    );
    let path = root.join("policy-dir/policy.json");
    write_policy(
        &path,
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"owner_log"}]),
    );
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.allowed_projects.clear();
    options.policy_path = Some(path.clone());
    let mut db = schema::open(&root.join("index/search.sqlite3")).unwrap();
    index_memory(&mut db, &options).unwrap();
    fs::write(&path, b"invalid").unwrap();
    let report = index_memory(&mut db, &options).unwrap();
    assert_eq!(report.unavailable, 1);
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "private",
                kind: Some("memory"),
                scope: SearchScope::Fleet,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        search(
            &db,
            &SearchRequest {
                query: "private",
                scope: SearchScope::Fleet,
                ..Default::default()
            }
        )
        .unwrap()
        .total,
        0
    );
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "private",
                kind: Some("memory"),
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .is_err()
    );
    write_policy(
        &path,
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"owner_log"}]),
    );
    index_memory(&mut db, &options).unwrap();
    assert_eq!(
        scoped_hits(&db, "private", SearchScope::FleetAndOwnerLog),
        1
    );
}

#[test]
fn policy_rejects_invalid_rules_and_private_files() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("policy-dir/policy.json");
    write_policy(
        &path,
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"}]),
    );
    assert!(bush_search::memory::MemoryPolicy::load(&path).is_ok());
    for invalid in [
        json!({"version":2,"default_scope":"deny","rules":[]}),
        json!({"version":1,"default_scope":"fleet","rules":[]}),
        json!({"version":1,"default_scope":"deny","extra":true,"rules":[]}),
        json!({"version":1,"default_scope":"deny","rules":[{"origin":"machine-a","harness":"codex","project":"project-a","scope":"fleet"}]}),
        json!({"version":1,"default_scope":"deny","rules":[{"origin":"machine-a","harness":"claude","project":"../escape","scope":"fleet"}]}),
        json!({"version":1,"default_scope":"deny","rules":[{"origin":"machine-a","harness":"claude","project":"project-a","file":"../escape.md","scope":"fleet"}]}),
    ] {
        write_policy(&path, invalid["rules"].clone());
        if invalid["extra"].is_boolean()
            || invalid["version"] != 1
            || invalid["default_scope"] != "deny"
        {
            fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        assert!(bush_search::memory::MemoryPolicy::load(&path).is_err());
    }
    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"},
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"owner_log"}
        ]),
    );
    assert!(bush_search::memory::MemoryPolicy::load(&path).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        write_policy(
            &path,
            json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"}]),
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(bush_search::memory::MemoryPolicy::load(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = temp.path().join("linked.json");
        symlink(&path, &link).unwrap();
        assert!(bush_search::memory::MemoryPolicy::load(&link).is_err());
    }
}

#[test]
fn unavailable_policy_reconciles_denied_and_narrowed_scopes_and_phase_one() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[("claude/project-a/MEMORY.md", b"scope transition phrase", 1)],
    );
    let path = root.join("policy-dir/policy.json");
    let rule = |scope: &str| json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":scope}]);
    write_policy(&path, rule("fleet"));
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.policy_path = Some(path.clone());
    let mut db = db();
    index_memory(&mut db, &options).unwrap();
    fs::remove_file(root.join("machines/machine-a/memory/manifest.json")).unwrap();
    write_policy(&path, rule("owner_log"));
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 1);
    assert_eq!(scoped_hits(&db, "scope transition", SearchScope::Fleet), 0);
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "scope transition",
                kind: Some("memory"),
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE kind='memory'",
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
    let scopes: Vec<String> = db
        .prepare("SELECT scope FROM source_cursors WHERE source_kind='memory'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(scopes, vec!["owner_log"]);
    write_policy(&path, rule("deny"));
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 0);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    write_policy(&path, rule("owner_log"));
    manifest(
        root,
        &[("claude/project-a/MEMORY.md", b"phase transition private", 2)],
    );
    index_memory(&mut db, &options).unwrap();
    options.allowed_received_machines = vec!["machine-a".into()];
    options.allowed_projects = vec!["project-a".into()];
    options.policy_path = None;
    index_memory(&mut db, &options).unwrap();
    assert!(
        search(
            &db,
            &SearchRequest {
                query: "phase transition",
                kind: Some("memory"),
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .is_err()
    );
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
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM source_cursors WHERE source_kind='memory' AND scope='owner_log'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM source_cursors WHERE source_kind='memory' AND scope='fleet'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(scoped_hits(&db, "phase transition", SearchScope::Fleet), 1);

    options.allowed_received_machines.clear();
    options.allowed_projects.clear();
    index_memory(&mut db, &options).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM documents WHERE kind='memory'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn policy_unchanged_fast_path_and_digest_invalidation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[("claude/project-a/MEMORY.md", b"fast path phrase", 1)],
    );
    let path = root.join("policy-dir/policy.json");
    let base =
        json!([{"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"}]);
    write_policy(&path, base.clone());
    let mut options = received(root, &[]);
    options.allowed_received_machines.clear();
    options.policy_path = Some(path.clone());
    let mut db = db();
    index_memory(&mut db, &options).unwrap();
    db.execute(
        "UPDATE source_cursors SET indexed_at_ms=7 WHERE source_kind='memory'",
        [],
    )
    .unwrap();
    index_memory(&mut db, &options).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT indexed_at_ms FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        7
    );
    let old_cursor: String = db
        .query_row(
            "SELECT received_cursor FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    write_policy(
        &path,
        json!([
            {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"},
            {"origin":"machine-a","harness":"claude","project":"project-a","file":"MEMORY.md","scope":"owner_log"}
        ]),
    );
    index_memory(&mut db, &options).unwrap();
    let cursor: String = db.query_row("SELECT received_cursor FROM source_cursors WHERE scope='fleet' AND source_kind='memory'", [], |r| r.get(0)).unwrap();
    assert_ne!(cursor, old_cursor);
}

#[test]
fn received_memory_is_purged_when_source_becomes_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[(
            "claude/project-a/MEMORY.md",
            b"remember hydraulic key=sk-abcdefghijklmnopqrstuvwxyz",
            1_700_000_000_000,
        )],
    );
    let mut db = db();
    assert_eq!(
        index_memory(&mut db, &received(root, &[])).unwrap().indexed,
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    let mut denied = received(root, &["project-a"]);
    denied.allowed_received_machines.clear();
    assert_eq!(index_memory(&mut db, &denied).unwrap().indexed, 0);
    let options = received(root, &["project-a"]);
    assert_eq!(index_memory(&mut db, &options).unwrap().indexed, 1);
    assert_eq!(hits(&db, "hydraulic"), 1);
    let row: (String, String, Option<i64>) = db
        .query_row("SELECT kind,scope,authored_at_ms FROM documents", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(
        row,
        ("memory".into(), "fleet".into(), Some(1_700_000_000_000))
    );
    let text: String = db
        .query_row("SELECT text FROM documents", [], |r| r.get(0))
        .unwrap();
    assert!(!text.contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert!(text.contains("*"));
    manifest(
        root,
        &[(
            "claude/project-a/MEMORY.md",
            b"replacement pneumatic fixture",
            1_700_000_000_100,
        )],
    );
    index_memory(&mut db, &options).unwrap();
    assert_eq!(hits(&db, "hydraulic"), 0);
    assert_eq!(hits(&db, "pneumatic"), 1);
    assert_eq!(
        db.query_row("SELECT count(*) FROM documents", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    fs::write(
        root.join("machines/machine-a/memory/claude/project-a/MEMORY.md"),
        b"tampered",
    )
    .unwrap();
    let report = index_memory(&mut db, &options).unwrap();
    assert_eq!(report.unavailable, 1);
    assert_eq!(hits(&db, "pneumatic"), 0);
    assert_memory_purged(&db);
}

#[test]
fn invalid_manifest_fields_and_paths_purge_the_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rel = "claude/project-a/MEMORY.md";
    let memory = root.join("machines/machine-a/memory");
    let manifest_path = memory.join("manifest.json");
    let options = received(root, &["project-a"]);
    let mut db = db();
    manifest(root, &[(rel, b"preserved manifest phrase", 9)]);
    index_memory(&mut db, &options).unwrap();

    let invalid_manifests = [
        json!({"version":2,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":2,"entries":[]}),
        json!({"version":1,"generated_at":"not-rfc3339","redactor_version":1,"entries":[]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[
            {"path":rel,"sha256":hex::encode(Sha256::digest(b"preserved manifest phrase")),"bytes":25,"mtime_ms":9},
            {"path":rel,"sha256":hex::encode(Sha256::digest(b"preserved manifest phrase")),"bytes":25,"mtime_ms":9}
        ]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[
            {"path":rel,"sha256":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","bytes":25,"mtime_ms":9}
        ]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[
            {"path":rel,"sha256":hex::encode(Sha256::digest(b"preserved manifest phrase")),"bytes":25,"mtime_ms":-1}
        ]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[
            {"path":"claude/project-a/.hidden.md","sha256":"0".repeat(64),"bytes":0,"mtime_ms":9}
        ]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[
            {"path":"claude/project-a/note.md.seal","sha256":"0".repeat(64),"bytes":0,"mtime_ms":9}
        ]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[
            {"path":"claude/project-a/key.key","sha256":"0".repeat(64),"bytes":0,"mtime_ms":9}
        ]}),
        json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[
            {"path":"claude/project-a/../NOTE.md","sha256":"0".repeat(64),"bytes":0,"mtime_ms":9}
        ]}),
    ];
    for invalid in invalid_manifests {
        manifest(root, &[(rel, b"preserved manifest phrase", 9)]);
        fs::write(&manifest_path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        let report = index_memory(&mut db, &options).unwrap();
        assert_eq!(report.unavailable, 1);
        assert_eq!(hits(&db, "preserved"), 0);
        assert_memory_purged(&db);
    }

    manifest(root, &[(rel, b"preserved manifest phrase", 9)]);
    fs::write(&manifest_path, vec![b' '; 1024 * 1024 + 1]).unwrap();
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 1);
    assert_eq!(hits(&db, "preserved"), 0);
    assert_memory_purged(&db);
}

#[test]
fn invalid_missing_symlinked_and_oversized_received_inputs_purge_the_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rel = "claude/project-a/MEMORY.md";
    let memory = root.join("machines/machine-a/memory");
    let path = memory.join(rel);
    let manifest_path = memory.join("manifest.json");
    let options = received(root, &["project-a"]);
    let mut db = db();
    manifest(root, &[(rel, b"preserved memory phrase", 9)]);
    index_memory(&mut db, &options).unwrap();

    for corrupt in 0..4 {
        manifest(root, &[(rel, b"preserved memory phrase", 9)]);
        match corrupt {
            0 => fs::write(&manifest_path, b"{\"unknown\":true}").unwrap(),
            1 => fs::remove_file(&path).unwrap(),
            2 => fs::write(&path, b"digest mismatch").unwrap(),
            3 => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::symlink;
                    let target = root.join("outside.md");
                    fs::write(&target, b"preserved memory phrase").unwrap();
                    fs::remove_file(&path).unwrap();
                    symlink(target, &path).unwrap();
                }
                #[cfg(not(unix))]
                continue;
            }
            _ => unreachable!(),
        }
        let report = index_memory(&mut db, &options).unwrap();
        assert_eq!(report.unavailable, 1);
        assert_eq!(hits(&db, "preserved"), 0);
        assert_memory_purged(&db);
    }

    {
        fs::remove_file(&path).unwrap();
        let too_large = vec![b'x'; 4 * 1024 * 1024 + 1];
        manifest(root, &[(rel, &too_large, 9)]);
        let report = index_memory(&mut db, &options).unwrap();
        assert_eq!(report.unavailable, 1);
        assert_eq!(hits(&db, "preserved"), 0);
        assert_memory_purged(&db);
    }
}

#[cfg(unix)]
#[test]
fn symlinked_received_memory_directory_purges_the_snapshot() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let rel = "claude/project-a/MEMORY.md";
    let memory = root.join("machines/machine-a/memory");
    let options = received(root, &["project-a"]);
    let mut db = db();
    manifest(root, &[(rel, b"preserved received memory", 9)]);
    index_memory(&mut db, &options).unwrap();
    let outside = root.join("outside-memory");
    fs::create_dir(&outside).unwrap();
    manifest(&outside, &[(rel, b"outside memory phrase", 10)]);
    let outside_memory = outside.join("machines/machine-a/memory");
    fs::remove_dir_all(&memory).unwrap();
    symlink(outside_memory, &memory).unwrap();
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 1);
    assert_eq!(hits(&db, "preserved"), 0);
    assert_eq!(hits(&db, "outside"), 0);
    assert_memory_purged(&db);
}

#[test]
fn manifest_tombstone_and_allowlist_change_delete_only_search_rows() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    manifest(
        root,
        &[
            ("claude/project-a/a.md", b"alpha memory", 1),
            ("claude/project-b/b.md", b"beta memory", 2),
        ],
    );
    let mut db = db();
    let options = received(root, &["project-a", "project-b"]);
    index_memory(&mut db, &options).unwrap();
    assert_eq!(hits(&db, "beta"), 1);
    manifest(
        root,
        &[
            ("claude/project-a/a.md", b"alpha memory", 1),
            ("claude/project-b/b.md", b"beta memory", 2),
        ],
    );
    let memory = root.join("machines/machine-a/memory");
    fs::write(memory.join("manifest.json"), serde_json::to_vec(&json!({"version":1,"generated_at":"2026-12-08T00:00:00Z","redactor_version":1,"entries":[{"path":"claude/project-a/a.md","sha256":hex::encode(Sha256::digest(b"alpha memory")),"bytes":12,"mtime_ms":1}]})).unwrap()).unwrap();
    index_memory(&mut db, &options).unwrap();
    assert_eq!(hits(&db, "beta"), 0);
    assert!(memory.join("claude/project-b/b.md").exists());
    let restricted = received(root, &["project-b"]);
    index_memory(&mut db, &restricted).unwrap();
    assert_eq!(hits(&db, "alpha"), 0);
    assert_eq!(hits(&db, "beta"), 0);
    let mut excluded = received(root, &["project-a"]);
    excluded.exclude_machines.push("machine-a".into());
    index_memory(&mut db, &excluded).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}
