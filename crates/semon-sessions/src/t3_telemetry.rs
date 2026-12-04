//! Metadata-only reads from one T3 orchestration projection snapshot.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    io::{self, BufRead, BufReader, Read},
    path::Path,
    time::SystemTime,
};

use chrono::{DateTime, Days, Utc};
use rusqlite::{Connection, OpenFlags, Row};
use semon_asi::input::UNKNOWN_REPO_KEY;
use semon_asi::projection::t3::{
    InteractionHour, MAX_ETA_EXTRACTS, MAX_PROMPT_TRIAGE, MAX_WB_MESSAGES, PromptTriageEntry, Run,
    Snapshot, Thread, Wait, WbMessage, valid_token,
};
use serde::Deserialize;

use crate::{
    ProgressControl,
    facts::RepoId,
    repo::repo_id,
    t3_extractors::{Extractor, MESSAGE_COLUMNS, MessageContext, eta::EtaExtractor, open_regular},
    t3_wb_msg,
};

// T3 persists projects separately from the v2 thread projection. The project
// table contains the title and workspace root, but no repository identity.
const THREADS: &str = "
    SELECT t.thread_id, t.project_id,
           CASE WHEN json_type(t.payload_json, '$.lineage.parentThreadId') = 'text'
                THEN nullif(t.payload_json ->> '$.lineage.parentThreadId', '') END,
           CASE WHEN json_type(t.payload_json, '$.lineage.relationshipToParent') = 'text'
                THEN nullif(t.payload_json ->> '$.lineage.relationshipToParent', '') END,
           p.title, p.workspace_root, t.created_at, t.updated_at
      FROM orchestration_v2_projection_threads t
      LEFT JOIN projection_projects p ON p.project_id = t.project_id
     ORDER BY t.thread_id";

// Keep the owner predicates aligned with Ostrom. JSON is only inspected inside
// SQLite for this aggregate. Neither payload objects nor message, question,
// or answer contents are part of the aggregate.
const INTERACTIONS: &str = "
    WITH events(metric, observed_at) AS (
        SELECT 'typed', created_at FROM orchestration_v2_projection_messages
         WHERE role = 'user'
           AND json_extract(payload_json, '$.createdBy') = 'user'
           AND json_extract(payload_json, '$.creationSource') IN ('web', 'mobile', 'desktop')
           AND json_type(payload_json, '$.notification') IS NULL
        UNION ALL
        SELECT 'issued', created_at FROM orchestration_v2_projection_runtime_requests
         WHERE kind = 'user_input'
        UNION ALL
        SELECT 'answered', resolved_at FROM orchestration_v2_projection_runtime_requests
         WHERE kind = 'user_input' AND status = 'resolved'
           AND json_type(payload_json, '$.answers') = 'object'
        UNION ALL
        SELECT 'prompted', json_extract(payload_json, '$.startedAt')
          FROM orchestration_v2_projection_turn_items WHERE type = 'secret_request'
        UNION ALL
        SELECT 'saved', json_extract(payload_json, '$.completedAt')
          FROM orchestration_v2_projection_turn_items
         WHERE type = 'secret_request' AND json_extract(payload_json, '$.secretStatus') = 'saved'
    ), timed AS (
        SELECT metric, unixepoch(strftime('%Y-%m-%dT%H:00:00Z', observed_at)) * 1000 AS hour_start,
               CAST(round(unixepoch(observed_at, 'subsec') * 1000) AS INTEGER) AS at_ms
          FROM events
    )
    SELECT hour_start, min(at_ms), max(at_ms),
           count(*) FILTER (WHERE metric = 'typed'),
           count(*) FILTER (WHERE metric = 'issued'),
           count(*) FILTER (WHERE metric = 'answered'),
           count(*) FILTER (WHERE metric = 'prompted'),
           count(*) FILTER (WHERE metric = 'saved')
      FROM timed WHERE hour_start IS NOT NULL GROUP BY hour_start ORDER BY hour_start";

const WAITS: &str = "
    SELECT q.runtime_request_id, q.thread_id, r.run_id,
           CASE WHEN q.kind = 'user_input' THEN 'user_input'
                WHEN q.kind IN ('approval', 'command', 'file-read', 'file-change',
                                'mcp-elicitation', 'permission') THEN 'approval'
                ELSE 'unknown' END,
           q.status, json_type(q.payload_json, '$.answers') IS 'object', q.created_at, q.resolved_at
      FROM orchestration_v2_projection_runtime_requests q
      LEFT JOIN orchestration_v2_projection_provider_turns t
        ON t.provider_turn_id = q.provider_turn_id AND t.thread_id = q.thread_id
      LEFT JOIN orchestration_v2_projection_run_attempts a
        ON a.attempt_id = t.run_attempt_id AND a.thread_id = t.thread_id
       AND a.provider_thread_id = t.provider_thread_id
      LEFT JOIN orchestration_v2_projection_runs r
        ON r.run_id = a.run_id AND r.thread_id = a.thread_id
     ORDER BY q.runtime_request_id";

// T3 also writes the instance ID to runs.provider. Use the driver's own
// projection when linked, and only retain well-known default driver names from
// runs.provider when there is no provider thread (for example, a queued run).
const RUNS: &str = "
    WITH execution_models AS (
        SELECT a.run_id,
               CASE WHEN count(*) = 1 THEN max(
                    CASE WHEN (a.provider_turn_id IS NULL OR a.provider_turn_id = t.provider_turn_id)
                           AND json_type(t.payload_json, '$.model') = 'text'
                         THEN nullif(t.payload_json ->> '$.model', '') END) END AS model
          FROM orchestration_v2_projection_run_attempts a
          JOIN orchestration_v2_projection_provider_turns t
            ON t.run_attempt_id = a.attempt_id AND t.thread_id = a.thread_id
           AND t.provider_thread_id = a.provider_thread_id
          JOIN orchestration_v2_projection_runs r
            ON r.run_id = a.run_id AND r.thread_id = a.thread_id
           AND (r.provider_instance_id IS NULL OR r.provider_instance_id = a.provider_instance_id)
         WHERE json_type(t.payload_json, '$.promptDropped') IS NOT 'true'
         GROUP BY a.run_id
    )
    SELECT r.run_id, r.thread_id, r.ordinal,
           coalesce(p.driver, CASE WHEN r.provider IN (
               'antigravity', 'claude', 'codex', 'cursor', 'fx', 'kiro', 'muse',
               'opencode', 'opencode2', 'pi', 'acp') THEN r.provider ELSE 'unknown' END),
           r.provider_instance_id,
           CASE WHEN json_valid(p.payload_json) THEN
               CASE WHEN p.driver = 'codex'
                      AND json_extract(p.payload_json, '$.nativeThreadRef.driver') = 'codex'
                      AND json_extract(p.payload_json, '$.nativeThreadRef.strength') = 'strong'
                      AND json_type(p.payload_json, '$.nativeThreadRef.nativeId') = 'text'
                      AND length(trim(json_extract(p.payload_json, '$.nativeThreadRef.nativeId'), ' ' || char(9, 10, 13))) > 0
                    THEN json_extract(p.payload_json, '$.nativeThreadRef.nativeId') END
           END,
           r.status,
           CASE WHEN json_type(r.payload_json, '$.modelSelection.model') = 'text'
                THEN nullif(r.payload_json ->> '$.modelSelection.model', '') END,
           e.model, r.requested_at,
           CASE WHEN json_type(r.payload_json, '$.startedAt') = 'text'
                THEN r.payload_json ->> '$.startedAt' END,
           r.completed_at
      FROM orchestration_v2_projection_runs r
      LEFT JOIN orchestration_v2_projection_provider_threads p
        ON p.provider_thread_id = r.provider_thread_id AND p.thread_id = r.thread_id
       AND (r.provider_instance_id IS NULL OR p.provider_instance_id = r.provider_instance_id)
      LEFT JOIN execution_models e ON e.run_id = r.run_id
     ORDER BY r.run_id";

// Sort only source keys. Fetch the body by its primary key after each step so
// SQLite's sorter never has to collect message text.
const MESSAGE_KEYS: &str = "
    SELECT m.message_id
      FROM orchestration_v2_projection_messages m
     WHERE m.role = 'user'
       AND (instr(m.payload_json, '-- WB_MSG') > 0
            OR instr(coalesce(m.search_text, ''), '-- WB_MSG') > 0)
       AND json_type(m.payload_json, '$.notification') IS NULL
       AND json_type(m.payload_json, '$.delegatedCompletion') IS NULL
     ORDER BY unixepoch(m.created_at, 'subsec') DESC, m.message_id DESC";

pub(crate) fn read(path: &Path, home: Option<&Path>, use_local_git: bool) -> io::Result<Snapshot> {
    read_with_control(path, home, use_local_git, &ProgressControl::default())
}

pub(crate) fn read_with_control(
    path: &Path,
    home: Option<&Path>,
    use_local_git: bool,
    control: &ProgressControl,
) -> io::Result<Snapshot> {
    control.check()?;
    let mut snapshot = read_snapshot_with_control(path, control)
        .map_err(|error| source_error("T3 telemetry", error))?;
    if use_local_git {
        let mut repo_keys = HashMap::new();
        for thread in &mut snapshot.threads {
            control.check()?;
            if let Some(workspace) = thread.workspace_root.as_deref() {
                thread.repo_key = repo_keys
                    .entry(workspace)
                    .or_insert_with(|| match repo_id(workspace, home) {
                        Some(RepoId::Remote(id)) => id,
                        _ => UNKNOWN_REPO_KEY.to_owned(),
                    })
                    .clone();
            }
        }
    }
    if let Some(state) = env::var_os("AGENT_WORKBENCH_STATE_HOME")
        .filter(|path| !path.is_empty())
        .or_else(|| env::var_os("XDG_STATE_HOME").filter(|path| !path.is_empty()))
        .map(std::path::PathBuf::from)
        .or_else(|| crate::facts::env_home().map(|home| Path::new(&home).join(".local/state")))
    {
        snapshot.prompt_triage = read_prompt_triage_with_control(
            &state.join("agent-workbench/prompt-triage"),
            DateTime::<Utc>::from(SystemTime::now()),
            30,
            control,
        )?;
    }
    Ok(snapshot)
}

fn read_snapshot_with_control(
    path: &Path,
    control: &ProgressControl,
) -> rusqlite::Result<Snapshot> {
    let db = open_source(path)?;
    control.install_sqlite_progress(&db)?;
    let mut threads = rows(&db, THREADS, |row| {
        Ok(Thread {
            thread_id: row.get(0)?,
            project_id: row.get(1)?,
            parent_thread_id: row.get(2)?,
            root_thread_id: None,
            relationship_to_parent: row.get(3)?,
            repo_key: UNKNOWN_REPO_KEY.into(),
            project_title: row.get(4)?,
            workspace_root: row.get(5)?,
            created_at: required_time(row, 6)?,
            updated_at: required_time(row, 7)?,
        })
    })?;
    resolve_roots(&mut threads);
    let interactions = rows(&db, INTERACTIONS, |row| {
        Ok(InteractionHour {
            hour_start: row.get(0)?,
            first_at: row.get(1)?,
            latest_at: row.get(2)?,
            typed_messages: row.get(3)?,
            user_input_issued: row.get(4)?,
            user_input_answered: row.get(5)?,
            secret_prompts: row.get(6)?,
            secret_saved: row.get(7)?,
        })
    })?;
    let waits = rows(&db, WAITS, |row| {
        Ok(Wait {
            request_id: row.get(0)?,
            thread_id: row.get(1)?,
            run_id: row.get(2)?,
            kind: row.get(3)?,
            status: row.get(4)?,
            has_answers: row.get(5)?,
            issued_at: required_time(row, 6)?,
            resolved_at: optional_time(row, 7)?,
        })
    })?;
    let runs = rows(&db, RUNS, |row| {
        Ok(Run {
            run_id: row.get(0)?,
            thread_id: row.get(1)?,
            ordinal: row.get(2)?,
            provider: row.get(3)?,
            provider_instance_id: row.get(4)?,
            native_session_id: row.get(5)?,
            status: row.get(6)?,
            selected_model: row.get(7)?,
            executed_model: row.get(8)?,
            requested_at: required_time(row, 9)?,
            started_at: optional_time(row, 10)?,
            completed_at: optional_time(row, 11)?,
        })
    })?;
    let mut snapshot = Snapshot {
        threads,
        interactions,
        waits,
        runs,
        ..Snapshot::default()
    };
    read_messages_with_control(&db, &mut snapshot, MAX_WB_MESSAGES, control)?;
    Ok(snapshot)
}

#[cfg(test)]
fn read_messages(
    db: &Connection,
    snapshot: &mut Snapshot,
    message_cap: usize,
) -> rusqlite::Result<()> {
    read_messages_with_control(db, snapshot, message_cap, &ProgressControl::default())
}

fn read_messages_with_control(
    db: &Connection,
    snapshot: &mut Snapshot,
    message_cap: usize,
    control: &ProgressControl,
) -> rusqlite::Result<()> {
    let mut keys = db.prepare(MESSAGE_KEYS)?;
    let mut keys = keys.query([])?;
    let mut by_id = db.prepare(&format!(
        "SELECT {MESSAGE_COLUMNS} FROM orchestration_v2_projection_messages m WHERE m.message_id = ?1"
    ))?;
    let mut closed = HashSet::new();
    let mut open_tasks = Vec::new();
    let mut recent = Vec::new();
    while let Some(key) = keys.next()? {
        control.check_sqlite()?;
        let id = crate::t3_extractors::text(key, 0)?;
        let mut rows = by_id.query([id])?;
        let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let message = MessageContext::read(row)?;
        if !message.valid_ids() {
            continue;
        }
        if snapshot.eta_extracts.len() < MAX_ETA_EXTRACTS
            && let Some(eta) = EtaExtractor.join(&message)
        {
            snapshot.eta_extracts.push(eta);
        }
        let Some(footer) = t3_wb_msg::parse(message.body) else {
            continue;
        };
        // The first result with an exact re closes the opening task. Walk
        // newest first so those result references precede the task.
        if open_tasks.len() < message_cap
            && footer.kind == "result"
            && let Some(reference) = footer.re
        {
            closed.insert(reference.to_owned());
        }
        let open = footer.kind == "task" && footer.id.is_none_or(|id| !closed.remove(id));
        let destination = if open && open_tasks.len() < message_cap {
            &mut open_tasks
        } else if recent.len() < message_cap {
            &mut recent
        } else {
            continue;
        };
        let sender = |index| {
            row.get_ref(index)
                .ok()?
                .as_str_or_null()
                .ok()?
                .filter(|id| valid_token(id))
        };
        destination.push(WbMessage {
            message_id: message.message_id.to_owned(),
            thread_id: message.thread_id.to_owned(),
            observed_at: message.observed_at,
            kind: footer.kind.to_owned(),
            wb_id: footer.id.map(str::to_owned),
            re: footer.re.map(str::to_owned),
            from_env: footer.from_env.map(str::to_owned),
            from_thread: footer.from_thread.map(str::to_owned),
            sender_thread_id: sender(4)
                .or_else(|| sender(5))
                .or_else(|| t3_wb_msg::preamble_sender(message.body))
                .or(footer.from_thread)
                .map(str::to_owned),
            footer_sent_at: footer.sent,
            eta_at: footer.eta,
            goal_id: footer.goal.map(str::to_owned),
        });
    }
    recent.truncate(message_cap - open_tasks.len());
    open_tasks.extend(recent);
    open_tasks.sort_unstable_by(|a, b| {
        (b.observed_at, &b.message_id).cmp(&(a.observed_at, &a.message_id))
    });
    snapshot.wb_messages = open_tasks;
    Ok(())
}

#[derive(Deserialize)]
struct TriageAuditRow {
    time: String,
    message_id: Option<String>,
    sender_thread_id: Option<String>,
    action: String,
    reason: Option<String>,
}

/// Read the UTC-dated, metadata-only AWB prompt triage audit files.
pub fn read_prompt_triage(dir: &Path, now: DateTime<Utc>, days: u64) -> Vec<PromptTriageEntry> {
    read_prompt_triage_with_control(dir, now, days, &ProgressControl::default())
        .expect("default progress control cannot cancel")
}

fn read_prompt_triage_with_control(
    dir: &Path,
    now: DateTime<Utc>,
    days: u64,
    control: &ProgressControl,
) -> io::Result<Vec<PromptTriageEntry>> {
    const MAX_LINE_BYTES: u64 = 4096;
    const MAX_FILE_BYTES: u64 = 6 * 1024 * 1024;
    if !std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(Vec::new());
    }
    let mut newest = BTreeMap::new();
    let mut sequence = 0_u64;
    for days_ago in 0..days {
        control.check()?;
        let Some(date) = now.date_naive().checked_sub_days(Days::new(days_ago)) else {
            break;
        };
        let path = dir.join(format!("{date}.jsonl"));
        let Ok(file) = open_regular(&path) else {
            continue;
        };
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        if metadata.len() > MAX_FILE_BYTES {
            continue;
        }
        let mut reader = BufReader::new(file.take(metadata.len()));
        let mut line = Vec::new();
        for index in 0_u64.. {
            if index.is_multiple_of(256) {
                control.check()?;
            }
            line.clear();
            let Ok(count) = reader
                .by_ref()
                .take(MAX_LINE_BYTES)
                .read_until(b'\n', &mut line)
            else {
                break;
            };
            if count == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                // Skip an oversized record or a partial append.
                if reader.skip_until(b'\n').is_err() {
                    break;
                }
                continue;
            }
            let Ok(row) = serde_json::from_slice::<TriageAuditRow>(&line) else {
                continue;
            };
            let Ok(time) = DateTime::parse_from_rfc3339(&row.time) else {
                continue;
            };
            if time.to_utc().date_naive() != date || time > now {
                continue;
            }
            let entry = PromptTriageEntry {
                observed_at: time.timestamp_millis(),
                message_id: row.message_id,
                sender_thread_id: row.sender_thread_id,
                action: row.action,
                reason: row.reason,
            };
            if entry.is_valid() {
                newest.insert((entry.observed_at, sequence), entry);
                sequence += 1;
                if newest.len() > MAX_PROMPT_TRIAGE {
                    newest.pop_first();
                }
            }
        }
        if newest.len() == MAX_PROMPT_TRIAGE {
            break;
        }
    }
    Ok(newest.into_values().rev().collect())
}

fn resolve_roots(threads: &mut [Thread]) {
    let by_id: HashMap<_, _> = threads
        .iter()
        .map(|thread| (thread.thread_id.as_str(), thread))
        .collect();
    let mut roots = HashMap::with_capacity(threads.len());
    let mut path = Vec::new();
    for &thread_id in by_id.keys() {
        let mut current = thread_id;
        let root = loop {
            if let Some(&root) = roots.get(current) {
                break root;
            }
            let Some(thread) = by_id.get(current) else {
                break None;
            };
            if !thread.is_subagent() {
                break Some(current);
            }
            let Some(parent) = thread.parent_thread_id.as_deref() else {
                break None;
            };
            // A second visit before this walk completes is a cycle.
            roots.insert(current, None);
            path.push(current);
            current = parent;
        };
        roots.insert(thread_id, root);
        for id in path.drain(..) {
            roots.insert(id, root);
        }
    }
    let resolved: Vec<_> = threads
        .iter()
        .map(|thread| roots[thread.thread_id.as_str()].map(str::to_owned))
        .collect();
    for (thread, root) in threads.iter_mut().zip(resolved) {
        thread.root_thread_id = root;
    }
}

pub(crate) fn open_source(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA busy_timeout=3000; BEGIN DEFERRED",
    )?;
    Ok(db)
}

pub(crate) fn source_error(source: &str, error: rusqlite::Error) -> io::Error {
    // SQLite errors can include source paths or payload-derived values.
    let code = error.sqlite_error_code();
    if code == Some(rusqlite::ErrorCode::OperationInterrupted) {
        return io::Error::new(io::ErrorKind::Interrupted, format!("{source} cancelled"));
    }
    io::Error::other(format!("{source} read refused ({code:?})"))
}

fn rows<T>(
    db: &Connection,
    sql: &str,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    db.prepare(sql)?.query_map([], map)?.collect()
}

fn optional_time(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<i64>> {
    Ok(row
        .get::<_, Option<String>>(column)?
        .as_deref()
        .and_then(|value| {
            chrono::DateTime::parse_from_rfc3339(value)
                .ok()
                .map(|time| time.timestamp_millis())
        }))
}

pub(crate) fn required_time(row: &Row<'_>, column: usize) -> rusqlite::Result<i64> {
    optional_time(row, column)?.ok_or(rusqlite::Error::InvalidQuery)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, time::SystemTime};

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("semon-t3-{}-{nonce}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn retains_open_tasks_before_recent_rows() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-telemetry.sql"
        ))
        .unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES
                ('wb-open', 'thread-codex', 'user', '2026-12-01T05:00:00Z', '{}', ?1)",
            ["[T3 Code: the agent in T3 thread \"preamble-sender\" sent this message, not the user.]\n\n-- WB_MSG kind=task id=wb:open from=env/footer-sender"],
        ).unwrap();
        let mut snapshot = Snapshot::default();
        read_messages(&db, &mut snapshot, 2).unwrap();
        assert_eq!(
            snapshot
                .wb_messages
                .iter()
                .map(|row| row.message_id.as_str())
                .collect::<Vec<_>>(),
            ["wb-result", "wb-open"]
        );
        assert_eq!(
            snapshot.wb_messages[1].sender_thread_id.as_deref(),
            Some("preamble-sender")
        );
    }

    #[test]
    fn prompt_triage_reads_only_recent_regular_audits() {
        let scratch = Scratch::new();
        let date = "2026-12-01";
        let now = DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
            .unwrap()
            .to_utc();
        let row = r#"{"time":"2026-12-01T08:00:00.123Z","message_id":"wb:1","sender_thread_id":"thread-1","action":"keep","reason":"protected-kind","latency_ms":1,"unrelated":"PRIVATE_FIXTURE_BODY"}"#;
        let drop_candidate =
            r#"{"time":"2026-12-01T09:00:00Z","action":"drop-candidate","reason":null}"#;
        let oversized = " ".repeat(4096);
        fs::write(
            scratch.0.join(format!("{date}.jsonl")),
            format!("{oversized}\n{row}\n{drop_candidate}\n{row}"),
        )
        .unwrap();
        fs::write(scratch.0.join("2026-11-01.jsonl"), format!("{row}\n")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            scratch.0.join(format!("{date}.jsonl")),
            scratch.0.join("2026-11-30.jsonl"),
        )
        .unwrap();
        let rows = read_prompt_triage(&scratch.0, now, 30);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].action, "drop-candidate");
        assert_eq!(rows[1].message_id.as_deref(), Some("wb:1"));
        assert_eq!(rows[1].observed_at, 1796112000123);
        assert!(!format!("{rows:?}").contains("PRIVATE_FIXTURE_BODY"));
    }

    #[test]
    fn reads_only_metadata_from_a_consistent_wal_snapshot() {
        let scratch = Scratch::new();
        let path = scratch.0.join("t3.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")
            .unwrap();
        writer
            .execute_batch(include_str!(
                "../../../tests/fixtures/compatibility/t3-telemetry.sql"
            ))
            .unwrap();

        let source = open_source(&path).unwrap();
        for (pragma, expected) in [
            ("trusted_schema", 0),
            ("query_only", 1),
            ("busy_timeout", 3000),
        ] {
            let value = source
                .pragma_query_value(None, pragma, |row| row.get::<_, i64>(0))
                .unwrap();
            assert_eq!(value, expected, "{pragma}");
        }
        let count = |db: &Connection| {
            db.query_row(
                "SELECT count(*) FROM orchestration_v2_projection_runs",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(count(&source), 13);
        let delete = "DELETE FROM orchestration_v2_projection_runs WHERE run_id = 'run-queued'";
        assert!(source.execute(delete, []).is_err());
        writer.execute(delete, []).unwrap();
        assert_eq!(count(&source), 13);

        let snapshot = read(&path, None, false).unwrap();
        assert_eq!(snapshot.runs.len(), 12);
        assert_eq!(snapshot.waits.len(), 8);
        assert_eq!(snapshot.interactions.len(), 4);
        assert!(!format!("{snapshot:?}").contains("PRIVATE_FIXTURE_BODY"));
        assert_eq!(snapshot.wb_messages.len(), 2);
        let result = &snapshot.wb_messages[0];
        assert_eq!(result.message_id, "wb-result");
        assert_eq!(result.re.as_deref(), Some("wb:1"));
        assert_eq!(result.sender_thread_id.as_deref(), Some("linked-sender"));
        assert_eq!(result.goal_id, None);
        let task = &snapshot.wb_messages[1];
        assert_eq!(task.sender_thread_id.as_deref(), Some("sql-sender"));
        assert_eq!(task.goal_id.as_deref(), Some("weekly-1"));
        assert_eq!(snapshot.eta_extracts.len(), 1);
        assert_eq!(
            snapshot.eta_extracts[0].method,
            "absolute_preferred_mismatch"
        );
        let hour = &snapshot.interactions[1];
        assert_eq!(hour.hour_start, 1_796_083_200_000);
        assert_eq!(hour.first_at, 1_796_083_500_125);
        assert_eq!(
            (
                hour.typed_messages,
                hour.user_input_issued,
                hour.user_input_answered
            ),
            (2, 3, 0)
        );
        assert_eq!(snapshot.waits[0].run_id.as_deref(), Some("run-claude"));
        assert_eq!(snapshot.waits[0].kind, "approval");
        assert_eq!(
            snapshot.runs[2].executed_model.as_deref(),
            Some("fixture-codex-executed")
        );
        let native_session_id = |run_id: &str| {
            snapshot
                .runs
                .iter()
                .find(|run| run.run_id == run_id)
                .unwrap()
                .native_session_id
                .as_deref()
        };
        assert_eq!(
            native_session_id("run-codex"),
            Some("00000000-0000-4000-8000-000000000002")
        );
        for run_id in [
            "run-ag",
            "run-claude",
            "run-custom",
            "run-empty",
            "run-invalid",
            "run-mismatch",
            "run-null",
            "run-number",
            "run-object",
            "run-weak",
            "run-whitespace",
        ] {
            assert_eq!(native_session_id(run_id), None, "{run_id}");
        }
        assert!(snapshot.runs[1].executed_model.is_none());
        assert!(snapshot.runs[0].executed_model.is_none());
    }

    #[test]
    fn resolves_local_git_origins_and_stops_at_explicit_forks() {
        let scratch = Scratch::new();
        let workspace = scratch.0.join("repo");
        let git = workspace.join(".git");
        fs::create_dir_all(&git).unwrap();
        fs::write(
            git.join("config"),
            "[remote \"origin\"]\nurl = git@github.com:fixture/example.git\n",
        )
        .unwrap();

        let path = scratch.0.join("t3.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(include_str!(
                "../../../tests/fixtures/compatibility/t3-telemetry.sql"
            ))
            .unwrap();
        writer
            .execute(
                "INSERT INTO projection_projects VALUES ('project-local', 'Local project', ?)",
                [workspace.to_str().unwrap()],
            )
            .unwrap();
        writer
            .execute_batch(
                r#"UPDATE orchestration_v2_projection_threads
                    SET project_id = 'project-local',
                        payload_json = '{"lineage":{"parentThreadId":"thread-codex","relationshipToParent":"fork"}}'
                  WHERE thread_id = 'thread-claude';"#,
            )
            .unwrap();

        let local = read(&path, Some(&scratch.0), true).unwrap();
        let fork = local
            .threads
            .iter()
            .find(|t| t.thread_id == "thread-claude")
            .unwrap();
        assert_eq!(fork.repo_key, "github.com/fixture/example");
        assert!(!fork.is_subagent());
        assert_eq!(fork.root_thread_id.as_deref(), Some("thread-claude"));
        let child = local
            .threads
            .iter()
            .find(|t| t.thread_id == "thread-ag")
            .unwrap();
        assert!(child.is_subagent());
        assert_eq!(child.root_thread_id.as_deref(), Some("thread-claude"));
        assert_eq!(child.workspace_root.as_deref(), Some("/fixture/workspace"));
        assert_eq!(child.repo_key, UNKNOWN_REPO_KEY);

        let recorded = read(&path, None, false).unwrap();
        assert!(
            recorded
                .threads
                .iter()
                .all(|t| t.repo_key == UNKNOWN_REPO_KEY)
        );
    }

    #[test]
    fn refuses_missing_or_symlinked_sources() {
        let scratch = Scratch::new();
        let missing = scratch.0.join("missing.sqlite");
        assert!(read(&missing, None, false).is_err());
        assert!(!missing.exists());
        #[cfg(unix)]
        {
            let target = scratch.0.join("target.sqlite");
            Connection::open(&target)
                .unwrap()
                .execute_batch("CREATE TABLE example (id INTEGER)")
                .unwrap();
            let link = scratch.0.join("linked.sqlite");
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(open_source(&link).is_err());
        }
    }
}
