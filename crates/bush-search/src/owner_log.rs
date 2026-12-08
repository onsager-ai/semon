//! Opt-in, read-only indexing of the receiver's private owner log.

use std::{
    fs,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::{
    Result,
    schema::{self, Corpus, Cursor},
    source::{epoch_ms, identity},
    text::{redact_metadata, sanitize_body},
};

const SOURCE_ID: &str = "owner_log";
const SOURCE_HOST: &str = "owner_log";

#[derive(Debug)]
struct OwnerLogNotReconciled;

impl std::fmt::Display for OwnerLogNotReconciled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("owner-log source has not been reconciled")
    }
}

impl std::error::Error for OwnerLogNotReconciled {}

/// Verifies that the indexed owner-log snapshot still matches its live source.
pub struct OwnerLogFreshness {
    path: PathBuf,
    identity: Option<FileIdentity>,
    connection: Option<Connection>,
    verified_data_version: Option<i64>,
    verified_cursor: Option<String>,
}

impl OwnerLogFreshness {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            path: db_path,
            identity: None,
            connection: None,
            verified_data_version: None,
            verified_cursor: None,
        }
    }

    fn clear(&mut self) {
        self.identity = None;
        self.connection = None;
        self.verified_data_version = None;
        self.verified_cursor = None;
    }

    pub fn ensure_reconciled(&mut self, index_db: &Connection) -> Result<()> {
        let result = self.ensure_inner(index_db);
        if let Err(error) = &result {
            if error.downcast_ref::<OwnerLogNotReconciled>().is_some() {
                self.verified_data_version = None;
                self.verified_cursor = None;
            } else {
                self.clear();
            }
        }
        result
    }

    fn ensure_inner(&mut self, index_db: &Connection) -> Result<()> {
        let cursor_value: Option<String> = index_db.query_row(
            "SELECT indexed_cursor FROM source_cursors WHERE source_id='owner_log' AND scope='owner_log' AND state='ready'",
            [], |row| row.get(0),
        ).optional()?.flatten();
        let Some(cursor_value) = cursor_value else {
            return Err(std::io::Error::other("owner-log cursor is not ready").into());
        };
        let not_ready: i64 = index_db.query_row("SELECT EXISTS(SELECT 1 FROM source_cursors WHERE scope='owner_log' AND state!='ready')", [], |row| row.get(0))?;
        if not_ready != 0 {
            return Err(std::io::Error::other("owner-log cursor is not ready").into());
        }
        let generation = cursor_field(&cursor_value, "generation")?;
        let fingerprint = cursor_field(&cursor_value, "fingerprint")?;
        let redactor = cursor_field(&cursor_value, "redactor_version")?;
        if redactor.parse::<u32>().ok() != Some(semon_sessions::redact::VERSION) {
            return Err(std::io::Error::other("owner-log redactor version changed").into());
        }
        let identity = FileIdentity::at(&self.path)?;
        if identity.generation() != generation {
            return Err(std::io::Error::other("owner-log source generation changed").into());
        }
        let same_source = self.identity.as_ref() == Some(&identity) && self.connection.is_some();
        if !same_source {
            self.clear();
            let connection = open_freshness_source(&self.path)?;
            if identity != FileIdentity::at(&self.path)? {
                return Err(
                    std::io::Error::other("owner-log database changed while opening").into(),
                );
            }
            verify_source(&connection)?;
            self.identity = Some(identity);
            self.connection = Some(connection);
        }
        let connection = self.connection.as_ref().expect("connection opened");
        let data_version: i64 =
            connection.pragma_query_value(None, "data_version", |row| row.get(0))?;
        if same_source
            && self.verified_data_version == Some(data_version)
            && self.verified_cursor.as_deref() == Some(cursor_value.as_str())
        {
            return Ok(());
        }
        let live = source_fingerprint(connection)?;
        if live != fingerprint {
            return Err(OwnerLogNotReconciled.into());
        }
        self.verified_data_version = Some(data_version);
        self.verified_cursor = Some(cursor_value);
        Ok(())
    }
}

fn cursor_field<'a>(cursor: &'a str, key: &str) -> Result<&'a str> {
    cursor
        .split(';')
        .find_map(|part| {
            part.strip_prefix(key)
                .and_then(|value| value.strip_prefix('='))
        })
        .filter(|value| !value.is_empty())
        .ok_or_else(|| std::io::Error::other("owner-log cursor is incomplete").into())
}

#[derive(Debug, Clone, Default)]
pub struct OwnerLogOptions {
    /// The receiver's `owner-log.sqlite3`. `None` disables owner-log access.
    pub db_path: Option<PathBuf>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct OwnerLogReport {
    pub indexed: usize,
    pub deleted: usize,
    pub unavailable: bool,
    pub unchanged: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    canonical: PathBuf,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    modified: Option<SystemTime>,
}

impl FileIdentity {
    fn at(path: &Path) -> std::io::Result<Self> {
        let path = local_source_path(path);
        safe_existing_components(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(std::io::Error::other(
                "owner-log database is not a regular file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                canonical: fs::canonicalize(&path)?,
                len: metadata.len(),
                modified: metadata.modified().ok(),
            })
        }
    }

    fn generation(&self) -> String {
        #[cfg(unix)]
        {
            format!("{}:{}", self.dev, self.ino)
        }
        #[cfg(not(unix))]
        {
            identity(&[
                "owner_log",
                &self.canonical.to_string_lossy(),
                &self.len.to_string(),
                &format!("{:?}", self.modified),
            ])
        }
    }
}

/// Keeps the source connection open so SQLite's `data_version` compares
/// commits made by other connections between indexing passes.
#[derive(Default)]
pub struct OwnerLogReader {
    path: Option<PathBuf>,
    identity: Option<FileIdentity>,
    connection: Option<Connection>,
    data_version: Option<i64>,
}

impl OwnerLogReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn index(
        &mut self,
        destination: &mut Connection,
        options: &OwnerLogOptions,
    ) -> Result<OwnerLogReport> {
        let Some(path) = options.db_path.as_deref() else {
            self.clear();
            return Ok(OwnerLogReport::default());
        };

        let mut destination_write = false;
        let result = self.reconcile_if_changed(destination, path, &mut destination_write);
        match result {
            Ok(report) => Ok(report),
            Err(error) if destination_write => Err(error),
            Err(_) => {
                self.clear();
                mark_unavailable(destination)?;
                Ok(OwnerLogReport {
                    unavailable: true,
                    ..Default::default()
                })
            }
        }
    }

    fn clear(&mut self) {
        self.path = None;
        self.identity = None;
        self.connection = None;
        self.data_version = None;
    }

    fn reconcile_if_changed(
        &mut self,
        destination: &mut Connection,
        path: &Path,
        destination_write: &mut bool,
    ) -> Result<OwnerLogReport> {
        let identity = FileIdentity::at(path)?;
        let same_source = self.path.as_deref() == Some(path)
            && self.identity.as_ref() == Some(&identity)
            && self.connection.is_some();
        if !same_source {
            self.clear();
            let connection = open_source(path)?;
            let after_open = FileIdentity::at(path)?;
            if identity != after_open {
                return Err(
                    std::io::Error::other("owner-log database changed while opening").into(),
                );
            }
            verify_source(&connection)?;
            self.path = Some(path.to_owned());
            self.identity = Some(identity);
            self.connection = Some(connection);
            self.data_version = None;
        }

        let source = self.connection.as_mut().expect("opened above");
        let data_version: i64 =
            source.pragma_query_value(None, "data_version", |row| row.get(0))?;
        if same_source && self.data_version == Some(data_version) {
            return Ok(OwnerLogReport {
                unchanged: true,
                ..Default::default()
            });
        }

        let (rows, fingerprint) = {
            let tx = source.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let rows = read_rows(&tx)?;
            let fingerprint = source_fingerprint(&tx)?;
            tx.commit()?;
            (rows, fingerprint)
        };
        let max_rowid = rows.iter().map(|row| row.rowid).max().unwrap_or(0);
        let admitted = rows;
        let cursor_value = format!(
            "generation={};fingerprint={fingerprint};data_version={data_version};max_rowid={max_rowid};count={};redactor_version={}",
            self.identity
                .as_ref()
                .expect("source identity")
                .generation(),
            admitted.len(),
            semon_sessions::redact::VERSION
        );
        let now = epoch_ms(SystemTime::now());

        *destination_write = true;
        let tx = destination.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cursor = Cursor {
            source_id: SOURCE_ID,
            host: SOURCE_HOST,
            source_kind: "owner_log",
            corpus: Corpus::OwnerLog,
            received_cursor: Some(&cursor_value),
            received_at_ms: now,
            indexed_cursor: Some(&cursor_value),
            indexed_at_ms: now,
            state: "ready",
        };
        let mut keys = std::collections::BTreeSet::new();
        for row in &admitted {
            let key = owner_key(&row.entry_id);
            keys.insert(key.clone());
            let row_cursor = Cursor {
                source_id: cursor.source_id,
                host: &row.source_host,
                source_kind: cursor.source_kind,
                corpus: cursor.corpus,
                received_cursor: cursor.received_cursor,
                received_at_ms: cursor.received_at_ms,
                indexed_cursor: cursor.indexed_cursor,
                indexed_at_ms: cursor.indexed_at_ms,
                state: cursor.state,
            };
            upsert_owner(&tx, &row_cursor, &key, row)?;
        }
        let existing = {
            let mut statement = tx.prepare(
                "SELECT source_key FROM documents WHERE source_id=?1 AND scope='owner_log' AND kind='owner_log'",
            )?;
            statement
                .query_map([SOURCE_ID], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut deleted = 0;
        for key in existing {
            if !keys.contains(&key) {
                delete_owner(&tx, &key)?;
                deleted += 1;
            }
        }
        schema::write_cursor(&tx, &cursor)?;
        tx.commit()?;
        // Save the version sampled before the source read. A commit during the
        // pass therefore forces another reconciliation on the next pass.
        self.data_version = Some(data_version);
        Ok(OwnerLogReport {
            indexed: admitted.len(),
            deleted,
            ..Default::default()
        })
    }
}

fn owner_key(entry_id: &str) -> String {
    identity(&["owner_log", entry_id])
}

fn upsert_owner(
    tx: &rusqlite::Transaction<'_>,
    cursor: &Cursor<'_>,
    key: &str,
    row: &OwnerLogRow,
) -> rusqlite::Result<()> {
    if let Some(id) = tx
        .query_row(
            "SELECT id FROM documents WHERE source_key=?1 AND scope='owner_log' AND source_id=?2",
            params![key, SOURCE_ID],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        tx.execute("DELETE FROM documents_owner_log_fts WHERE rowid=?1", [id])?;
    }
    let text = sanitize_body(&row.text);
    let id: i64 = tx.query_row(
        "INSERT INTO documents
         (source_key, source_id, kind, scope, host, thread, repo, path_or_link, authored_at_ms, text)
         VALUES (?1, ?2, 'owner_log', 'owner_log', ?3, ?4, NULL, ?5, ?6, ?7)
         ON CONFLICT(source_key) DO UPDATE SET source_id=excluded.source_id,
           kind=excluded.kind, scope=excluded.scope, host=excluded.host,
           thread=excluded.thread, repo=NULL, path_or_link=excluded.path_or_link,
           authored_at_ms=excluded.authored_at_ms, text=excluded.text
         WHERE documents.source_id=?2 AND documents.scope='owner_log'
         RETURNING id",
        params![
            key,
            SOURCE_ID,
            redact_metadata(cursor.host),
            redact_metadata(&row.thread_id),
            redact_metadata(&row.link),
            row.authored_at_ms,
            text
        ],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO documents_owner_log_fts (rowid, text) VALUES (?1, ?2)",
        params![id, text],
    )?;
    Ok(())
}

fn delete_owner(tx: &rusqlite::Transaction<'_>, key: &str) -> rusqlite::Result<()> {
    let id: Option<i64> = tx
        .query_row(
            "SELECT id FROM documents WHERE source_key=?1 AND source_id=?2 AND scope='owner_log'",
            params![key, SOURCE_ID],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = id {
        tx.execute("DELETE FROM documents_owner_log_fts WHERE rowid=?1", [id])?;
        tx.execute(
            "DELETE FROM documents WHERE id=?1 AND source_id=?2 AND scope='owner_log'",
            params![id, SOURCE_ID],
        )?;
    }
    Ok(())
}

/// One-shot indexing helper. Daemon callers should retain an `OwnerLogReader`.
pub fn index_owner_log(
    destination: &mut Connection,
    options: &OwnerLogOptions,
) -> Result<OwnerLogReport> {
    OwnerLogReader::new().index(destination, options)
}

struct OwnerLogRow {
    rowid: i64,
    entry_id: String,
    source_host: String,
    thread_id: String,
    link: String,
    authored_at_ms: i64,
    text: String,
}

fn open_source(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(std::time::Duration::from_millis(2000))?;
    connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    Ok(connection)
}

fn open_freshness_source(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(std::time::Duration::from_millis(5000))?;
    connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    Ok(connection)
}

fn source_fingerprint(connection: &Connection) -> rusqlite::Result<String> {
    let mut statement = connection.prepare("SELECT rowid, entry_id, source_host, thread_id, link, authored_at_ms, is_private, text FROM owner_log_entries ORDER BY rowid ASC")?;
    let mut rows = statement.query([])?;
    let mut hash = Sha256::new();
    while let Some(row) = rows.next()? {
        let values = [
            row.get::<_, i64>(0)?.to_string(),
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?.to_string(),
            row.get::<_, i64>(6)?.to_string(),
            row.get::<_, String>(7)?,
        ];
        for value in values {
            let bytes = value.as_bytes();
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
    }
    Ok(hex::encode(hash.finalize()))
}

fn verify_source(connection: &Connection) -> rusqlite::Result<()> {
    connection.query_row(
        "SELECT rowid, entry_id, source_host, thread_id, kind, link, authored_at_ms, text, is_private
         FROM owner_log_entries LIMIT 0",
        [],
        |_| Ok(()),
    ).optional()?;
    Ok(())
}

fn local_source_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        for (alias, canonical) in [("/tmp", "/private/tmp"), ("/var", "/private/var")] {
            if let Ok(tail) = path.strip_prefix(alias) {
                return Path::new(canonical).join(tail);
            }
        }
    }
    path.to_owned()
}

fn safe_existing_components(path: &Path) -> std::io::Result<()> {
    let mut current = PathBuf::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        match component {
            Component::RootDir | Component::Prefix(_) => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => {
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(std::io::Error::other("symlink in owner-log path"));
                    }
                    Ok(metadata) if !metadata.is_dir() && components.peek().is_some() => {
                        return Err(std::io::Error::other("non-directory in owner-log path"));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
            Component::ParentDir => {
                return Err(std::io::Error::other("parent component in owner-log path"));
            }
        }
    }
    Ok(())
}

fn read_rows(connection: &Connection) -> rusqlite::Result<Vec<OwnerLogRow>> {
    let mut statement = connection.prepare(
        "SELECT rowid, entry_id, source_host, thread_id, kind, link, authored_at_ms, text
         FROM owner_log_entries WHERE is_private=0 ORDER BY rowid ASC",
    )?;
    statement
        .query_map([], |row| {
            let _: String = row.get(4)?;
            Ok(OwnerLogRow {
                rowid: row.get(0)?,
                entry_id: row.get(1)?,
                source_host: row.get(2)?,
                thread_id: row.get(3)?,
                link: row.get(5)?,
                authored_at_ms: row.get(6)?,
                text: row.get(7)?,
            })
        })?
        .collect()
}

fn mark_unavailable(destination: &Connection) -> rusqlite::Result<()> {
    destination.execute(
        "INSERT INTO source_cursors
         (source_id, host, source_kind, scope, received_cursor, received_at_ms,
          indexed_cursor, indexed_at_ms, state)
         VALUES (?1, ?2, 'owner_log', 'owner_log', NULL, NULL, NULL, NULL, 'unavailable')
         ON CONFLICT(source_id, scope) DO UPDATE SET
           host=excluded.host, source_kind=excluded.source_kind,
           state='unavailable', received_cursor=NULL, received_at_ms=NULL
         WHERE source_cursors.state!='unavailable'
            OR source_cursors.received_cursor IS NOT NULL
            OR source_cursors.received_at_ms IS NOT NULL",
        params![SOURCE_ID, SOURCE_HOST],
    )?;
    Ok(())
}
