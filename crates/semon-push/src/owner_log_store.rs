//! Private owner-log persistence. No Viewer or analytics storage uses this database.
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use semon_sessions::owner_log::{
    self, Kind, OwnerLogGap, OwnerLogIngestEntry, normalize_timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    credentials::ct_eq,
    receiver::Reply,
    wire::{OWNER_LOG_BATCH_LIMIT, OWNER_LOG_VERSION, OwnerLogPush, OwnerLogPushResponse},
};

pub(crate) struct Store {
    db: Mutex<Connection>,
    allowed_machines: Vec<String>,
    tokens: Vec<([u8; 32], Vec<Scope>)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    store_path: PathBuf,
    allowed_machines: Vec<String>,
    tokens: Vec<Token>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Token {
    id: String,
    sha256: String,
    scopes: Vec<Scope>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
pub(crate) enum Scope {
    #[serde(rename = "owner-log:read")]
    Read,
    #[serde(rename = "owner-log:read-private")]
    ReadPrivate,
    #[serde(rename = "owner-log:mark-private")]
    MarkPrivate,
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS owner_log_entries (
        entry_id TEXT PRIMARY KEY,
        source_machine TEXT NOT NULL,
        source_host TEXT NOT NULL,
        source_env_id TEXT NOT NULL,
        thread_id TEXT NOT NULL,
        kind TEXT NOT NULL CHECK(kind IN ('message', 'card_answer', 'preview_annotation')),
        item_id TEXT NOT NULL,
        link TEXT NOT NULL,
        authored_at TEXT NOT NULL,
        authored_at_ms INTEGER NOT NULL,
        captured_at TEXT NOT NULL,
        text TEXT NOT NULL,
        sha256 TEXT NOT NULL,
        card_answer_json TEXT,
        preview_annotation_json TEXT,
        is_private INTEGER NOT NULL DEFAULT 0,
        privacy_updated_at TEXT,
        UNIQUE(source_env_id, thread_id, kind, item_id)
    );
    CREATE INDEX IF NOT EXISTS owner_log_private_at ON
        owner_log_entries(is_private, authored_at_ms DESC, entry_id DESC);
    CREATE INDEX IF NOT EXISTS owner_log_at ON
        owner_log_entries(authored_at_ms DESC, entry_id DESC);
    CREATE INDEX IF NOT EXISTS owner_log_kind_at ON
        owner_log_entries(kind, authored_at_ms DESC, entry_id DESC);
    CREATE VIRTUAL TABLE IF NOT EXISTS owner_log_entries_fts USING fts5(
        text, content='owner_log_entries', content_rowid='rowid', tokenize='unicode61'
    );
    CREATE TRIGGER IF NOT EXISTS owner_log_index_entry AFTER INSERT ON owner_log_entries BEGIN
        INSERT INTO owner_log_entries_fts(rowid, text) VALUES (new.rowid, new.text);
    END;
    CREATE TABLE IF NOT EXISTS owner_log_gaps (
        gap_id TEXT PRIMARY KEY,
        source_machine TEXT NOT NULL,
        source_host TEXT NOT NULL,
        source_env_id TEXT NOT NULL,
        thread_id TEXT NOT NULL,
        from_at TEXT NOT NULL,
        from_at_ms INTEGER NOT NULL,
        to_at TEXT NOT NULL,
        to_at_ms INTEGER NOT NULL,
        reason TEXT NOT NULL,
        recorded_at TEXT NOT NULL,
        UNIQUE(source_env_id, thread_id, from_at, to_at, reason)
    );";

impl Store {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let config: Config =
            owner_log::read_private_json(path).map_err(|e| format!("owner-log config: {e}"))?;
        let mut ids = HashSet::new();
        let mut hashes = HashSet::new();
        let mut tokens = Vec::new();
        for token in config.tokens {
            let mut hash = [0; 32];
            if hex::decode_to_slice(token.sha256, &mut hash).is_err()
                || token.id.trim().is_empty()
                || !ids.insert(token.id)
                || !hashes.insert(hash)
            {
                return Err("invalid or duplicate owner-log token configuration".into());
            }
            tokens.push((hash, token.scopes));
        }
        private_database_file(&config.store_path)
            .map_err(|error| format!("owner-log database file: {error}"))?;
        let open = || -> rusqlite::Result<Connection> {
            let db = Connection::open_with_flags(
                config.store_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            db.execute_batch("PRAGMA busy_timeout = 5000;")?;
            let journal: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
            if !journal.eq_ignore_ascii_case("wal") {
                return Err(rusqlite::Error::InvalidQuery);
            }
            db.execute_batch("PRAGMA synchronous=FULL")?;
            let schema = db.unchecked_transaction()?;
            schema.execute_batch(SCHEMA)?;
            schema.commit()?;
            Ok(db)
        };
        let db = open().map_err(|_| "could not initialize the owner-log database in WAL mode")?;
        Ok(Self {
            db: Mutex::new(db),
            allowed_machines: config.allowed_machines,
            tokens,
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn scopes(&self, authorization: Option<&str>) -> Option<&[Scope]> {
        let token = authorization?.strip_prefix("Bearer ")?;
        if !crate::usable_token(token) {
            return None;
        }
        let hash = Sha256::digest(token.as_bytes()).into();
        self.tokens
            .iter()
            .find(|(candidate, _)| ct_eq(&hash, candidate))
            .map(|(_, scopes)| scopes.as_slice())
    }

    pub(crate) fn permits_machine(&self, machine: &str) -> bool {
        self.allowed_machines.is_empty() || self.allowed_machines.iter().any(|id| id == machine)
    }

    pub(crate) fn push(&self, machine: &str, body: &[u8]) -> Reply {
        if !self.permits_machine(machine) {
            return Reply::error(403, "owner-log push refused");
        }
        let Ok(batch) = serde_json::from_slice::<OwnerLogPush>(body) else {
            return Reply::error(400, "invalid owner-log JSON");
        };
        if batch.version != OWNER_LOG_VERSION
            || batch.entries.len() > OWNER_LOG_BATCH_LIMIT
            || batch.gaps.len() > OWNER_LOG_BATCH_LIMIT
        {
            return Reply::error(400, "invalid owner-log version or batch size");
        }
        let entries = batch
            .entries
            .iter()
            .map(validate_entry)
            .collect::<Option<Vec<_>>>();
        let gaps = batch
            .gaps
            .iter()
            .map(validate_gap)
            .collect::<Option<Vec<_>>>();
        let (Some(entries), Some(gaps)) = (entries, gaps) else {
            return Reply::error(400, "invalid owner-log entry or gap");
        };
        let now = now();
        let result = (|| -> rusqlite::Result<_> {
            let mut db = self.db();
            let tx = db.transaction()?;
            let mut counts = OwnerLogPushResponse::default();
            for (entry, (at, at_ms)) in batch.entries.iter().zip(entries) {
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO owner_log_entries
                        (entry_id, source_machine, source_host, source_env_id, thread_id, kind,
                         item_id, link, authored_at, authored_at_ms, captured_at, text, sha256,
                         card_answer_json, preview_annotation_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                    params![
                        entry.entry_id,
                        machine,
                        entry.source_host,
                        entry.source_env_id,
                        entry.thread_id,
                        entry.kind.as_str(),
                        entry.item_id,
                        entry.link,
                        at,
                        at_ms,
                        now,
                        entry.text,
                        entry.sha256,
                        encode_optional(&entry.card_answer),
                        encode_optional(&entry.preview_annotation)
                    ],
                )?;
                counts.accepted_entries += inserted;
                counts.duplicate_entries += 1 - inserted;
            }
            for (gap, ((from, from_ms), (to, to_ms))) in batch.gaps.iter().zip(gaps) {
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO owner_log_gaps
                        (gap_id, source_machine, source_host, source_env_id, thread_id,
                         from_at, from_at_ms, to_at, to_at_ms, reason, recorded_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        gap.gap_id,
                        machine,
                        gap.source_host,
                        gap.source_env_id,
                        gap.thread_id,
                        from,
                        from_ms,
                        to,
                        to_ms,
                        gap.reason,
                        now
                    ],
                )?;
                counts.accepted_gaps += inserted;
                counts.duplicate_gaps += 1 - inserted;
            }
            tx.commit()?;
            Ok(counts)
        })();
        match result {
            Ok(counts) => Reply::new(200, json!(counts)),
            Err(_) => Reply::error(500, "owner-log storage unavailable"),
        }
    }

    pub(crate) fn list(&self, query: &List, allow_private: bool) -> rusqlite::Result<Page> {
        let db = self.db();
        let filter = if query.fts.is_some() {
            "JOIN owner_log_entries_fts ON owner_log_entries_fts.rowid = e.rowid
             WHERE owner_log_entries_fts MATCH ?1"
        } else {
            "WHERE ?1 IS NULL"
        };
        let (cursor_at, cursor_id) = query
            .cursor
            .as_ref()
            .map_or((None, None), |(at, id)| (Some(*at), Some(id.as_str())));
        let sql = format!(
            "SELECT {COLUMNS} FROM owner_log_entries e {filter}
              AND (?2 OR e.is_private = 0)
              AND (?3 IS NULL OR e.authored_at_ms >= ?3)
              AND (?4 IS NULL OR e.authored_at_ms <= ?4)
              AND (?5 IS NULL OR e.kind = ?5)
              AND (?6 IS NULL OR e.entry_id IN (SELECT value FROM json_each(?6)))
              AND (?7 IS NULL OR (e.authored_at_ms, e.entry_id) < (?7, ?8))
             ORDER BY e.authored_at_ms DESC, e.entry_id DESC LIMIT ?9"
        );
        let mut stmt = db.prepare(&sql)?;
        let mut entries = stmt
            .query_map(
                params![
                    query.fts,
                    allow_private,
                    query.range.since,
                    query.range.until,
                    query.kind.map(Kind::as_str),
                    query.ids_json,
                    cursor_at,
                    cursor_id,
                    (query.range.limit + 1) as i64
                ],
                read_entry,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next = if entries.len() > query.range.limit {
            entries.pop();
            entries
                .last()
                .map(|entry| (entry.0, entry.1.entry.entry_id.clone()))
        } else {
            None
        };
        let latest = db.query_row(
            "SELECT max(e.captured_at) FROM owner_log_entries e WHERE (?1 OR e.is_private = 0)",
            [allow_private],
            |row| row.get(0),
        )?;
        let gap_count: i64 =
            db.query_row("SELECT count(*) FROM owner_log_gaps", [], |row| row.get(0))?;
        Ok(Page {
            entries: entries.into_iter().map(|(_, entry)| entry).collect(),
            next,
            latest,
            gap_count: u64::try_from(gap_count).unwrap_or_default(),
        })
    }

    pub(crate) fn show(&self, id: &str, allow_private: bool) -> rusqlite::Result<Option<Entry>> {
        self.db()
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM owner_log_entries e
                       WHERE e.entry_id = ?1 AND (?2 OR e.is_private = 0)"
                ),
                params![id, allow_private],
                read_entry,
            )
            .optional()
            .map(|entry| entry.map(|(_, entry)| entry))
    }

    pub(crate) fn mark(&self, id: &str, private: bool, updated: &str) -> rusqlite::Result<bool> {
        self.db().execute(
            "UPDATE owner_log_entries SET is_private = ?2, privacy_updated_at = ?3 WHERE entry_id = ?1",
            params![id, private, updated],
        ).map(|count| count == 1)
    }

    pub(crate) fn gaps(&self, range: Range) -> rusqlite::Result<Vec<Value>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT gap_id, source_host, source_env_id, thread_id, from_at, to_at, reason, recorded_at
               FROM owner_log_gaps
              WHERE (?1 IS NULL OR to_at_ms >= ?1) AND (?2 IS NULL OR from_at_ms <= ?2)
              ORDER BY from_at_ms DESC, gap_id DESC LIMIT ?3",
        )?;
        stmt.query_map(
            params![range.since, range.until, range.limit as i64],
            |row| {
                Ok(json!({
                    "gapId": row.get::<_, String>(0)?,
                    "sourceHost": row.get::<_, String>(1)?,
                    "sourceEnvId": row.get::<_, String>(2)?,
                    "threadId": row.get::<_, String>(3)?,
                    "fromAt": row.get::<_, String>(4)?,
                    "toAt": row.get::<_, String>(5)?,
                    "reason": row.get::<_, String>(6)?,
                    "recordedAt": row.get::<_, String>(7)?,
                }))
            },
        )?
        .collect()
    }
}

pub(crate) struct Range {
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: usize,
}

pub(crate) struct List {
    pub range: Range,
    pub fts: Option<String>,
    pub kind: Option<Kind>,
    pub ids_json: Option<String>,
    pub cursor: Option<(i64, String)>,
}

pub(crate) struct Page {
    pub entries: Vec<Entry>,
    pub next: Option<(i64, String)>,
    pub latest: Option<String>,
    pub gap_count: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    #[serde(flatten)]
    entry: OwnerLogIngestEntry,
    captured_at: String,
    private: bool,
}

const COLUMNS: &str = "e.authored_at_ms, e.entry_id, e.source_host, e.source_env_id, e.thread_id,
                       e.kind, e.item_id, e.link, e.authored_at, e.text, e.sha256, e.card_answer_json,
                       e.preview_annotation_json, e.captured_at, e.is_private";

fn read_entry(row: &Row<'_>) -> rusqlite::Result<(i64, Entry)> {
    let kind = Kind::parse(&row.get::<_, String>(5)?).ok_or(rusqlite::Error::InvalidQuery)?;
    Ok((
        row.get(0)?,
        Entry {
            entry: OwnerLogIngestEntry {
                entry_id: row.get(1)?,
                source_host: row.get(2)?,
                source_env_id: row.get(3)?,
                thread_id: row.get(4)?,
                kind,
                item_id: row.get(6)?,
                link: row.get(7)?,
                authored_at: row.get(8)?,
                text: row.get(9)?,
                sha256: row.get(10)?,
                card_answer: decode_optional(row, 11)?,
                preview_annotation: decode_optional(row, 12)?,
            },
            captured_at: row.get(13)?,
            private: row.get(14)?,
        },
    ))
}

fn encode_optional<T: Serialize>(value: &Option<T>) -> Option<String> {
    value.as_ref().map(|value| json!(value).to_string())
}

fn decode_optional<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    col: usize,
) -> rusqlite::Result<Option<T>> {
    row.get::<_, Option<String>>(col)?
        .map(|value| serde_json::from_str(&value).map_err(|_| rusqlite::Error::InvalidQuery))
        .transpose()
}

fn validate_entry(entry: &OwnerLogIngestEntry) -> Option<(String, i64)> {
    let env = &entry.source_env_id;
    let thread = &entry.thread_id;
    if env.is_empty()
        || entry.source_host.trim().is_empty()
        || entry.item_id.is_empty()
        || entry.item_id.contains('\0')
        || owner_log::thread_link(env, thread).as_ref() != Some(&entry.link)
        || owner_log::entry_id(env, thread, entry.kind, &entry.item_id) != entry.entry_id
        || owner_log::content_sha256(&entry.text) != entry.sha256
        || entry.card_answer.is_some() != (entry.kind == Kind::CardAnswer)
        || entry.preview_annotation.is_some() != (entry.kind == Kind::PreviewAnnotation)
        || entry
            .preview_annotation
            .as_ref()
            .is_some_and(|annotation| annotation.comment != entry.text)
    {
        return None;
    }
    normalize_timestamp(&entry.authored_at)
}

type Timestamp = (String, i64);

fn validate_gap(gap: &OwnerLogGap) -> Option<(Timestamp, Timestamp)> {
    let env = &gap.source_env_id;
    let thread = &gap.thread_id;
    let from = normalize_timestamp(&gap.from_at)?;
    let to = normalize_timestamp(&gap.to_at)?;
    if gap.source_host.trim().is_empty()
        || !owner_log::link_component(env)
        || !owner_log::link_component(thread)
        || from.0 > to.0
        || !matches!(
            gap.reason.as_str(),
            "history_unavailable_or_compacted" | "unreadable_payload"
        )
        || owner_log::gap_id(env, thread, &from.0, &to.0, &gap.reason) != gap.gap_id
    {
        return None;
    }
    Some((from, to))
}

fn private_database_file(path: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(std::io::Error::other("expected a regular file"));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        // SQLite derives new sidecar permissions from the database. Refuse
        // pre-existing sidecars that could expose pages or redirect writes.
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            match fs::symlink_metadata(&sidecar) {
                Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o077 == 0 => {}
                Ok(_) => return Err(std::io::Error::other("expected private SQLite sidecars")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

pub(crate) fn now() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Nanos, true)
}
