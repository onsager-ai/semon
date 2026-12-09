//! Opt-in, read-only indexing of the receiver's private owner log.

use std::{
    fs,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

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
    instance_id: Option<String>,
    verified_data_version: Option<i64>,
    verified_cursor: Option<String>,
}

impl OwnerLogFreshness {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            path: db_path,
            identity: None,
            connection: None,
            instance_id: None,
            verified_data_version: None,
            verified_cursor: None,
        }
    }

    fn clear(&mut self) {
        self.identity = None;
        self.connection = None;
        self.instance_id = None;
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
        if cursor_field(&cursor_value, "mode")? != "ready" {
            return Err(OwnerLogNotReconciled.into());
        }
        let cursor_rev = cursor_field(&cursor_value, "rev")?
            .parse::<i64>()
            .map_err(|_| std::io::Error::other("invalid owner-log revision"))?;
        let cursor_seq = cursor_field(&cursor_value, "seq")?
            .parse::<i64>()
            .map_err(|_| std::io::Error::other("invalid owner-log sequence"))?;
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
            self.instance_id = Some(source_state(&connection)?.2);
            self.identity = Some(identity);
            self.connection = Some(connection);
        }
        if same_source {
            let path_connection = open_freshness_source(&self.path)?;
            verify_source(&path_connection)?;
            let path_state = source_state(&path_connection)?;
            if path_state.2 != self.instance_id.as_deref().unwrap_or("") {
                self.connection = Some(path_connection);
                self.instance_id = Some(path_state.2);
                self.verified_data_version = None;
                self.verified_cursor = None;
            }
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
        let (live_rev, live_seq, instance_id) = source_state(connection)?;
        if cursor_field(&cursor_value, "instance")? != instance_id
            || (live_rev, live_seq) != (cursor_rev, cursor_seq)
        {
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

#[derive(Debug, Clone)]
pub struct OwnerLogOptions {
    /// The receiver's `owner-log.sqlite3`. `None` disables owner-log access.
    pub db_path: Option<PathBuf>,
    pub batch_max_rows: usize,
    pub batch_max_bytes: usize,
}

impl Default for OwnerLogOptions {
    fn default() -> Self {
        Self {
            db_path: None,
            batch_max_rows: 500,
            batch_max_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct OwnerLogReport {
    pub indexed: usize,
    pub deleted: usize,
    pub unavailable: bool,
    pub unchanged: bool,
    pub more_work: bool,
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

/// Keeps the source connection open for O(1) revision checks and bounded
/// reconciliation between indexing passes.
#[derive(Default)]
pub struct OwnerLogReader {
    path: Option<PathBuf>,
    identity: Option<FileIdentity>,
    connection: Option<Connection>,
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
        let result = self.reconcile_if_changed(destination, path, &mut destination_write, options);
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
    }

    fn reconcile_if_changed(
        &mut self,
        destination: &mut Connection,
        path: &Path,
        destination_write: &mut bool,
        options: &OwnerLogOptions,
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
        }

        if same_source {
            let current_instance =
                source_state(self.connection.as_ref().expect("source connection opened"))?.2;
            let path_source = open_source(path)?;
            verify_source(&path_source)?;
            if source_state(&path_source)?.2 != current_instance {
                self.connection = Some(path_source);
            }
        }

        let source = self.connection.as_mut().expect("opened above");
        let generation = self
            .identity
            .as_ref()
            .expect("source identity")
            .generation();
        let redactor = semon_sessions::redact::VERSION;
        let stored: Option<(String, Option<String>)> = destination.query_row(
            "SELECT state,indexed_cursor FROM source_cursors WHERE source_id='owner_log' AND scope='owner_log'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        let tx_source = source.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let (live_rev, max_seq, instance_id) = source_state(&tx_source)?;
        let fields = stored
            .as_ref()
            .and_then(|(_, c)| c.as_deref())
            .and_then(parse_cursor);
        let mut report = OwnerLogReport::default();
        let mut incremental = false;
        let mut stored_seq = 0;
        if let (Some((state, _)), Some(f)) = (&stored, fields)
            && f.get("generation").map(String::as_str) == Some(generation.as_str())
            && f.get("instance").map(String::as_str) == Some(instance_id.as_str())
            && f.get("redactor_version")
                .and_then(|v| v.parse::<u32>().ok())
                == Some(redactor)
            && let (Some(mode), Some(seq), Some(rev)) = (
                f.get("mode"),
                f.get("seq").and_then(|v| v.parse::<i64>().ok()),
                f.get("rev").and_then(|v| v.parse::<i64>().ok()),
            )
            && (*mode == "ready" || *mode == "inc")
            && seq <= max_seq
            && live_rev == rev
        {
            incremental = true;
            stored_seq = seq;
            if *state == "ready" && *mode == "ready" && seq == max_seq && rev == live_rev {
                tx_source.commit()?;
                return Ok(OwnerLogReport {
                    unchanged: true,
                    ..Default::default()
                });
            }
        }
        let max_rows = options.batch_max_rows.max(1);
        let max_bytes = options.batch_max_bytes.max(1);
        let query_limit = i64::try_from(max_rows.saturating_add(1)).unwrap_or(i64::MAX);
        let mut actions: Vec<(String, Option<OwnerLogRow>)> = Vec::new();
        let mut clear_existing = false;
        let (mut cursor, mut caught_up);
        if incremental {
            let rows: Vec<(i64, String)> = {
                let mut st=tx_source.prepare("SELECT seq,entry_id FROM owner_log_changelog WHERE seq>?1 AND seq<=?2 ORDER BY seq ASC LIMIT ?3")?;
                st.query_map(params![stored_seq, max_seq, query_limit], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?
            };
            let mut last = stored_seq;
            let mut bytes = 0usize;
            let mut seen = std::collections::BTreeSet::new();
            for (consumed, (seq, id)) in rows.into_iter().enumerate() {
                let row = read_entry(&tx_source, &id)?;
                let size = row.as_ref().map_or(0, |r| r.text.len());
                if consumed > 0 && (consumed >= max_rows || bytes.saturating_add(size) > max_bytes)
                {
                    break;
                }
                last = seq;
                bytes = bytes.saturating_add(size);
                if seen.insert(id.clone()) {
                    actions.push((id, row));
                }
            }
            caught_up = last == max_seq;
            let mode = if caught_up { "ready" } else { "inc" };
            let seq = if caught_up { max_seq } else { last };
            cursor = format!(
                "generation={generation};instance={instance_id};mode={mode};rev={live_rev};seq={seq};redactor_version={redactor}"
            );
        } else {
            let resume = stored
                .as_ref()
                .and_then(|(_, c)| c.as_deref())
                .and_then(parse_cursor)
                .filter(|f| {
                    matches!(
                        f.get("mode").map(String::as_str),
                        Some("backfill" | "clearing")
                    ) && f.get("generation").map(String::as_str) == Some(generation.as_str())
                        && f.get("instance").map(String::as_str) == Some(instance_id.as_str())
                        && f.get("redactor_version")
                            .and_then(|v| v.parse::<u32>().ok())
                            == Some(redactor)
                        && (f.get("mode").map(String::as_str) == Some("clearing")
                            || (f.get("mode").map(String::as_str) == Some("backfill")
                                && f.get("start_rev").and_then(|v| v.parse::<i64>().ok())
                                    == Some(live_rev)))
                });
            let after = resume
                .as_ref()
                .and_then(|f| f.get("after"))
                .and_then(|v| hex::decode(v).ok())
                .and_then(|v| String::from_utf8(v).ok());
            let start_seq = resume
                .as_ref()
                .and_then(|f| f.get("start_seq"))
                .and_then(|v| v.parse().ok())
                .unwrap_or(max_seq);
            let start_rev = resume
                .as_ref()
                .and_then(|f| f.get("start_rev"))
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(live_rev);
            let was_clearing = resume
                .as_ref()
                .is_some_and(|f| f.get("mode").map(String::as_str) == Some("clearing"));
            let has_existing_owner_docs: bool = destination.query_row(
                "SELECT EXISTS(SELECT 1 FROM documents WHERE source_id=?1 AND scope='owner_log' AND kind='owner_log')",
                [SOURCE_ID],
                |r| r.get(0),
            )?;
            clear_existing = was_clearing || (resume.is_none() && has_existing_owner_docs);
            if clear_existing {
                caught_up = false;
                cursor = format!(
                    "generation={generation};instance={instance_id};mode=clearing;start_seq={max_seq};start_rev={live_rev};redactor_version={redactor}"
                );
            } else {
                let mut bytes = 0usize;
                let mut batch = Vec::new();
                let mut stopped = false;
                let query = if after.is_some() {
                    "SELECT entry_id,source_host,thread_id,link,authored_at_ms,text FROM owner_log_entries WHERE is_private=0 AND entry_id>?1 ORDER BY entry_id ASC"
                } else {
                    "SELECT entry_id,source_host,thread_id,link,authored_at_ms,text FROM owner_log_entries WHERE is_private=0 ORDER BY entry_id ASC"
                };
                let mut st = tx_source.prepare(query)?;
                let mut rows = if let Some(after) = after.as_deref() {
                    st.query(params![after])?
                } else {
                    st.query([])?
                };
                while let Some(r) = rows.next()? {
                    let row = OwnerLogRow {
                        entry_id: r.get(0)?,
                        source_host: r.get(1)?,
                        thread_id: r.get(2)?,
                        link: r.get(3)?,
                        authored_at_ms: r.get(4)?,
                        text: r.get(5)?,
                    };
                    if !batch.is_empty()
                        && (batch.len() >= max_rows
                            || bytes.saturating_add(row.text.len()) > max_bytes)
                    {
                        stopped = true;
                        break;
                    }
                    bytes = bytes.saturating_add(row.text.len());
                    batch.push(row);
                }
                let eof = !stopped;
                let after = batch.last().map(|r| r.entry_id.clone()).or(after);
                actions = batch
                    .into_iter()
                    .map(|r| (r.entry_id.clone(), Some(r)))
                    .collect();
                if eof && (max_seq < start_seq || live_rev != start_rev) {
                    caught_up = false;
                    clear_existing = true;
                    actions.clear();
                    cursor = format!(
                        "generation={generation};instance={instance_id};mode=clearing;start_seq={max_seq};start_rev={live_rev};redactor_version={redactor}"
                    );
                } else if eof && max_seq == start_seq {
                    caught_up = true;
                    cursor = format!(
                        "generation={generation};instance={instance_id};mode=ready;rev={live_rev};seq={max_seq};redactor_version={redactor}"
                    );
                } else if eof && max_seq > start_seq {
                    caught_up = false;
                    cursor = format!(
                        "generation={generation};instance={instance_id};mode=inc;rev={live_rev};seq={start_seq};redactor_version={redactor}"
                    );
                } else {
                    let after = after
                        .as_ref()
                        .map(|value| format!(";after={}", hex::encode(value.as_bytes())))
                        .unwrap_or_default();
                    caught_up = false;
                    cursor = format!(
                        "generation={generation};instance={instance_id};mode=backfill{after};start_seq={start_seq};start_rev={start_rev};redactor_version={redactor}"
                    );
                }
            }
        }
        tx_source.commit()?;
        let now = epoch_ms(SystemTime::now());
        *destination_write = true;
        let tx = destination.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if clear_existing {
            report.deleted = clear_owner_docs_tx(&tx, max_rows)?;
            let remaining: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM documents WHERE source_id=?1 AND scope='owner_log' AND kind='owner_log')", [SOURCE_ID], |r| r.get(0))?;
            actions.clear();
            caught_up = false;
            let mode = if remaining { "clearing" } else { "backfill" };
            cursor = format!(
                "generation={generation};instance={instance_id};mode={mode};start_seq={max_seq};start_rev={live_rev};redactor_version={redactor}"
            );
        }
        let state = if caught_up { "ready" } else { "pending" };
        let target_cursor = if caught_up {
            cursor.clone()
        } else {
            format!(
                "generation={generation};instance={instance_id};mode=ready;rev={live_rev};seq={max_seq};redactor_version={redactor}"
            )
        };
        for (id, row) in actions {
            let key = owner_key(&id);
            if let Some(row) = row {
                let c = Cursor {
                    source_id: SOURCE_ID,
                    host: &row.source_host,
                    source_kind: "owner_log",
                    corpus: Corpus::OwnerLog,
                    received_cursor: Some(&target_cursor),
                    received_at_ms: now,
                    indexed_cursor: Some(&cursor),
                    indexed_at_ms: now,
                    state,
                };
                upsert_owner(&tx, &c, &key, &row)?;
                report.indexed += 1;
            } else {
                report.deleted += usize::from(delete_owner(&tx, &key)?);
            }
        }
        let c = Cursor {
            source_id: SOURCE_ID,
            host: SOURCE_HOST,
            source_kind: "owner_log",
            corpus: Corpus::OwnerLog,
            received_cursor: Some(&target_cursor),
            received_at_ms: now,
            indexed_cursor: Some(&cursor),
            indexed_at_ms: now,
            state,
        };
        schema::write_cursor(&tx, &c)?;
        tx.commit()?;
        report.more_work = !caught_up;
        Ok(report)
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

fn delete_owner(tx: &rusqlite::Transaction<'_>, key: &str) -> rusqlite::Result<bool> {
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
    Ok(id.is_some())
}

fn clear_owner_docs_tx(tx: &rusqlite::Transaction<'_>, limit: usize) -> rusqlite::Result<usize> {
    let keys: Vec<String> = {
        let mut st=tx.prepare("SELECT source_key FROM documents WHERE source_id=?1 AND scope='owner_log' AND kind='owner_log' LIMIT ?2")?;
        st.query_map(
            params![SOURCE_ID, i64::try_from(limit).unwrap_or(i64::MAX)],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?
    };
    for key in &keys {
        delete_owner(tx, key)?;
    }
    Ok(keys.len())
}

/// One-shot indexing helper. Daemon callers should retain an `OwnerLogReader`.
pub fn index_owner_log(
    destination: &mut Connection,
    options: &OwnerLogOptions,
) -> Result<OwnerLogReport> {
    let mut reader = OwnerLogReader::new();
    let mut total = OwnerLogReport::default();
    loop {
        let report = reader.index(destination, options)?;
        total.indexed += report.indexed;
        total.deleted += report.deleted;
        total.unavailable = report.unavailable;
        total.unchanged = report.unchanged;
        if !report.more_work {
            return Ok(total);
        }
    }
}

struct OwnerLogRow {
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

fn verify_source(connection: &Connection) -> rusqlite::Result<()> {
    connection.query_row(
        "SELECT rowid, entry_id, source_host, thread_id, kind, link, authored_at_ms, text, is_private
         FROM owner_log_entries LIMIT 0",
        [],
        |_| Ok(()),
    ).optional()?;
    let _: i64 =
        connection.query_row("SELECT revision FROM owner_log_meta WHERE id=1", [], |r| {
            r.get(0)
        })?;
    let _: i64 = connection.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM owner_log_changelog",
        [],
        |r| r.get(0),
    )?;
    let instance_id: String = connection.query_row(
        "SELECT instance_id FROM owner_log_meta WHERE id=1",
        [],
        |r| r.get(0),
    )?;
    if instance_id.is_empty() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn source_state(connection: &Connection) -> rusqlite::Result<(i64, i64, String)> {
    connection.query_row(
        "SELECT m.revision, COALESCE((SELECT MAX(seq) FROM owner_log_changelog), 0), m.instance_id FROM owner_log_meta m WHERE m.id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
}

fn parse_cursor(cursor: &str) -> Option<std::collections::BTreeMap<String, String>> {
    cursor
        .split(';')
        .map(|part| {
            let (k, v) = part.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect()
}

fn read_entry(conn: &Connection, id: &str) -> rusqlite::Result<Option<OwnerLogRow>> {
    conn.query_row("SELECT entry_id,source_host,thread_id,link,authored_at_ms,text FROM owner_log_entries WHERE entry_id=?1 AND is_private=0", [id], |r| Ok(OwnerLogRow{entry_id:r.get(0)?,source_host:r.get(1)?,thread_id:r.get(2)?,link:r.get(3)?,authored_at_ms:r.get(4)?,text:r.get(5)?})).optional()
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
