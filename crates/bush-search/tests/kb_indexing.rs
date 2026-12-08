use std::{
    fs,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use bush_search::{
    kb::index_kb_dir,
    query::{SearchRequest, SearchScope, query_status, search},
    schema,
};
use rusqlite::Connection;

const HOST: &str = "fixture-host";

fn database() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
    db
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn set_modified(path: &Path, seconds: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

fn matches(db: &Connection, query: &str, kind: &str) -> i64 {
    search(
        db,
        &SearchRequest {
            query,
            kind: Some(kind),
            ..Default::default()
        },
    )
    .unwrap()
    .total
}

fn aliases(db: &Connection) -> Vec<(String, String)> {
    db.prepare("SELECT alias, target FROM glossary_aliases ORDER BY alias, target")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn skips_omitted_and_missing_directories_and_retains_unavailable_snapshot() {
    let mut db = database();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("knowledge");

    for path in [None, Some(root.as_path())] {
        let report = index_kb_dir(&mut db, HOST, path).unwrap();
        assert!(report.skipped);
        assert_eq!((report.indexed, report.deleted), (0, 0));
    }
    assert!(
        query_status(&db, SearchScope::Fleet)
            .unwrap()
            .hosts
            .is_empty()
    );

    write(&root, "guide.md", "hydraulic press");
    index_kb_dir(&mut db, HOST, Some(&root)).unwrap();
    fs::remove_dir_all(&root).unwrap();
    assert!(index_kb_dir(&mut db, HOST, Some(&root)).unwrap().skipped);
    let status = query_status(&db, SearchScope::Fleet).unwrap();
    assert_eq!(status.hosts[HOST].sources[0].state, "unavailable");
    assert_eq!(matches(&db, "hydraulic", "kb"), 1);
}

#[test]
fn unreadable_markdown_marks_existing_kb_cursor_unavailable() {
    let mut db = database();
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "guide.md", "hydraulic press");
    index_kb_dir(&mut db, HOST, Some(root.path())).unwrap();
    fs::write(root.path().join("broken.md"), [0xff]).unwrap();

    let report = index_kb_dir(&mut db, HOST, Some(root.path())).unwrap();
    assert!(report.skipped);
    assert_eq!(
        query_status(&db, SearchScope::Fleet).unwrap().hosts[HOST].sources[0].state,
        "unavailable"
    );
    assert_eq!(matches(&db, "hydraulic", "kb"), 1);
}

#[test]
fn indexes_nested_markdown_and_expands_glossary_aliases() {
    let mut db = database();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "manuals/café.md", "Use a hydraulic press.");
    set_modified(&root.join("manuals/café.md"), 1_700_000_000);
    write(
        root,
        "manuals/glossary.md",
        "## Parts\nAliases: ignored alias",
    );
    write(root, ".git/private.md", "hidden content");
    write(root, ".hidden.md", "hidden filename content");
    write(root, "manuals/skip.txt", "plain text");
    write(
        root,
        "Glossary.MD",
        "## Hydraulic Press\nAliases: short name, other name, , SHORT   NAME\n\
         ```inline```\n## Inline code remains prose\nAliases: inline alias\n\
         ```md\n## Example only\nAliases: ignored alias\n```\n\
         ## Gauge\n**Aliases:** dial, indicator\n\
         ## Spanner\n**Aliases.** wrench",
    );

    let report = index_kb_dir(&mut db, HOST, Some(root)).unwrap();
    assert_eq!(report.indexed, 6);
    assert_eq!(
        count(&db, "SELECT count(*) FROM documents WHERE scope='fleet'"),
        6
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM documents_owner_log_fts"),
        0
    );
    assert_eq!(matches(&db, "parts", "kb"), 1);
    assert_eq!(matches(&db, "hidden", "kb"), 0);
    assert_eq!(matches(&db, "filename", "kb"), 0);
    assert_eq!(matches(&db, "plain", "kb"), 0);
    assert_eq!(
        aliases(&db),
        [
            ("dial".to_owned(), "Gauge".to_owned()),
            ("indicator".to_owned(), "Gauge".to_owned()),
            (
                "inline alias".to_owned(),
                "Inline code remains prose".to_owned(),
            ),
            ("other name".to_owned(), "Hydraulic Press".to_owned()),
            ("short name".to_owned(), "Hydraulic Press".to_owned()),
            ("wrench".to_owned(), "Spanner".to_owned()),
        ]
    );
    let hits = search(
        &db,
        &SearchRequest {
            query: "short name",
            kind: Some("kb"),
            ..Default::default()
        },
    )
    .unwrap()
    .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path_or_link, "manuals/café.md");
    assert_eq!(hits[0].authored_at_ms, Some(1_700_000_000_000));
    assert_eq!(matches(&db, "wrench", "glossary"), 1);

    let status = query_status(&db, SearchScope::Fleet).unwrap();
    let cursor = &status.hosts[HOST].sources[0];
    assert_eq!(cursor.source_kind, "kb");
    assert_eq!(cursor.state, "ready");
    assert_eq!(cursor.lag_secs, Some(0));
    assert_eq!(cursor.received_cursor, cursor.indexed_cursor);
    assert_eq!(cursor.indexed_cursor.as_ref().unwrap().len(), 64);
    assert!(index_kb_dir(&mut db, HOST, Some(root)).unwrap().skipped);
    assert_eq!(query_status(&db, SearchScope::Fleet).unwrap(), status);

    set_modified(&root.join("manuals/café.md"), 1_700_000_001);
    assert!(!index_kb_dir(&mut db, HOST, Some(root)).unwrap().skipped);
    assert_ne!(
        query_status(&db, SearchScope::Fleet).unwrap().hosts[HOST].sources[0].indexed_cursor,
        cursor.indexed_cursor
    );
}

#[test]
fn malformed_backtick_fence_info_does_not_hide_glossary_aliases() {
    let mut db = database();
    let root = tempfile::tempdir().unwrap();
    write(
        root.path(),
        "glossary.md",
        "## Press\n```foo`\nAliases: shop press\n## Gauge\n```inline```\nAliases: dial gauge",
    );

    index_kb_dir(&mut db, HOST, Some(root.path())).unwrap();
    assert_eq!(
        aliases(&db),
        [
            ("dial gauge".to_owned(), "Gauge".to_owned()),
            ("shop press".to_owned(), "Press".to_owned()),
        ]
    );
}

#[test]
fn reconciles_edits_deletions_and_stale_aliases() {
    let mut db = database();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "guide.md", "hydraulic press outdated");
    write(root, "old.md", "obsolete fragment");
    write(
        root,
        "glossary.md",
        "## Hydraulic Press\nAliases: short name\n## Gauge\nAliases: dial",
    );
    index_kb_dir(&mut db, HOST, Some(root)).unwrap();
    let rowid = |db: &Connection| -> i64 {
        db.query_row(
            "SELECT id FROM documents WHERE path_or_link='guide.md'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    let original_id = rowid(&db);
    assert_eq!(matches(&db, "short name", "kb"), 1);

    write(root, "guide.md", "hydraulic press revised");
    fs::remove_file(root.join("old.md")).unwrap();
    write(root, "glossary.md", "## Hydraulic Press\nAliases: new name");
    let report = index_kb_dir(&mut db, HOST, Some(root)).unwrap();
    assert_eq!(report.deleted, 2);
    assert_eq!(rowid(&db), original_id);
    assert_eq!(count(&db, "SELECT count(*) FROM documents"), 2);
    assert_eq!(count(&db, "SELECT count(*) FROM documents_fleet_fts"), 2);
    for term in ["obsolete", "outdated", "gauge", "dial"] {
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM documents_fleet_fts WHERE documents_fleet_fts MATCH ?1",
                [term],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "stale FTS term {term}");
    }
    assert_eq!(matches(&db, "revised", "kb"), 1);
    assert_eq!(matches(&db, "short name", "kb"), 0);
    assert_eq!(matches(&db, "new name", "kb"), 1);
    assert_eq!(
        aliases(&db),
        [("new name".to_owned(), "Hydraulic Press".to_owned())]
    );

    fs::remove_file(root.join("glossary.md")).unwrap();
    index_kb_dir(&mut db, HOST, Some(root)).unwrap();
    assert!(aliases(&db).is_empty());
    assert_eq!(matches(&db, "new name", "kb"), 0);
}

#[test]
fn redacts_markdown_and_alias_metadata_without_stripping_path_blobs() {
    let mut db = database();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let token = format!("{}{}", "ghp_", "Z".repeat(24));
    let blob = "Q".repeat(128);
    let mask = "*".repeat(token.len());
    let relative = format!("{blob}.{token}.md");
    write(root, &relative, &format!("fixture {token} {blob}"));
    write(
        root,
        "glossary.md",
        &format!("## Heading {token}\n**Aliases:** term {token}"),
    );

    index_kb_dir(&mut db, HOST, Some(root)).unwrap();
    let (path, body, fts): (String, String, String) = db
        .query_row(
            "SELECT path_or_link, d.text, f.text FROM documents d JOIN documents_fleet_fts f
             ON d.id=f.rowid WHERE kind='kb'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(path, format!("{blob}.{mask}.md"));
    assert_eq!(body, format!("fixture {mask} [blob]"));
    assert_eq!(fts, body);
    assert_eq!(
        aliases(&db),
        [(format!("term {mask}"), format!("Heading {mask}"))]
    );
    let glossary: String = db
        .query_row(
            "SELECT text FROM documents WHERE kind='glossary'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!glossary.contains(&token));
}

#[test]
fn rolls_back_documents_fts_and_aliases_if_cursor_refresh_fails() {
    let mut db = database();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "guide.md", "hydraulic press");
    write(
        root,
        "glossary.md",
        "## Hydraulic Press\nAliases: original name",
    );
    index_kb_dir(&mut db, HOST, Some(root)).unwrap();
    let original = query_status(&db, SearchScope::Fleet).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_cursor BEFORE UPDATE ON source_cursors
         BEGIN SELECT RAISE(ABORT, 'fixture rejection'); END;",
    )
    .unwrap();

    fs::remove_file(root.join("guide.md")).unwrap();
    write(root, "glossary.md", "## Gauge\nAliases: replacement name");
    assert!(index_kb_dir(&mut db, HOST, Some(root)).is_err());
    assert_eq!(query_status(&db, SearchScope::Fleet).unwrap(), original);
    assert_eq!(matches(&db, "original name", "kb"), 1);
    assert_eq!(matches(&db, "replacement name", "glossary"), 0);
    assert_eq!(count(&db, "SELECT count(*) FROM documents"), 2);
    assert_eq!(count(&db, "SELECT count(*) FROM documents_fleet_fts"), 2);
    assert_eq!(
        aliases(&db),
        [("original name".to_owned(), "Hydraulic Press".to_owned())]
    );
}

#[cfg(unix)]
#[test]
fn skips_linked_files_and_directories() {
    use std::os::unix::fs::symlink;

    let mut db = database();
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(outside.path(), "outside.md", "external content");
    symlink(outside.path(), root.path().join("linked-dir")).unwrap();
    symlink(
        outside.path().join("outside.md"),
        root.path().join("linked.md"),
    )
    .unwrap();
    let report = index_kb_dir(&mut db, HOST, Some(root.path())).unwrap();
    assert_eq!(report.indexed, 0);
    assert_eq!(matches(&db, "external", "kb"), 0);
}
