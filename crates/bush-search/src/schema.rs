use std::{fs, io, path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};

use crate::{
    Result,
    text::{redact_metadata, sanitize_body},
};

pub const SCHEMA_VERSION: i64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Corpus {
    Fleet,
    OwnerLog,
}

impl Corpus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Fleet => "fleet",
            Self::OwnerLog => "owner_log",
        }
    }

    pub(crate) const fn fts(self) -> &'static str {
        match self {
            Self::Fleet => "documents_fleet_fts",
            Self::OwnerLog => "documents_owner_log_fts",
        }
    }

    pub(crate) fn fts_for_kind(self, kind: &str) -> &'static str {
        match (self, kind) {
            (Self::Fleet, "memory") => "documents_fleet_memory_fts",
            _ => self.fts(),
        }
    }
}

pub struct Document<'a> {
    pub source_key: &'a str,
    pub kind: &'a str,
    pub thread: Option<&'a str>,
    pub repo: Option<&'a str>,
    pub path_or_link: &'a str,
    pub authored_at_ms: Option<i64>,
    pub text: &'a str,
}

pub struct Cursor<'a> {
    pub source_id: &'a str,
    pub host: &'a str,
    pub source_kind: &'a str,
    pub corpus: Corpus,
    pub received_cursor: Option<&'a str>,
    pub received_at_ms: Option<i64>,
    pub indexed_cursor: Option<&'a str>,
    pub indexed_at_ms: Option<i64>,
    pub state: &'a str,
}

/// Open the derived database for indexing. Use a dedicated index directory.
pub fn open(path: &Path) -> Result<Connection> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        private_directory(parent)?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "use a dedicated index directory",
        )
        .into());
    }

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    private_file(path)?;
    harden_sidecars(path)?;

    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    configure(&conn)?;
    let journal: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    if !journal.eq_ignore_ascii_case("wal") {
        return Err(io::Error::other("search database requires WAL mode").into());
    }
    initialize(&mut conn)?;
    harden_sidecars(path)?;
    Ok(conn)
}

pub fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    configure(&conn)?;
    verify_schema(conn.pragma_query_value(None, "user_version", |row| row.get(0))?)?;
    Ok(conn)
}

fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_millis(5000))?;
    conn.pragma_update(None, "foreign_keys", "ON")
}

pub fn initialize(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == 0 {
        tx.execute_batch(include_str!("schema.sql"))?;
        // Ingestion progress is distinct from the fully applied watermark
        // exposed by source_cursors during a multi-batch replay.
        tx.execute_batch(&format!(
            "CREATE TABLE transcript_progress (
                source_id TEXT PRIMARY KEY,
                origin TEXT NOT NULL,
                carrier TEXT NOT NULL,
                position TEXT NOT NULL
            ) STRICT;
            CREATE INDEX transcript_carrier ON transcript_progress(carrier);
            PRAGMA user_version = {SCHEMA_VERSION};"
        ))?;
    } else {
        verify_schema(version)?;
    }
    tx.commit()?;
    Ok(())
}

fn verify_schema(version: i64) -> io::Result<()> {
    if version == SCHEMA_VERSION {
        Ok(())
    } else {
        Err(io::Error::other(
            "unsupported search database schema; rebuild the derived index",
        ))
    }
}

fn private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::other(
            "search index directory must be a real directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The directory is dedicated to the index. Refuse shared directories.
        if metadata.permissions().mode() & 0o777 != 0o700 {
            return Err(io::Error::other(
                "search index directory must have mode 0700",
            ));
        }
    }
    Ok(())
}

fn private_file(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other(
            "search database and sidecars must be regular files",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.nlink() != 1 {
            return Err(io::Error::other(
                "search database and sidecars must not have hard links",
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn harden_sidecars(path: &Path) -> io::Result<()> {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match private_file(Path::new(&sidecar)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn apply_batch(
    conn: &mut Connection,
    cursor: &Cursor<'_>,
    upserts: &[Document<'_>],
    deletes: &[&str],
) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for key in deletes {
        delete(&tx, key)?;
    }
    for doc in upserts {
        upsert(&tx, cursor, doc)?;
    }
    write_cursor(&tx, cursor)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn delete_source(
    tx: &Transaction<'_>,
    id: &str,
    corpus: Corpus,
) -> rusqlite::Result<()> {
    let exclude_fleet_memory = if corpus == Corpus::Fleet {
        " AND kind!='memory'"
    } else {
        ""
    };
    tx.execute(
        &format!(
            "DELETE FROM {} WHERE rowid IN (
            SELECT id FROM documents WHERE source_id=?1 AND scope=?2{exclude_fleet_memory}
        )",
            corpus.fts()
        ),
        params![id, corpus.as_str()],
    )?;
    if corpus == Corpus::Fleet {
        tx.execute(
            "DELETE FROM documents_fleet_memory_fts WHERE rowid IN (
             SELECT id FROM documents WHERE source_id=?1 AND scope=?2 AND kind='memory'
            )",
            params![id, corpus.as_str()],
        )?;
    }
    tx.execute(
        "DELETE FROM documents WHERE source_id=?1 AND scope=?2",
        params![id, corpus.as_str()],
    )?;
    Ok(())
}

fn remove_old_fts(tx: &Transaction<'_>, key: &str) -> rusqlite::Result<()> {
    let old: Option<(i64, String, String)> = tx
        .query_row(
            "SELECT id, scope, kind FROM documents WHERE source_key=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((id, scope, kind)) = old {
        let corpus = if scope == "fleet" {
            Corpus::Fleet
        } else {
            Corpus::OwnerLog
        };
        tx.execute(
            &format!("DELETE FROM {} WHERE rowid=?1", corpus.fts_for_kind(&kind)),
            [id],
        )?;
    }
    Ok(())
}

pub(crate) fn delete(tx: &Transaction<'_>, key: &str) -> rusqlite::Result<()> {
    let key = redact_metadata(key);
    remove_old_fts(tx, &key)?;
    tx.execute("DELETE FROM documents WHERE source_key=?1", [&key])?;
    Ok(())
}

pub(crate) fn upsert(
    tx: &Transaction<'_>,
    cursor: &Cursor<'_>,
    doc: &Document<'_>,
) -> rusqlite::Result<()> {
    let text = sanitize_body(doc.text);
    let key = redact_metadata(doc.source_key);
    remove_old_fts(tx, &key)?;
    let id: i64 = tx.query_row(
        "INSERT INTO documents
         (source_key, source_id, kind, scope, host, thread, repo, path_or_link, authored_at_ms, text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(source_key) DO UPDATE SET source_id=excluded.source_id, kind=excluded.kind,
           scope=excluded.scope, host=excluded.host, thread=excluded.thread, repo=excluded.repo,
           path_or_link=excluded.path_or_link, authored_at_ms=excluded.authored_at_ms, text=excluded.text
         RETURNING id",
        params![
            key,
            redact_metadata(cursor.source_id),
            doc.kind,
            cursor.corpus.as_str(),
            redact_metadata(cursor.host),
            doc.thread.map(redact_metadata),
            doc.repo.map(redact_metadata),
            redact_metadata(doc.path_or_link),
            doc.authored_at_ms,
            text
        ],
        |row| row.get(0),
    )?;
    tx.execute(
        &format!(
            "INSERT INTO {} (rowid, text) VALUES (?1, ?2)",
            cursor.corpus.fts_for_kind(doc.kind)
        ),
        params![id, text],
    )?;
    if cursor.corpus == Corpus::Fleet && doc.kind == "memory" {
        tx.execute("DELETE FROM documents_fleet_fts WHERE rowid=?1", [id])?;
    }
    Ok(())
}

pub(crate) fn write_cursor(tx: &Transaction<'_>, cursor: &Cursor<'_>) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO source_cursors VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(source_id, scope) DO UPDATE SET host=excluded.host,
           source_kind=excluded.source_kind, received_cursor=excluded.received_cursor,
           received_at_ms=excluded.received_at_ms, indexed_cursor=excluded.indexed_cursor,
           indexed_at_ms=excluded.indexed_at_ms, state=excluded.state",
        params![
            redact_metadata(cursor.source_id),
            redact_metadata(cursor.host),
            cursor.source_kind,
            cursor.corpus.as_str(),
            cursor.received_cursor.map(redact_metadata),
            cursor.received_at_ms,
            cursor.indexed_cursor.map(redact_metadata),
            cursor.indexed_at_ms,
            cursor.state
        ],
    )?;
    Ok(())
}
