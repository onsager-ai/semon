//! Opt-in extraction of verbatim owner interactions from T3's local projection.
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{self, Read},
    path::Path,
};

use chrono::{DateTime, Days, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, functions::FunctionFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::t3_telemetry::{open_source, source_error};

/// Current durable schema for the private owner-log source database.
pub const OWNER_LOG_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS owner_log_entries (
    entry_id TEXT PRIMARY KEY, source_machine TEXT NOT NULL, source_host TEXT NOT NULL,
    source_env_id TEXT NOT NULL, thread_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('message', 'card_answer', 'preview_annotation')),
    item_id TEXT NOT NULL, link TEXT NOT NULL, authored_at TEXT NOT NULL,
    authored_at_ms INTEGER NOT NULL, captured_at TEXT NOT NULL, text TEXT NOT NULL,
    sha256 TEXT NOT NULL, card_answer_json TEXT, preview_annotation_json TEXT,
    is_private INTEGER NOT NULL DEFAULT 0, privacy_updated_at TEXT,
    UNIQUE(source_env_id, thread_id, kind, item_id)
);
CREATE INDEX IF NOT EXISTS owner_log_private_at ON owner_log_entries(is_private, authored_at_ms DESC, entry_id DESC);
CREATE INDEX IF NOT EXISTS owner_log_at ON owner_log_entries(authored_at_ms DESC, entry_id DESC);
CREATE INDEX IF NOT EXISTS owner_log_kind_at ON owner_log_entries(kind, authored_at_ms DESC, entry_id DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS owner_log_entries_fts USING fts5(text, content='owner_log_entries', content_rowid='rowid', tokenize='unicode61');
CREATE TRIGGER IF NOT EXISTS owner_log_index_entry AFTER INSERT ON owner_log_entries BEGIN
    INSERT INTO owner_log_entries_fts(rowid, text) VALUES (new.rowid, new.text);
END;
CREATE TABLE IF NOT EXISTS owner_log_gaps (
    gap_id TEXT PRIMARY KEY, source_machine TEXT NOT NULL, source_host TEXT NOT NULL,
    source_env_id TEXT NOT NULL, thread_id TEXT NOT NULL, from_at TEXT NOT NULL,
    from_at_ms INTEGER NOT NULL, to_at TEXT NOT NULL, to_at_ms INTEGER NOT NULL,
    reason TEXT NOT NULL, recorded_at TEXT NOT NULL,
    UNIQUE(source_env_id, thread_id, from_at, to_at, reason)
);
CREATE TABLE IF NOT EXISTS owner_log_meta (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    revision INTEGER NOT NULL DEFAULT 0,
    instance_id TEXT NOT NULL DEFAULT (lower(hex(randomblob(16))))
);
INSERT OR IGNORE INTO owner_log_meta (id, revision, instance_id)
VALUES (1, 0, lower(hex(randomblob(16))));
CREATE TABLE IF NOT EXISTS owner_log_changelog (seq INTEGER PRIMARY KEY AUTOINCREMENT, entry_id TEXT NOT NULL);
CREATE TRIGGER IF NOT EXISTS owner_log_meta_insert AFTER INSERT ON owner_log_entries BEGIN
    UPDATE owner_log_meta SET revision = revision + 1 WHERE id = 1;
    INSERT INTO owner_log_changelog(entry_id) VALUES (new.entry_id);
END;
CREATE TRIGGER IF NOT EXISTS owner_log_meta_update AFTER UPDATE ON owner_log_entries BEGIN
    UPDATE owner_log_meta SET revision = revision + 1 WHERE id = 1;
    INSERT INTO owner_log_changelog(entry_id) VALUES (new.entry_id);
    INSERT INTO owner_log_changelog(entry_id) SELECT old.entry_id WHERE old.entry_id != new.entry_id;
END;
CREATE TRIGGER IF NOT EXISTS owner_log_meta_delete AFTER DELETE ON owner_log_entries BEGIN
    UPDATE owner_log_meta SET revision = revision + 1 WHERE id = 1;
    INSERT INTO owner_log_changelog(entry_id) VALUES (old.entry_id);
END;
"#;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Message,
    CardAnswer,
    PreviewAnnotation,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::CardAnswer => "card_answer",
            Self::PreviewAnnotation => "preview_annotation",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "message" => Some(Self::Message),
            "card_answer" => Some(Self::CardAnswer),
            "preview_annotation" => Some(Self::PreviewAnnotation),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CardAnswer {
    pub question: String,
    pub selected_options: Vec<String>,
    pub free_text: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewAnnotation {
    pub comment: String,
    pub page_url: Option<String>,
    pub selector: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnerLogIngestEntry {
    pub entry_id: String,
    pub source_host: String,
    pub source_env_id: String,
    pub thread_id: String,
    pub kind: Kind,
    pub item_id: String,
    pub link: String,
    pub authored_at: String,
    pub text: String,
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_answer: Option<CardAnswer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_annotation: Option<PreviewAnnotation>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnerLogGap {
    pub gap_id: String,
    pub source_host: String,
    pub source_env_id: String,
    pub thread_id: String,
    pub from_at: String,
    pub to_at: String,
    pub reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Targets {
    source_env_id: String,
    source_host: String,
    #[serde(default = "default_backfill_days")]
    backfill_days: u32,
    threads: Vec<String>,
}

fn default_backfill_days() -> u32 {
    7
}

impl Targets {
    pub fn load(path: &Path) -> io::Result<Self> {
        let mut targets: Self = read_private_json(path)?;
        if !link_component(&targets.source_env_id)
            || targets.source_host.trim().is_empty()
            || targets.threads.is_empty()
            || targets.threads.iter().any(|thread| !link_component(thread))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "owner-log targets require a source host, a URL-safe environment ID and URL-safe thread IDs",
            ));
        }
        targets.threads.sort();
        targets.threads.dedup();
        Ok(targets)
    }
}

/// Opens a private regular file without following a symlink at the supplied path.
pub fn read_private_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let invalid_file = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "owner-log config must be a private regular file",
        )
    };
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid_file());
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(invalid_file());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(invalid_file());
        }
    }
    serde_json::from_reader(file)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid owner-log config JSON"))
}

/// Reads a private configuration file from a private, non-symlinked directory.
pub fn read_private_json_in_private_dir<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> io::Result<T> {
    const CAP: u64 = 1024 * 1024;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "private config requires a parent directory",
            )
        })?;
    let name = path
        .file_name()
        .filter(|n| *n != ".." && *n != ".")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "private config requires a file name",
            )
        })?;
    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::fd::{AsRawFd, FromRawFd, OwnedFd},
            os::unix::fs::MetadataExt,
        };
        let name = CString::new(name.as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid config filename"))?;
        #[cfg(target_os = "macos")]
        let parent = {
            use std::path::PathBuf;
            let text = parent.to_string_lossy();
            if text == "/tmp"
                || text.starts_with("/tmp/")
                || text == "/var"
                || text.starts_with("/var/")
            {
                PathBuf::from("/private").join(parent.strip_prefix("/").unwrap())
            } else {
                parent.to_path_buf()
            }
        };
        if parent
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "parent component in config path",
            ));
        }
        let root = if parent.is_absolute() { "/" } else { "." };
        let root = CString::new(root).expect("static path");
        let root_fd = unsafe {
            libc::open(
                root.as_ptr(),
                libc::O_RDONLY
                    | libc::O_DIRECTORY
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC,
            )
        };
        if root_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut dir = unsafe { OwnedFd::from_raw_fd(root_fd) };
        for component in parent.components() {
            let std::path::Component::Normal(part) = component else {
                continue;
            };
            let part = CString::new(part.as_encoded_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid config path"))?;
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    part.as_ptr(),
                    libc::O_RDONLY
                        | libc::O_DIRECTORY
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK
                        | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            dir = unsafe { OwnedFd::from_raw_fd(fd) };
        }
        let dir = fs::File::from(dir);
        let dir_md = dir.metadata()?;
        if !dir_md.is_dir()
            || dir_md.uid() != unsafe { libc::geteuid() }
            || dir_md.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "config parent must be owned and private",
            ));
        }
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let md = file.metadata()?;
        if !md.is_file()
            || md.uid() != unsafe { libc::geteuid() }
            || md.mode() & 0o077 != 0
            || md.len() > CAP
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "config file must be owned, private, and within size limit",
            ));
        }
        let mut bytes = Vec::with_capacity(md.len() as usize);
        file.take(CAP + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > CAP {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "config exceeds size limit",
            ));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid config JSON"))
    }
    #[cfg(not(unix))]
    {
        let _ = name;
        if path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
            || !fs::symlink_metadata(parent)?.is_dir()
            || fs::symlink_metadata(parent)?.file_type().is_symlink()
            || fs::symlink_metadata(path)?.file_type().is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid config path",
            ));
        }
        let md = fs::metadata(path)?;
        if !md.is_file() || md.len() > CAP {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid config file",
            ));
        }
        let mut bytes = Vec::with_capacity(md.len() as usize);
        fs::File::open(path)?
            .take(CAP + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > CAP {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "config exceeds size limit",
            ));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid config JSON"))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Cursor {
    last_message_rowid: i64,
    last_request_resolved_at: Option<String>,
    #[serde(default)]
    last_request_ids: BTreeSet<String>,
    #[serde(default)]
    pending_request_ids: BTreeSet<String>,
    backfill_completed_at: Option<String>,
}

pub type Cursors = BTreeMap<String, BTreeMap<String, Cursor>>;

#[derive(Default)]
pub struct Batch {
    pub entries: Vec<OwnerLogIngestEntry>,
    pub gaps: Vec<OwnerLogGap>,
}

pub fn link_component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
}

pub fn thread_link(env: &str, thread: &str) -> Option<String> {
    if !link_component(thread) {
        return None;
    }
    match env {
        "" => Some(format!("t3-thread://v1/{thread}")),
        env if link_component(env) => Some(format!("t3-thread://v2/{env}/{thread}")),
        _ => None,
    }
}

pub fn content_sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn id(prefix: &str, parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"v1");
    for part in parts {
        hash.update(b"\0");
        hash.update(part.as_bytes());
    }
    format!("{prefix}{}", &format!("{:x}", hash.finalize())[..24])
}

pub fn entry_id(env: &str, thread: &str, kind: Kind, item_id: &str) -> String {
    id("ol_", &[env, thread, kind.as_str(), item_id])
}

pub fn gap_id(env: &str, thread: &str, from_at: &str, to_at: &str, reason: &str) -> String {
    id("olg_", &[env, thread, from_at, to_at, reason])
}

pub fn normalize_timestamp(value: &str) -> Option<(String, i64)> {
    let time = DateTime::parse_from_rfc3339(value).ok()?.to_utc();
    Some((timestamp(time), time.timestamp_millis()))
}

fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

const MESSAGES: &str = "
    WITH candidates AS MATERIALIZED (
        SELECT rowid, message_id, streaming, payload_json, owner_utc(created_at) AS authored_at
          FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND role = 'user' AND rowid > ?2
    )
    SELECT rowid, message_id, authored_at, CAST(payload_json AS BLOB)
      FROM candidates
     WHERE (?3 IS NULL OR authored_at >= ?3 OR authored_at IS NULL)
       AND CASE WHEN NOT json_valid(payload_json) THEN 1
                ELSE streaming = 0
                 AND json_extract(payload_json, '$.createdBy') = 'user'
                 AND json_extract(payload_json, '$.creationSource') IN ('web', 'mobile', 'desktop')
                 AND json_type(payload_json, '$.notification') IS NULL
                 AND json_type(payload_json, '$.delegatedCompletion') IS NULL
                 AND json_type(payload_json, '$.scheduledTaskId') IS NULL
                 AND json_type(payload_json, '$.senderThreadId') IS NULL
                 AND json_type(payload_json, '$.linkedSender') IS NULL
                 AND json_type(payload_json, '$.idleCompaction') IS NULL
                 AND coalesce(json_extract(payload_json, '$.workflowScript'), 0) != 1 END
     ORDER BY rowid";

const REQUESTS: &str = "
    WITH requests AS MATERIALIZED (
        SELECT runtime_request_id, thread_id, payload_json,
               owner_utc(coalesce(resolved_at, created_at)) AS authored_at
          FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND kind = 'user_input' AND status = 'resolved'
    )
    SELECT r.runtime_request_id, r.authored_at, CAST(r.payload_json AS BLOB),
           CAST(ti.payload_json AS BLOB)
      FROM requests r
      LEFT JOIN orchestration_v2_projection_turn_items ti
        ON ti.rowid = (
            SELECT candidate.rowid
              FROM orchestration_v2_projection_turn_items candidate
             WHERE candidate.thread_id = r.thread_id AND candidate.type = 'user_input_request'
               AND CASE WHEN json_valid(candidate.payload_json)
                        THEN json_extract(candidate.payload_json, '$.requestId') END = r.runtime_request_id
             ORDER BY candidate.rowid DESC LIMIT 1
        )
     WHERE r.authored_at >= ?2
        OR r.runtime_request_id IN (SELECT value FROM json_each(?3))
        OR (?4 AND r.authored_at IS NULL)
     ORDER BY r.authored_at, r.runtime_request_id";

/// Reads one SQLite snapshot and advances only the proposed cursor in memory.
/// The caller persists it after acknowledging all returned rows.
pub fn extract(
    db_path: &Path,
    targets: &Targets,
    cursors: &mut Cursors,
    now_ms: i64,
) -> io::Result<Batch> {
    let now = DateTime::from_timestamp_millis(now_ms)
        .ok_or_else(|| io::Error::other("invalid owner-log clock"))?;
    let cutoff = now
        .checked_sub_days(Days::new(u64::from(targets.backfill_days)))
        .ok_or_else(|| io::Error::other("invalid owner-log backfill window"))?;
    let db = open_source(db_path).map_err(read_error)?;
    // Fixed precision preserves chronological order for offsets and fractional seconds.
    db.create_scalar_function("owner_utc", 1, FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        Ok(ctx
            .get_raw(0)
            .as_str()
            .ok()
            .and_then(normalize_timestamp)
            .map(|(time, _)| time))
    })
    .map_err(read_error)?;

    let cutoff = timestamp(cutoff);
    let now = timestamp(now);
    let env = cursors.entry(targets.source_env_id.clone()).or_default();
    let mut batch = Batch::default();
    for thread in &targets.threads {
        let cursor = env.entry(thread.clone()).or_default();
        let mut out = ThreadLog {
            targets,
            thread,
            now: &now,
            batch: &mut batch,
        };
        let initial = cursor.backfill_completed_at.is_none();
        if initial {
            out.backfill_gap(&db, &cutoff).map_err(read_error)?;
            cursor.last_request_resolved_at = Some(cutoff.clone());
        }
        out.messages(&db, cursor, initial.then_some(cutoff.as_str()))
            .map_err(read_error)?;
        out.requests(&db, cursor).map_err(read_error)?;
        if initial {
            cursor.backfill_completed_at = Some(now.clone());
        }
    }
    Ok(batch)
}

fn read_error(error: rusqlite::Error) -> io::Error {
    source_error("T3 owner log", error)
}

struct ThreadLog<'a> {
    targets: &'a Targets,
    thread: &'a str,
    now: &'a str,
    batch: &'a mut Batch,
}

impl ThreadLog<'_> {
    fn entry(
        &self,
        kind: Kind,
        item_id: String,
        authored_at: &str,
        text: String,
    ) -> OwnerLogIngestEntry {
        let env = &self.targets.source_env_id;
        OwnerLogIngestEntry {
            entry_id: entry_id(env, self.thread, kind, &item_id),
            source_host: self.targets.source_host.clone(),
            source_env_id: env.clone(),
            thread_id: self.thread.to_owned(),
            kind,
            item_id,
            link: thread_link(env, self.thread).expect("validated owner-log target"),
            authored_at: authored_at.to_owned(),
            sha256: content_sha256(&text),
            text,
            card_answer: None,
            preview_annotation: None,
        }
    }

    fn gap(&mut self, from_at: &str, to_at: &str, reason: &str) {
        let env = &self.targets.source_env_id;
        self.batch.gaps.push(OwnerLogGap {
            gap_id: gap_id(env, self.thread, from_at, to_at, reason),
            source_host: self.targets.source_host.clone(),
            source_env_id: env.clone(),
            thread_id: self.thread.to_owned(),
            from_at: from_at.to_owned(),
            to_at: to_at.to_owned(),
            reason: reason.to_owned(),
        });
    }

    fn backfill_gap(&mut self, db: &Connection, cutoff: &str) -> rusqlite::Result<()> {
        let has_threads: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                            WHERE type = 'table' AND name = 'orchestration_v2_projection_threads')",
            [],
            |row| row.get(0),
        )?;
        if !has_threads {
            return Ok(());
        }
        let created: Option<String> = db.query_row(
            "SELECT owner_utc(created_at) FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [self.thread],
            |row| row.get::<_, Option<String>>(0),
        ).optional()?.flatten();
        if created.is_some_and(|created| created.as_str() < cutoff) {
            let earliest: Option<String> = db.query_row(
                "SELECT min(owner_utc(created_at)) FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
                [self.thread],
                |row| row.get(0),
            )?;
            if let Some(earliest) = earliest.filter(|earliest| earliest.as_str() > cutoff) {
                self.gap(cutoff, &earliest, "history_unavailable_or_compacted");
            }
        }
        Ok(())
    }

    fn messages(
        &mut self,
        db: &Connection,
        cursor: &mut Cursor,
        cutoff: Option<&str>,
    ) -> rusqlite::Result<()> {
        let mut stmt = db.prepare(MESSAGES)?;
        let mut rows = stmt.query(params![self.thread, cursor.last_message_rowid, cutoff])?;
        while let Some(row) = rows.next()? {
            cursor.last_message_rowid = row.get(0)?;
            let item_id: String = row.get(1)?;
            let at: Option<String> = row.get(2)?;
            let raw: Option<Vec<u8>> = row.get(3)?;
            self.message(item_id, at.as_deref(), raw.as_deref());
        }
        if cutoff.is_some() {
            // Consume pre-backfill rowids even if no eligible rows were found.
            let high_water = db.query_row(
                "SELECT coalesce(max(rowid), 0) FROM orchestration_v2_projection_messages
                  WHERE thread_id = ?1 AND role = 'user' AND owner_utc(created_at) < ?2",
                params![self.thread, cutoff],
                |row| row.get(0),
            )?;
            cursor.last_message_rowid = cursor.last_message_rowid.max(high_water);
        }
        Ok(())
    }

    fn message(&mut self, item_id: String, at: Option<&str>, raw: Option<&[u8]>) {
        if [
            "async-answer:runtime-request:",
            "scheduled-task-message:",
            "idle-compact:",
        ]
        .iter()
        .any(|prefix| item_id.starts_with(prefix))
        {
            return;
        }
        let Some(at) = at else {
            self.gap(self.now, self.now, "unreadable_payload");
            return;
        };
        let Some(payload) = raw.and_then(|raw| serde_json::from_slice::<Value>(raw).ok()) else {
            self.gap(at, at, "unreadable_payload");
            return;
        };
        let text = match payload.get("text") {
            Some(Value::String(text)) => Some(text.as_str()),
            None | Some(Value::Null) => None,
            _ => {
                self.gap(at, at, "unreadable_payload");
                return;
            }
        };
        if text
            .and_then(|text| text.lines().rfind(|line| !line.trim().is_empty()))
            .is_some_and(|line| line.starts_with(crate::t3_wb_msg::FOOTER))
        {
            return;
        }
        let annotations = array(&payload["context"]["records"])
            .iter()
            .enumerate()
            .filter(|(_, record)| record["kind"] == "preview-annotation");
        let mut has_annotation = false;
        for (idx, record) in annotations {
            has_annotation = true;
            let annotation = preview_annotation(record);
            let annotation_id = nonempty(&record["annotationId"])
                .or_else(|| nonempty(&record["contextId"]))
                .map_or_else(|| format!("{item_id}#annotation:{idx}"), str::to_owned);
            let mut entry = self.entry(
                Kind::PreviewAnnotation,
                annotation_id,
                at,
                annotation.comment.clone(),
            );
            entry.preview_annotation = Some(annotation);
            self.batch.entries.push(entry);
        }
        match text {
            Some(text) if !text.is_empty() || !has_annotation => self
                .batch
                .entries
                .push(self.entry(Kind::Message, item_id, at, text.to_owned())),
            None if !has_annotation => self.gap(at, at, "unreadable_payload"),
            _ => {}
        }
    }

    fn requests(&mut self, db: &Connection, cursor: &mut Cursor) -> rusqlite::Result<()> {
        let mut stmt = db.prepare(REQUESTS)?;
        let prior_pending_request_ids = &cursor.pending_request_ids;
        // Undated rows can be reported during backfill or when a known pending request resolves.
        let mut rows = stmt.query(params![
            self.thread,
            cursor.last_request_resolved_at,
            serde_json::json!(prior_pending_request_ids).to_string(),
            cursor.backfill_completed_at.is_none(),
        ])?;
        while let Some(row) = rows.next()? {
            let item_id: String = row.get(0)?;
            let Some(at) = row.get::<_, Option<String>>(1)? else {
                self.gap(self.now, self.now, "unreadable_payload");
                continue;
            };
            match Some(at.as_str()).cmp(&cursor.last_request_resolved_at.as_deref()) {
                Ordering::Less if !prior_pending_request_ids.contains(&item_id) => continue,
                Ordering::Greater => {
                    cursor.last_request_resolved_at = Some(at.clone());
                    cursor.last_request_ids.clear();
                    cursor.last_request_ids.insert(item_id.clone());
                }
                Ordering::Equal if !cursor.last_request_ids.insert(item_id.clone()) => continue,
                _ => {}
            }
            let raw: Option<Vec<u8>> = row.get(2)?;
            let Some(payload) = raw.and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            else {
                self.gap(&at, &at, "unreadable_payload");
                continue;
            };
            let turn: Option<Vec<u8>> = row.get(3)?;
            let turn = turn
                .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
                .unwrap_or(Value::Null);
            let Some((text, answer)) = card_answer(&payload, &turn) else {
                continue;
            };
            let mut entry = self.entry(Kind::CardAnswer, item_id, &at, text);
            entry.card_answer = Some(answer);
            self.batch.entries.push(entry);
        }
        cursor.pending_request_ids = db
            .prepare(
                "SELECT runtime_request_id FROM orchestration_v2_projection_runtime_requests
                  WHERE thread_id = ?1 AND kind = 'user_input' AND status = 'pending'",
            )?
            .query_map([self.thread], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(())
    }
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn preview_annotation(record: &Value) -> PreviewAnnotation {
    let comment = nonempty(&record["comment"]).map_or_else(
        || {
            array(&record["styleChanges"])
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        },
        str::to_owned,
    );
    let selector = array(&record["elements"])
        .iter()
        .chain(array(&record["styleChangeDetails"]))
        .find_map(|item| nonempty(&item["selector"]))
        .or_else(|| nonempty(&record["targetSummary"]))
        .map(str::to_owned);
    PreviewAnnotation {
        comment,
        page_url: record["pageUrl"].as_str().map(str::to_owned),
        selector,
    }
}

fn card_answer(payload: &Value, turn: &Value) -> Option<(String, CardAnswer)> {
    let answers = payload["answers"]
        .as_object()
        .filter(|answers| !answers.is_empty())
        .or_else(|| {
            turn["questionAnswer"]["answers"]
                .as_object()
                .filter(|answers| !answers.is_empty())
        })?;
    let mut keys: Vec<_> = answers.keys().collect();
    keys.sort_unstable();
    let mut question = Vec::new();
    let mut selected_options = Vec::new();
    let mut free_text = Vec::new();
    let mut text = Vec::new();
    for key in keys {
        let metadata = array(&turn["questions"])
            .iter()
            .find(|item| item["id"].as_str() == Some(key.as_str()))
            .unwrap_or(&Value::Null);
        let prompt = nonempty(&metadata["question"])
            .or_else(|| nonempty(&turn["questionTextById"][key]))
            .or_else(|| nonempty(&turn["questionAnswer"]["questionTextById"][key]));
        if let Some(prompt) = prompt {
            question.push(prompt);
            text.push(prompt);
        }
        let value = &answers[key];
        let options = array(&metadata["options"]);
        let values = value
            .as_str()
            .into_iter()
            .chain(array(value).iter().filter_map(Value::as_str))
            .chain(array(&value["answers"]).iter().filter_map(Value::as_str));
        for answer in values {
            text.push(answer);
            if options
                .iter()
                .any(|option| option.as_str().or_else(|| option["label"].as_str()) == Some(answer))
            {
                selected_options.push(answer.to_owned());
            } else {
                free_text.push(answer);
            }
        }
    }
    Some((
        text.join("\n"),
        CardAnswer {
            question: question.join("\n"),
            selected_options,
            free_text: free_text.join("\n"),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn private_json_in_private_directory_checks_directory_and_file_custody() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("private");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, br#"{"ok":true}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let value: serde_json::Value = read_private_json_in_private_dir(&path).unwrap();
        assert_eq!(value["ok"], true);

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read_private_json_in_private_dir::<serde_json::Value>(&path).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private_json_in_private_dir::<serde_json::Value>(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("linked.json");
        symlink(&path, &link).unwrap();
        assert!(read_private_json_in_private_dir::<serde_json::Value>(&link).is_err());
        let dir_link = root.path().join("linked-dir");
        symlink(&dir, &dir_link).unwrap();
        assert!(
            read_private_json_in_private_dir::<serde_json::Value>(&dir_link.join("config.json"))
                .is_err()
        );
    }
    use serde_json::json;

    const RECENT: &str = "2026-01-09T00:00:00Z";

    struct Fixture {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
        db: Connection,
        targets: Targets,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("projection.sqlite3");
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT, created_at TEXT);
                 CREATE TABLE orchestration_v2_projection_messages (
                     message_id TEXT, thread_id TEXT, role TEXT, streaming INTEGER,
                     created_at TEXT, payload_json TEXT);
                 CREATE TABLE orchestration_v2_projection_runtime_requests (
                     runtime_request_id TEXT, thread_id TEXT, kind TEXT, status TEXT,
                     created_at TEXT, resolved_at TEXT, payload_json TEXT);
                 CREATE TABLE orchestration_v2_projection_turn_items (
                     thread_id TEXT, type TEXT, payload_json TEXT);",
            ).unwrap();
            let targets = serde_json::from_value(json!({
                "source_env_id": "env-1",
                "source_host": "host-a",
                "threads": ["thread-1"]
            }))
            .unwrap();
            Self {
                _dir: dir,
                path,
                db,
                targets,
            }
        }

        fn message(&self, id: &str, role: &str, streaming: bool, value: &Value) {
            self.db.execute(
                "INSERT INTO orchestration_v2_projection_messages VALUES (?1, 'thread-1', ?2, ?3, ?4, ?5)",
                params![id, role, streaming, RECENT, value.to_string()],
            ).unwrap();
        }

        fn read(&self, cursors: &mut Cursors) -> Batch {
            let now = normalize_timestamp("2026-01-10T00:00:00Z").unwrap().1;
            extract(&self.path, &self.targets, cursors, now).unwrap()
        }
    }

    #[test]
    fn capture_verbatim_messages_and_exclude_non_owner_inputs() {
        let fixture = Fixture::new();
        let body = "  Keep  this\n\n exactly.  ";
        let owner = json!({"createdBy":"user", "creationSource":"web", "text":body});
        fixture.message("msg-1", "user", false, &owner);
        for source in ["mobile", "desktop", "mcp", "server", "provider"] {
            let mut message = owner.clone();
            message["creationSource"] = json!(source);
            fixture.message(source, "user", false, &message);
        }
        for field in [
            "senderThreadId",
            "linkedSender",
            "scheduledTaskId",
            "notification",
            "delegatedCompletion",
            "idleCompaction",
            "workflowScript",
        ] {
            let mut message = owner.clone();
            message[field] = if field == "workflowScript" {
                json!(true)
            } else {
                Value::Null
            };
            fixture.message(field, "user", false, &message);
        }
        for id in [
            "async-answer:runtime-request:req-1",
            "scheduled-task-message:msg-2",
            "idle-compact:msg-3",
        ] {
            fixture.message(id, "user", false, &owner);
        }
        let mut footer = owner.clone();
        footer["text"] = json!("Relay\r\n-- WB_MSG kind=task from=env-1/thread-2\r\n\r\n");
        fixture.message("relay", "user", false, &footer);
        let mut agent = owner.clone();
        agent["createdBy"] = json!("agent");
        fixture.message("agent", "user", false, &agent);
        fixture.message("assistant", "assistant", false, &owner);
        fixture.message("streaming", "user", true, &owner);
        fixture.db.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES ('other', 'thread-2', 'user', 0, ?1, ?2)",
            params![RECENT, owner.to_string()],
        ).unwrap();

        let mut cursors = Cursors::new();
        let batch = fixture.read(&mut cursors);
        assert!(batch.gaps.is_empty());
        assert_eq!(
            batch
                .entries
                .iter()
                .map(|entry| entry.item_id.as_str())
                .collect::<Vec<_>>(),
            ["msg-1", "mobile", "desktop"],
        );
        let message = &batch.entries[0];
        assert_eq!(message.entry_id, "ol_c30bf343e88ad5bf48cc2e97");
        assert_eq!(message.link, "t3-thread://v2/env-1/thread-1");
        assert_eq!(message.text, body);
        assert_eq!(
            message.sha256,
            "c15d834e2abf599457d4053ade22d109260a082fd78ff1b8dd2ced3be0306558"
        );
        assert!(fixture.read(&mut cursors).entries.is_empty());
        assert_eq!(
            fixture.read(&mut Cursors::new()).entries[0].entry_id,
            message.entry_id
        );
    }

    #[test]
    fn annotations_preserve_comments_and_use_selector_precedence() {
        let fixture = Fixture::new();
        fixture.message(
            "msg-1",
            "user",
            false,
            &json!({
                "createdBy":"user", "creationSource":"desktop", "text":"  ",
                "context":{"records":[{
                    "kind":"preview-annotation", "annotationId":"ann-1", "contextId":"ctx-1",
                    "pageUrl":"https://example.test/view", "comment":"  Keep\n  this ",
                    "elements":[{"selector":""},{"selector":"#element"}],
                    "styleChangeDetails":[{"selector":"#style"}], "targetSummary":"target"
                }]}
            }),
        );
        fixture.message("msg-2", "user", false, &json!({
            "createdBy":"user", "creationSource":"desktop", "text":"",
            "context":{"records":[
                {"kind":"element"},
                {"kind":"preview-annotation", "contextId":"ctx-2", "comment":"",
                 "styleChanges":["first", "second"], "styleChangeDetails":[{"selector":"#style"}]},
                {"kind":"preview-annotation", "comment":"summary", "targetSummary":"target"}
            ]}
        }));
        let batch = fixture.read(&mut Cursors::new());
        assert_eq!(batch.entries.len(), 4);
        let annotation = |idx: usize| batch.entries[idx].preview_annotation.as_ref().unwrap();
        assert_eq!(batch.entries[0].item_id, "ann-1");
        assert_eq!(batch.entries[0].text, "  Keep\n  this ");
        assert_eq!(annotation(0).comment, batch.entries[0].text);
        assert_eq!(annotation(0).selector.as_deref(), Some("#element"));
        assert_eq!(
            annotation(0).page_url.as_deref(),
            Some("https://example.test/view")
        );
        assert_eq!(batch.entries[1].kind, Kind::Message);
        assert_eq!(batch.entries[1].text, "  ");
        assert_eq!(batch.entries[2].item_id, "ctx-2");
        assert_eq!(batch.entries[2].text, "first\nsecond");
        assert_eq!(annotation(2).selector.as_deref(), Some("#style"));
        assert_eq!(annotation(2).page_url, None);
        assert_eq!(batch.entries[3].item_id, "msg-2#annotation:2");
        assert_eq!(annotation(3).selector.as_deref(), Some("target"));
    }

    #[test]
    fn standalone_annotations_allow_omitted_and_null_text() {
        let fixture = Fixture::new();
        let mut payload = json!({
            "createdBy":"user", "creationSource":"desktop",
            "context":{"records":[{"kind":"preview-annotation", "comment":"fixture comment"}]}
        });
        fixture.message("omitted", "user", false, &payload);
        payload["text"] = Value::Null;
        fixture.message("null", "user", false, &payload);

        let batch = fixture.read(&mut Cursors::new());
        assert!(batch.gaps.is_empty());
        assert_eq!(batch.entries.len(), 2);
        for entry in batch.entries {
            assert_eq!(entry.kind, Kind::PreviewAnnotation);
            assert_eq!(entry.text, "fixture comment");
        }
    }

    #[test]
    fn excluded_message_prefixes_allow_omitted_text() {
        let fixture = Fixture::new();
        let payload = json!({"createdBy":"user", "creationSource":"web"});
        for id in [
            "async-answer:runtime-request:req-1",
            "scheduled-task-message:msg-2",
            "idle-compact:msg-3",
        ] {
            fixture.message(id, "user", false, &payload);
        }

        let batch = fixture.read(&mut Cursors::new());
        assert!(batch.entries.is_empty());
        assert!(batch.gaps.is_empty());
    }

    #[test]
    fn same_timestamp_resolutions_allow_a_lower_request_id_in_a_later_poll() {
        let fixture = Fixture::new();
        let mut cursors = Cursors::new();
        for id in ["req-z", "req-a"] {
            fixture.db.execute(
                r#"INSERT INTO orchestration_v2_projection_runtime_requests VALUES
                    (?1, 'thread-1', 'user_input', 'resolved', ?2, ?2, '{"answers":{"q":"answer"}}')"#,
                params![id, RECENT],
            ).unwrap();
            let batch = fixture.read(&mut cursors);
            assert!(batch.gaps.is_empty());
            assert_eq!(batch.entries.len(), 1);
            assert_eq!(batch.entries[0].item_id, id);
        }
        assert!(fixture.read(&mut cursors).entries.is_empty());
    }

    #[test]
    fn previously_pending_request_without_resolution_time_uses_its_creation_time() {
        let fixture = Fixture::new();
        fixture.db.execute_batch(
            r#"INSERT INTO orchestration_v2_projection_runtime_requests VALUES
                ('req-1', 'thread-1', 'user_input', 'pending', '2026-01-07T00:00:00Z', NULL, '{"answers":{}}'),
                ('req-2', 'thread-1', 'user_input', 'resolved', '2026-01-08T00:00:00Z',
                 '2026-01-08T00:30:00Z', '{"answers":{"q":"newer answer"}}');
               INSERT INTO orchestration_v2_projection_turn_items VALUES
                ('thread-1', 'user_input_request', '{"requestId":"req-1",
                 "questionAnswer":{"answers":{"q":"answer from turn item"}}}');"#,
        ).unwrap();
        let mut cursors = Cursors::new();
        let first = fixture.read(&mut cursors);
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.entries[0].item_id, "req-2");
        fixture
            .db
            .execute_batch(
                "UPDATE orchestration_v2_projection_runtime_requests SET status = 'resolved'
                  WHERE runtime_request_id = 'req-1'",
            )
            .unwrap();

        let next = fixture.read(&mut cursors);
        assert!(next.gaps.is_empty());
        assert_eq!(next.entries.len(), 1);
        assert_eq!(next.entries[0].item_id, "req-1");
        assert_eq!(
            next.entries[0].authored_at,
            "2026-01-07T00:00:00.000000000Z"
        );
        assert_eq!(next.entries[0].text, "answer from turn item");
        assert!(fixture.read(&mut cursors).entries.is_empty());
    }

    #[test]
    fn pending_requests_resolved_in_place_are_captured_incrementally() {
        let fixture = Fixture::new();
        fixture.db.execute_batch(
            r#"INSERT INTO orchestration_v2_projection_runtime_requests VALUES
                ('req-1', 'thread-1', 'user_input', 'pending', '2026-01-07T00:00:00Z', NULL, '{}'),
                ('req-2', 'thread-1', 'user_input', 'resolved', '2026-01-08T00:00:00Z',
                 '2026-01-08T00:30:00Z', '{"answers":{"q":"  No metadata\n  "}}'),
                ('req-3', 'thread-1', 'approval', 'resolved', '2026-01-08T00:00:00Z',
                 NULL, '{"answers":{"q":"excluded"}}');
               INSERT INTO orchestration_v2_projection_turn_items VALUES
                ('thread-1', 'user_input_request', '{"requestId":"req-1",
                 "questions":[{"id":"q-a","question":"Pick one","options":[{"label":"Option A"}]}],
                 "questionAnswer":{"answers":{"q-b":[" notes\n next "],"q-a":["Option A","  custom  "]},
                 "questionTextById":{"q-b":"More?"}}}');"#,
        ).unwrap();
        let mut cursors = Cursors::new();
        let first = fixture.read(&mut cursors);
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.entries[0].item_id, "req-2");
        assert_eq!(first.entries[0].text, "  No metadata\n  ");
        assert_eq!(
            first.entries[0].card_answer.as_ref().unwrap().free_text,
            first.entries[0].text
        );
        fixture
            .db
            .execute_batch(
                "UPDATE orchestration_v2_projection_runtime_requests
                SET status='resolved', resolved_at='2026-01-08T02:30:00.001+02:00'
              WHERE runtime_request_id='req-1'",
            )
            .unwrap();
        let next = fixture.read(&mut cursors);
        assert_eq!(next.entries.len(), 1);
        let entry = &next.entries[0];
        assert_eq!(entry.item_id, "req-1");
        assert_eq!(entry.kind, Kind::CardAnswer);
        assert_eq!(entry.authored_at, "2026-01-08T00:30:00.001000000Z");
        assert_eq!(
            entry.text,
            "Pick one\nOption A\n  custom  \nMore?\n notes\n next "
        );
        let answer = entry.card_answer.as_ref().unwrap();
        assert_eq!(answer.question, "Pick one\nMore?");
        assert_eq!(answer.selected_options, ["Option A"]);
        assert_eq!(answer.free_text, "  custom  \n notes\n next ");
        assert!(fixture.read(&mut cursors).entries.is_empty());
    }

    #[test]
    fn backfill_reports_gaps_without_replaying_old_rows() {
        let mut fixture = Fixture::new();
        fixture.targets.threads.push("thread-2".into());
        fixture.db.execute_batch(
            r#"INSERT INTO orchestration_v2_projection_threads VALUES
                ('thread-1', '2026-01-01T00:00:00Z'), ('thread-2', '2026-01-01T00:00:00Z');
               INSERT INTO orchestration_v2_projection_messages VALUES
                ('msg-1', 'thread-1', 'user', 0, '2026-01-04T00:00:00Z',
                 '{"createdBy":"user","creationSource":"mobile","text":"present"}'),
                ('msg-2', 'thread-1', 'user', 0, '2026-01-05T00:00:00Z', '{'),
                ('msg-3', 'thread-2', 'user', 0, '2026-01-02T00:00:00Z',
                 '{"createdBy":"user","creationSource":"web","text":"out of window"}');
               INSERT INTO orchestration_v2_projection_runtime_requests VALUES
                ('req-1', 'thread-1', 'user_input', 'resolved', '2026-01-05T00:00:00Z', '2026-01-06T00:00:00Z', 'INVALID'),
                ('req-2', 'thread-2', 'user_input', 'resolved', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', '{"answers":{"q":"old"}}');"#,
        ).unwrap();
        let mut cursors = Cursors::new();
        let batch = fixture.read(&mut cursors);
        assert_eq!(batch.entries.len(), 1);
        assert_eq!(batch.entries[0].text, "present");
        assert_eq!(batch.gaps.len(), 3);
        let gap = &batch.gaps[0];
        assert_eq!(gap.reason, "history_unavailable_or_compacted");
        assert_eq!(gap.from_at, "2026-01-03T00:00:00.000000000Z");
        assert_eq!(gap.to_at, "2026-01-04T00:00:00.000000000Z");
        assert_eq!(gap.gap_id, fixture.read(&mut Cursors::new()).gaps[0].gap_id);
        for gap in &batch.gaps[1..] {
            assert_eq!(gap.reason, "unreadable_payload");
            assert_eq!(gap.from_at, gap.to_at);
        }
        let next = fixture.read(&mut cursors);
        assert!(next.entries.is_empty());
        assert!(next.gaps.is_empty());
    }

    #[test]
    fn malformed_timestamps_report_a_gap_and_leave_other_threads_readable() {
        let mut fixture = Fixture::new();
        fixture.targets.threads.push("thread-2".into());
        fixture
            .db
            .execute_batch(
                r#"INSERT INTO orchestration_v2_projection_threads VALUES ('thread-1', 'invalid');
               INSERT INTO orchestration_v2_projection_messages VALUES
                ('msg-1', 'thread-1', 'user', 0, NULL,
                 '{"createdBy":"user","creationSource":"web","text":"missing time"}'),
                ('msg-2', 'thread-2', 'user', 0, '2026-01-09T00:00:00Z',
                 '{"createdBy":"user","creationSource":"web","text":"valid time"}');
               INSERT INTO orchestration_v2_projection_runtime_requests VALUES
                ('req-1', 'thread-2', 'user_input', 'resolved', 'invalid', NULL,
                 '{"answers":{"q":"malformed time"}}');"#,
            )
            .unwrap();
        let mut cursors = Cursors::new();
        let batch = fixture.read(&mut cursors);
        assert_eq!(batch.entries.len(), 1);
        assert_eq!(batch.entries[0].item_id, "msg-2");
        assert_eq!(batch.gaps.len(), 2);
        for (gap, thread) in batch.gaps.iter().zip(["thread-1", "thread-2"]) {
            assert_eq!(gap.thread_id, thread);
            assert_eq!(gap.reason, "unreadable_payload");
            assert_eq!(gap.from_at, "2026-01-10T00:00:00.000000000Z");
            assert_eq!(gap.from_at, gap.to_at);
        }
        let next = fixture.read(&mut cursors);
        assert!(next.entries.is_empty());
        assert!(next.gaps.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn targets_require_private_regular_files_and_nonempty_identifiers() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("targets.json");
        let mut config =
            json!({"source_env_id":"env-1","source_host":"host-a","threads":["thread-1"]});
        fs::write(&path, config.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Targets::load(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(Targets::load(&path).unwrap().backfill_days, 7);
        let linked = dir.path().join("linked.json");
        symlink(&path, &linked).unwrap();
        assert!(Targets::load(&linked).is_err());
        for (key, invalid) in [
            ("threads", json!([])),
            ("source_env_id", json!("")),
            ("source_host", json!("")),
        ] {
            let previous = std::mem::replace(&mut config[key], invalid);
            fs::write(&path, config.to_string()).unwrap();
            assert!(Targets::load(&path).is_err(), "{key}");
            config[key] = previous;
        }
    }
}
