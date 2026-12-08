use std::{fs, path::Path};

use bush_search::{
    memory::{MemoryOptions, index_memory},
    query::{SearchRequest, search},
    schema,
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn db() -> rusqlite::Connection {
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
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
    search(
        db,
        &SearchRequest {
            query: needle,
            kind: Some("memory"),
            ..Default::default()
        },
    )
    .unwrap()
    .total
}

#[test]
fn received_memory_is_fail_closed_searchable_and_reconciled_atomically() {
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
    let before: String = db
        .query_row(
            "SELECT indexed_cursor FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    fs::write(
        root.join("machines/machine-a/memory/claude/project-a/MEMORY.md"),
        b"tampered",
    )
    .unwrap();
    let report = index_memory(&mut db, &options).unwrap();
    assert_eq!(report.unavailable, 1);
    assert_eq!(hits(&db, "pneumatic"), 1);
    let cursor: (String, Option<String>, String) = db
        .query_row(
            "SELECT state,received_cursor,indexed_cursor FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(cursor.0, "unavailable");
    assert_eq!(cursor.1, None);
    assert_eq!(cursor.2, before);
}

#[test]
fn invalid_manifest_fields_and_paths_preserve_the_snapshot() {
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
        assert_eq!(hits(&db, "preserved"), 1);
        let (state, indexed): (String, String) = db
            .query_row(
                "SELECT state,indexed_cursor FROM source_cursors WHERE source_kind='memory'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "unavailable");
        assert!(!indexed.is_empty());
    }

    manifest(root, &[(rel, b"preserved manifest phrase", 9)]);
    fs::write(&manifest_path, vec![b' '; 1024 * 1024 + 1]).unwrap();
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 1);
    assert_eq!(hits(&db, "preserved"), 1);
}

#[test]
fn invalid_missing_symlinked_and_oversized_received_inputs_preserve_the_snapshot() {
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
    let indexed: String = db
        .query_row(
            "SELECT indexed_cursor FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get(0),
        )
        .unwrap();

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
        assert_eq!(hits(&db, "preserved"), 1);
        let cursor: (String, String) = db
            .query_row(
                "SELECT state,indexed_cursor FROM source_cursors WHERE source_kind='memory'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cursor, ("unavailable".into(), indexed.clone()));
    }

    {
        fs::remove_file(&path).unwrap();
        let too_large = vec![b'x'; 4 * 1024 * 1024 + 1];
        manifest(root, &[(rel, &too_large, 9)]);
        let report = index_memory(&mut db, &options).unwrap();
        assert_eq!(report.unavailable, 1);
        assert_eq!(hits(&db, "preserved"), 1);
    }
}

#[cfg(unix)]
#[test]
fn symlinked_received_memory_directory_preserves_the_snapshot() {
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
    assert_eq!(hits(&db, "preserved"), 1);
    assert_eq!(hits(&db, "outside"), 0);
    let state: String = db
        .query_row(
            "SELECT state FROM source_cursors WHERE source_kind='memory'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "unavailable");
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

#[test]
fn local_memory_indexes_direct_markdown_and_deletion_tombstones() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("claude");
    let memory = home.join("projects/project-a/memory");
    fs::create_dir_all(&memory).unwrap();
    fs::write(memory.join("NOTE.md"), "local memory phrase").unwrap();
    fs::write(memory.join(".hidden.md"), "hidden phrase").unwrap();
    fs::write(memory.join("ignored.txt"), "ignored phrase").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(memory.join("NOTE.md"), memory.join("linked.md")).unwrap();
    }
    let mut options = MemoryOptions {
        local_claude_dirs: vec![home],
        allowed_projects: vec!["project-a".into()],
        ..Default::default()
    };
    let mut db = db();
    index_memory(&mut db, &options).unwrap();
    assert_eq!(hits(&db, "local"), 1);
    assert_eq!(hits(&db, "hidden"), 0);
    options.local_host = "renamed-local-host".into();
    index_memory(&mut db, &options).unwrap();
    let host: String = db
        .query_row(
            "SELECT host FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(host, "renamed-local-host");
    fs::remove_file(memory.join("NOTE.md")).unwrap();
    index_memory(&mut db, &options).unwrap();
    assert_eq!(hits(&db, "local"), 0);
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
}

#[test]
fn missing_local_claude_home_marks_unavailable_and_preserves_documents() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("claude-home");
    let memory = home.join("projects/project-a/memory");
    fs::create_dir_all(&memory).unwrap();
    fs::write(memory.join("NOTE.md"), "preserved local memory phrase").unwrap();
    let options = MemoryOptions {
        local_claude_dirs: vec![home.clone()],
        allowed_projects: vec!["project-a".into()],
        ..Default::default()
    };
    let mut db = db();
    index_memory(&mut db, &options).unwrap();
    fs::remove_dir_all(&home).unwrap();
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 1);
    assert_eq!(hits(&db, "preserved"), 1);
    let (state, received): (String, Option<String>) = db
        .query_row(
            "SELECT state,received_cursor FROM source_cursors WHERE source_kind='memory'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, "unavailable");
    assert_eq!(received, None);
}

#[cfg(unix)]
#[test]
fn symlinked_local_memory_directory_is_unavailable_and_preserves_documents() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("claude-home");
    let memory = home.join("projects/project-a/memory");
    fs::create_dir_all(&memory).unwrap();
    fs::write(memory.join("NOTE.md"), "preserved local memory phrase").unwrap();
    let options = MemoryOptions {
        local_claude_dirs: vec![home.clone()],
        allowed_projects: vec!["project-a".into()],
        ..Default::default()
    };
    let mut db = db();
    index_memory(&mut db, &options).unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("NOTE.md"), "external replacement").unwrap();
    fs::remove_dir_all(&memory).unwrap();
    symlink(outside, &memory).unwrap();
    assert_eq!(index_memory(&mut db, &options).unwrap().unavailable, 1);
    assert_eq!(hits(&db, "preserved"), 1);
    assert_eq!(hits(&db, "external"), 0);
}

#[test]
fn distinct_local_homes_keep_same_relative_files_separate() {
    let temp = tempfile::tempdir().unwrap();
    let home_a = temp.path().join("home-a");
    let home_b = temp.path().join("home-b");
    for (home, body) in [
        (&home_a, "first local home phrase"),
        (&home_b, "second local home phrase"),
    ] {
        let memory = home.join("projects/project-a/memory");
        fs::create_dir_all(&memory).unwrap();
        fs::write(memory.join("NOTE.md"), body).unwrap();
    }
    let options = MemoryOptions {
        local_claude_dirs: vec![home_a.clone(), home_b.clone(), home_a],
        allowed_projects: vec!["project-a".into()],
        ..Default::default()
    };
    let mut db = db();
    assert_eq!(index_memory(&mut db, &options).unwrap().indexed, 2);
    assert_eq!(hits(&db, "first"), 1);
    assert_eq!(hits(&db, "second"), 1);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM source_cursors WHERE source_kind='memory' AND state='ready'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap(),
        2
    );
}
