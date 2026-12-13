//! Metadata-only reads from one T3 orchestration projection snapshot.

use std::{
    collections::{BTreeMap, HashMap},
    env,
    io::{self, BufRead, BufReader, Read},
    path::Path,
    time::SystemTime,
};

use chrono::{DateTime, Days, Utc};
use rusqlite::{Connection, OpenFlags, Params, Row, params};
use semon_asi::input::UNKNOWN_REPO_KEY;
use semon_asi::projection::t3::{
    EtaExtract, InteractionHour, MAX_ETA_EXTRACTS, MAX_PROMPT_TRIAGE, MAX_WB_MESSAGES,
    PromptTriageEntry, Run, Snapshot, Thread, Wait, WbMessage, valid_token,
};
use serde::{Deserialize, Serialize};

use crate::{
    ProgressControl,
    facts::RepoId,
    repo::repo_id,
    t3_extractors::{Extractor, MessageContext, eta::EtaExtractor, open_regular},
    t3_wb_msg,
};

mod lineage;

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
        SELECT 'issued', created_at FROM orchestration_v2_projection_runtime_requests
         WHERE kind = 'user_input'
        UNION ALL
        SELECT 'answered', resolved_at FROM orchestration_v2_projection_runtime_requests
         WHERE kind = 'user_input' AND status = 'resolved'
           AND json_type(payload_json, '$.answers') = 'object'
    ), timed AS (
        SELECT metric, unixepoch(strftime('%Y-%m-%dT%H:00:00Z', observed_at)) * 1000 AS hour_start,
               CAST(round(unixepoch(observed_at, 'subsec') * 1000) AS INTEGER) AS at_ms
          FROM events
    )
    SELECT hour_start, min(at_ms), max(at_ms),
           count(*) FILTER (WHERE metric = 'issued'),
           count(*) FILTER (WHERE metric = 'answered')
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
    WITH selected_ids(id) AS (
        SELECT rowid FROM orchestration_v2_projection_runs WHERE rowid > ?1
        UNION
        SELECT CAST(value AS INTEGER) FROM json_each(?2)
        UNION
        SELECT r.rowid
          FROM orchestration_v2_projection_provider_turns t
          CROSS JOIN orchestration_v2_projection_run_attempts a
          CROSS JOIN orchestration_v2_projection_runs r
         WHERE t.rowid > ?3 AND a.attempt_id = t.run_attempt_id
           AND a.thread_id = t.thread_id AND a.provider_thread_id = t.provider_thread_id
           AND r.run_id = a.run_id AND r.thread_id = a.thread_id
           AND (r.provider_instance_id IS NULL OR r.provider_instance_id = a.provider_instance_id)
    ), selected AS MATERIALIZED (
        SELECT r.rowid AS source_rowid, r.*
          FROM selected_ids ids
          CROSS JOIN orchestration_v2_projection_runs r ON r.rowid = ids.id
    ), execution_models AS (
        SELECT r.source_rowid,
               CASE WHEN count(*) = 1 THEN max(
                    CASE WHEN (a.provider_turn_id IS NULL OR a.provider_turn_id = t.provider_turn_id)
                           AND json_type(t.payload_json, '$.model') = 'text'
                         THEN nullif(t.payload_json ->> '$.model', '') END) END AS model
          FROM selected r
          CROSS JOIN orchestration_v2_projection_run_attempts a
          CROSS JOIN orchestration_v2_projection_provider_turns t
         WHERE a.run_id = r.run_id AND a.thread_id = r.thread_id
           AND (r.provider_instance_id IS NULL OR r.provider_instance_id = a.provider_instance_id)
           AND t.run_attempt_id = a.attempt_id AND t.thread_id = a.thread_id
           AND t.provider_thread_id = a.provider_thread_id
           AND json_type(t.payload_json, '$.promptDropped') IS NOT 'true'
         GROUP BY r.source_rowid
    )
    SELECT r.run_id, r.thread_id, r.ordinal,
           coalesce(p.driver, CASE WHEN r.provider IN (
               'antigravity', 'claude', 'claudeAgent', 'codex', 'cursor', 'fx', 'kiro', 'muse',
               'opencode', 'opencode2', 'pi', 'acp') THEN r.provider ELSE 'unknown' END),
           r.provider_instance_id,
           CASE WHEN json_valid(p.payload_json) THEN
               CASE WHEN p.driver IN ('codex', 'claude', 'claudeAgent')
                      AND json_extract(p.payload_json, '$.nativeThreadRef.driver') = p.driver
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
           r.completed_at, r.source_rowid
      FROM selected r
      LEFT JOIN orchestration_v2_projection_provider_threads p
        ON p.provider_thread_id = r.provider_thread_id AND p.thread_id = r.thread_id
       AND (r.provider_instance_id IS NULL OR p.provider_instance_id = r.provider_instance_id)
      LEFT JOIN execution_models e ON e.source_rowid = r.source_rowid
     ORDER BY r.run_id";

// A single rowid range supplies both typed-message counts and WB metadata.
const MESSAGES: &str = "
    SELECT m.message_id, m.thread_id, m.created_at,
           CASE WHEN (instr(m.payload_json, '-- WB_MSG') > 0
                       OR instr(coalesce(m.search_text, ''), '-- WB_MSG') > 0)
                     AND json_type(m.payload_json, '$.notification') IS NULL
                     AND json_type(m.payload_json, '$.delegatedCompletion') IS NULL
                THEN coalesce(
                    CASE WHEN json_type(m.payload_json, '$.text') = 'text'
                         THEN nullif(m.payload_json ->> '$.text', '') END,
                    m.search_text, ''
                ) END,
           CASE WHEN json_type(m.payload_json, '$.senderThreadId') = 'text'
                THEN m.payload_json ->> '$.senderThreadId' END,
           CASE WHEN json_type(m.payload_json, '$.linkedSender.threadId') = 'text'
                THEN m.payload_json ->> '$.linkedSender.threadId' END,
           m.rowid,
           CASE WHEN json_extract(m.payload_json, '$.createdBy') = 'user'
                     AND json_extract(m.payload_json, '$.creationSource') IN ('web', 'mobile', 'desktop')
                     AND json_type(m.payload_json, '$.notification') IS NULL
                THEN CAST(round(unixepoch(m.created_at, 'subsec') * 1000) AS INTEGER) END
      FROM orchestration_v2_projection_messages m
     WHERE m.rowid > ?1 AND m.role = 'user'
     ORDER BY m.rowid";

const SECRET_ITEMS: &str = "
    WITH selected(id) AS (
        SELECT rowid FROM orchestration_v2_projection_turn_items WHERE rowid > ?1
        UNION
        SELECT CAST(value AS INTEGER) FROM json_each(?2)
    )
    SELECT t.rowid, CAST(round(unixepoch(t.payload_json ->> '$.startedAt', 'subsec') * 1000) AS INTEGER),
           CASE WHEN t.payload_json ->> '$.secretStatus' = 'saved'
                THEN CAST(round(unixepoch(t.payload_json ->> '$.completedAt', 'subsec') * 1000) AS INTEGER) END,
           t.payload_json ->> '$.completedAt' IS NULL
      FROM selected
      CROSS JOIN orchestration_v2_projection_turn_items t ON t.rowid = selected.id
     WHERE t.type = 'secret_request'";

const OVERLAP: i64 = 2_000;
const MIN_INCREMENTAL_ROWS: i64 = 5_000;
const HOUR_MS: i64 = 3_600_000;
pub(crate) const CURSOR_FILE: &str = "local-t3-cursor.json.zst";
const CURSOR_VERSION: u32 = 2;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Watermark {
    max: i64,
    count: i64,
}

impl Watermark {
    fn read(db: &Connection, table: &str) -> rusqlite::Result<Self> {
        let max = db
            .query_row(&format!("SELECT max(rowid) FROM {table}"), [], |row| {
                row.get::<_, Option<i64>>(0)
            })?
            .unwrap_or(i64::MIN);
        let count = db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })?;
        Ok(Self { max, count })
    }

    fn follows(self, previous: Self) -> bool {
        self.max >= previous.max && self.count >= previous.count
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
struct DatabaseIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    schema: i64,
}

impl DatabaseIdentity {
    fn read(db: &Connection, path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let schema = db
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .map_err(|error| source_error("T3 telemetry", error))?;
        Ok(Self {
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
            schema,
        })
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct SourceState {
    identity: DatabaseIdentity,
    messages: Watermark,
    turn_items: Watermark,
    runs: Watermark,
    provider_turns: Watermark,
}

impl SourceState {
    fn read(db: &Connection, identity: DatabaseIdentity) -> rusqlite::Result<Self> {
        Ok(Self {
            identity,
            messages: Watermark::read(db, "orchestration_v2_projection_messages")?,
            turn_items: Watermark::read(db, "orchestration_v2_projection_turn_items")?,
            runs: Watermark::read(db, "orchestration_v2_projection_runs")?,
            provider_turns: Watermark::read(db, "orchestration_v2_projection_provider_turns")?,
        })
    }

    fn follows(self, previous: Self) -> bool {
        cfg!(unix)
            && self.identity == previous.identity
            && self.messages.max > MIN_INCREMENTAL_ROWS
            && previous.messages.max > MIN_INCREMENTAL_ROWS
            && self.messages.follows(previous.messages)
            && self.turn_items.follows(previous.turn_items)
            && self.runs.follows(previous.runs)
            && self.provider_turns.follows(previous.provider_turns)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct MessageMeta {
    wb: Option<WbMessage>,
    eta: Option<EtaExtract>,
}

#[derive(Deserialize, Serialize)]
struct SecretItem {
    prompted: Option<i64>,
    saved: Option<i64>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Cursor {
    #[serde(default)]
    version: u32,
    source: Option<SourceState>,
    sealed_message_rowid: i64,
    sealed_hours: BTreeMap<i64, InteractionHour>,
    messages: BTreeMap<i64, MessageMeta>,
    secret_items: BTreeMap<i64, SecretItem>,
    unresolved_secret_rowids: Vec<i64>,
    runs: BTreeMap<i64, Run>,
    active_run_rowids: Vec<i64>,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            version: CURSOR_VERSION,
            source: None,
            sealed_message_rowid: i64::MIN,
            sealed_hours: BTreeMap::new(),
            messages: BTreeMap::new(),
            secret_items: BTreeMap::new(),
            unresolved_secret_rowids: Vec::new(),
            runs: BTreeMap::new(),
            active_run_rowids: Vec::new(),
        }
    }
}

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
    let db = open_source(path).map_err(|error| source_error("T3 telemetry", error))?;
    control
        .install_sqlite_progress(&db)
        .map_err(|error| source_error("T3 telemetry", error))?;
    let (mut snapshot, _) = read_snapshot(&db, Cursor::default(), None, control)
        .map_err(|error| source_error("T3 telemetry", error))?;
    complete_snapshot(
        &mut snapshot,
        home,
        use_local_git,
        control,
        30,
        MAX_PROMPT_TRIAGE,
    )?;
    limit_wire_messages(&mut snapshot, MAX_WB_MESSAGES);
    Ok(snapshot)
}

pub(crate) fn read_with_cursor_and_control(
    path: &Path,
    home: Option<&Path>,
    use_local_git: bool,
    root: &Path,
    control: &ProgressControl,
) -> io::Result<(Snapshot, Cursor)> {
    control.check()?;
    let db = open_source(path).map_err(|error| source_error("T3 telemetry", error))?;
    control
        .install_sqlite_progress(&db)
        .map_err(|error| source_error("T3 telemetry", error))?;
    let identity = DatabaseIdentity::read(&db, path)?;
    let state =
        SourceState::read(&db, identity).map_err(|error| source_error("T3 telemetry", error))?;
    let cursor: Option<Cursor> = crate::t3_sidecar::read_compressed(&root.join(CURSOR_FILE))?;
    let cursor = cursor
        .filter(|cursor| cursor.version == CURSOR_VERSION)
        .filter(|cursor| {
            cursor.source.is_some_and(|source| {
                state.follows(source)
                    && cursor.sealed_message_rowid == source.messages.max.saturating_sub(OVERLAP)
            })
        })
        .unwrap_or_default();
    let (mut snapshot, cursor) = read_snapshot(&db, cursor, Some(state), control)
        .map_err(|error| source_error("T3 telemetry", error))?;
    complete_snapshot(
        &mut snapshot,
        home,
        use_local_git,
        control,
        crate::t3_sidecar::RETAIN_DAYS as u64,
        usize::MAX,
    )?;
    Ok((snapshot, cursor))
}

fn complete_snapshot(
    snapshot: &mut Snapshot,
    home: Option<&Path>,
    use_local_git: bool,
    control: &ProgressControl,
    triage_days: u64,
    triage_cap: usize,
) -> io::Result<()> {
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
            triage_days,
            triage_cap,
            control,
        )?;
    }
    Ok(())
}

fn read_snapshot(
    db: &Connection,
    mut cursor: Cursor,
    state: Option<SourceState>,
    control: &ProgressControl,
) -> rusqlite::Result<(Snapshot, Cursor)> {
    let mut threads = rows(db, THREADS, [], |row| {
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
    let mut interactions: BTreeMap<_, _> = rows(db, INTERACTIONS, [], |row| {
        let hour = InteractionHour {
            hour_start: row.get(0)?,
            first_at: row.get(1)?,
            latest_at: row.get(2)?,
            typed_messages: 0,
            user_input_issued: row.get(3)?,
            user_input_answered: row.get(4)?,
            secret_prompts: 0,
            secret_saved: 0,
        };
        Ok((hour.hour_start, hour))
    })?
    .into_iter()
    .collect();
    let waits = rows(db, WAITS, [], |row| {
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
    refresh_runs(db, &mut cursor, control)?;
    refresh_secrets(db, &mut cursor, control)?;
    for item in cursor.secret_items.values() {
        control.check_sqlite()?;
        if let Some(time) = item.prompted {
            hour_at(&mut interactions, time).secret_prompts += 1;
        }
        if let Some(time) = item.saved {
            hour_at(&mut interactions, time).secret_saved += 1;
        }
    }
    let seal = state.map_or(i64::MIN, |source| {
        source.messages.max.saturating_sub(OVERLAP)
    });
    let tail_hours = refresh_messages(db, &mut cursor, seal, control)?;
    for hour in cursor.sealed_hours.values().chain(tail_hours.values()) {
        let aggregate = hour_at(&mut interactions, hour.first_at);
        aggregate.latest_at = aggregate.latest_at.max(hour.latest_at);
        aggregate.typed_messages += hour.typed_messages;
    }
    let mut runs: Vec<_> = cursor.runs.values().cloned().collect();
    runs.sort_unstable_by(|a, b| a.run_id.cmp(&b.run_id));
    let lineage = lineage::read(db, &threads, &runs, control)?;
    let (wb_messages, eta_extracts) = all_messages(&cursor);
    let snapshot = Snapshot {
        threads,
        interactions: interactions.into_values().collect(),
        waits,
        runs,
        lineage,
        wb_messages,
        eta_extracts,
        ..Snapshot::default()
    };
    cursor.source = state;
    Ok((snapshot, cursor))
}

fn hour_at(hours: &mut BTreeMap<i64, InteractionHour>, time: i64) -> &mut InteractionHour {
    let start = time.div_euclid(HOUR_MS) * HOUR_MS;
    let hour = hours.entry(start).or_insert(InteractionHour {
        hour_start: start,
        first_at: time,
        latest_at: time,
        typed_messages: 0,
        user_input_issued: 0,
        user_input_answered: 0,
        secret_prompts: 0,
        secret_saved: 0,
    });
    hour.first_at = hour.first_at.min(time);
    hour.latest_at = hour.latest_at.max(time);
    hour
}

fn ids_json(ids: &[i64]) -> rusqlite::Result<String> {
    serde_json::to_string(ids)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn refresh_runs(
    db: &Connection,
    cursor: &mut Cursor,
    control: &ProgressControl,
) -> rusqlite::Result<()> {
    let max_run = cursor.source.map_or(i64::MIN, |source| source.runs.max);
    let max_turn = cursor
        .source
        .map_or(i64::MAX, |source| source.provider_turns.max);
    let active = ids_json(&cursor.active_run_rowids)?;
    let mut query = db.prepare(RUNS)?;
    let mut rows = query.query(params![max_run, active, max_turn])?;
    for id in cursor.active_run_rowids.drain(..) {
        cursor.runs.remove(&id);
    }
    while let Some(row) = rows.next()? {
        control.check_sqlite()?;
        let run = Run {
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
        };
        let id = row.get(12)?;
        if !matches!(
            run.status.as_str(),
            "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back"
        ) {
            cursor.active_run_rowids.push(id);
        }
        cursor.runs.insert(id, run);
    }
    cursor.active_run_rowids.sort_unstable();
    Ok(())
}

fn refresh_secrets(
    db: &Connection,
    cursor: &mut Cursor,
    control: &ProgressControl,
) -> rusqlite::Result<()> {
    let max = cursor
        .source
        .map_or(i64::MIN, |source| source.turn_items.max);
    let unresolved = ids_json(&cursor.unresolved_secret_rowids)?;
    let mut query = db.prepare(SECRET_ITEMS)?;
    let mut rows = query.query(params![max, unresolved])?;
    for id in cursor.unresolved_secret_rowids.drain(..) {
        cursor.secret_items.remove(&id);
    }
    while let Some(row) = rows.next()? {
        control.check_sqlite()?;
        let id = row.get(0)?;
        if row.get(3)? {
            cursor.unresolved_secret_rowids.push(id);
        }
        cursor.secret_items.insert(
            id,
            SecretItem {
                prompted: row.get(1)?,
                saved: row.get(2)?,
            },
        );
    }
    cursor.unresolved_secret_rowids.sort_unstable();
    Ok(())
}

fn refresh_messages(
    db: &Connection,
    cursor: &mut Cursor,
    seal: i64,
    control: &ProgressControl,
) -> rusqlite::Result<BTreeMap<i64, InteractionHour>> {
    if let Some(tail_start) = cursor.sealed_message_rowid.checked_add(1) {
        drop(cursor.messages.split_off(&tail_start));
    }
    let mut tail_hours = BTreeMap::new();
    let mut query = db.prepare(MESSAGES)?;
    let mut rows = query.query([cursor.sealed_message_rowid])?;
    while let Some(row) = rows.next()? {
        control.check_sqlite()?;
        let rowid = row.get(6)?;
        if let Some(time) = row.get(7)? {
            let hours = if rowid <= seal {
                &mut cursor.sealed_hours
            } else {
                &mut tail_hours
            };
            hour_at(hours, time).typed_messages += 1;
        }
        if !matches!(row.get_ref(3)?, rusqlite::types::ValueRef::Null) {
            let message = MessageContext::read(row)?;
            if message.valid_ids() {
                let eta = EtaExtractor.join(&message);
                let wb = wb_message(row, &message);
                if wb.is_some() || eta.is_some() {
                    cursor.messages.insert(rowid, MessageMeta { wb, eta });
                }
            }
        }
    }
    cursor.sealed_message_rowid = seal;
    Ok(tail_hours)
}

fn wb_message(row: &Row<'_>, message: &MessageContext<'_>) -> Option<WbMessage> {
    let footer = t3_wb_msg::parse(message.body)?;
    let sender = |index| {
        row.get_ref(index)
            .ok()?
            .as_str_or_null()
            .ok()?
            .filter(|id| valid_token(id))
    };
    Some(WbMessage {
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
    })
}

fn all_messages(cursor: &Cursor) -> (Vec<WbMessage>, Vec<EtaExtract>) {
    let mut wb: Vec<_> = cursor
        .messages
        .values()
        .filter_map(|row| row.wb.clone())
        .collect();
    let mut eta: Vec<_> = cursor
        .messages
        .values()
        .filter_map(|row| row.eta.clone())
        .collect();
    wb.sort_unstable_by(|a, b| (b.observed_at, &b.message_id).cmp(&(a.observed_at, &a.message_id)));
    eta.sort_unstable_by(|a, b| {
        (b.observed_at, &b.message_id).cmp(&(a.observed_at, &a.message_id))
    });
    (wb, eta)
}

fn limit_wire_messages(snapshot: &mut Snapshot, limit: usize) {
    let protected = crate::t3_sidecar::open_message_ids(&snapshot.wb_messages);
    if snapshot.wb_messages.len() > limit {
        // Select open work first, then restore the normal reverse-time ordering.
        snapshot
            .wb_messages
            .sort_by_key(|row| !protected.contains(&row.message_id));
        snapshot.wb_messages.truncate(limit);
        snapshot.wb_messages.sort_unstable_by(|a, b| {
            (b.observed_at, &b.message_id).cmp(&(a.observed_at, &a.message_id))
        });
    }
    if snapshot.eta_extracts.len() > MAX_ETA_EXTRACTS {
        snapshot
            .eta_extracts
            .sort_by_key(|row| !protected.contains(&row.message_id));
        snapshot.eta_extracts.truncate(MAX_ETA_EXTRACTS);
        snapshot.eta_extracts.sort_unstable_by(|a, b| {
            (b.observed_at, &b.message_id).cmp(&(a.observed_at, &a.message_id))
        });
    }
}

#[cfg(test)]
fn read_messages(
    db: &Connection,
    snapshot: &mut Snapshot,
    message_cap: usize,
) -> rusqlite::Result<()> {
    let mut cursor = Cursor::default();
    refresh_messages(db, &mut cursor, i64::MIN, &ProgressControl::default())?;
    (snapshot.wb_messages, snapshot.eta_extracts) = all_messages(&cursor);
    limit_wire_messages(snapshot, message_cap);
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
    read_prompt_triage_with_control(
        dir,
        now,
        days,
        MAX_PROMPT_TRIAGE,
        &ProgressControl::default(),
    )
    .expect("default progress control cannot cancel")
}

fn read_prompt_triage_with_control(
    dir: &Path,
    now: DateTime<Utc>,
    days: u64,
    cap: usize,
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
                if newest.len() > cap {
                    newest.pop_first();
                }
            }
        }
        if newest.len() == cap {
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
    args: impl Params,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    db.prepare(sql)?.query_map(args, map)?.collect()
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
    fn t3_cancellation_binds_an_unmarked_active_run_using_the_exact_derived_id() {
        let scratch = Scratch::new();
        let path = scratch.0.join("source.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-telemetry.sql"
        ))
        .unwrap();
        db.execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-delegation.sql"
        ))
        .unwrap();

        // T3's allocator URI-encodes the command ID before adding the node prefix.
        let command_id = "mcp:".to_owned() + &"x".repeat(146);
        assert_eq!(command_id.len(), 150);
        let delegate_id = format!("node:delegated-task:{}", command_id.replace(':', "%3A"));
        db.execute(
            r#"INSERT INTO orchestration_v2_projection_subagents VALUES
                   (?1, 'thread-codex', 'run-codex', 'cancel-node', 'claude', NULL,
                    'thread-claude', 'app_owned', 'running', NULL, NULL, '2026-12-01T00:40:00Z',
                    '{"cancelledRunId":"run-cancel-active"}')"#,
            [&delegate_id],
        )
        .unwrap();
        db.execute_batch(
            r#"INSERT INTO orchestration_v2_projection_runs VALUES
                   ('run-cancel-active', 'thread-claude', 10, 'claude', NULL, NULL, 'running',
                    '2026-12-01T00:39:00Z', NULL, '{}');
               INSERT INTO orchestration_v2_projection_subagents VALUES
                   ('wrong-child', 'thread-claude', 'run-claude', 'cancel-node', 'claude', NULL,
                    'thread-ag', 'app_owned', 'running', NULL, NULL, '2026-12-01T00:40:00Z',
                    '{"cancelledRunId":"run-cancel-active"}'),
                   ('wrong-origin', 'thread-codex', 'run-codex', 'cancel-node', 'claude', NULL,
                    'thread-claude', 'provider_native', 'running', NULL, NULL, '2026-12-01T00:40:00Z',
                    '{"cancelledRunId":"run-cancel-active"}');"#,
        )
        .unwrap();

        let read = || read_with_control(&path, None, false, &ProgressControl::default()).unwrap();
        let cancelled_run = |snapshot: Snapshot| {
            snapshot
                .lineage
                .child_runs
                .into_iter()
                .find(|run| run.child_run_id == "run-cancel-active")
                .unwrap()
        };
        let snapshot = read();
        assert!(snapshot.lineage.is_valid());
        assert!(
            snapshot
                .lineage
                .has_base_rows(&snapshot.threads, &snapshot.runs)
        );
        let run = cancelled_run(snapshot);
        assert_eq!(run.delegate_id.as_deref(), Some(delegate_id.as_str()));
        assert_eq!(run.evidence.as_deref(), Some("cancelled_run_id"));

        for competing in [
            r#"{"delegatedTaskId":"delegate-first"}"#,
            r#"{"manualContinuationOfRunId":"run-claude"}"#,
        ] {
            db.execute(
                "UPDATE orchestration_v2_projection_runs SET payload_json = ?1
                  WHERE run_id = 'run-cancel-active'",
                [competing],
            )
            .unwrap();
            let run = cancelled_run(read());
            assert_eq!(run.delegate_id, None);
            assert_eq!(
                run.ambiguity_reason.as_deref(),
                Some("conflicting_run_evidence")
            );
        }

        db.execute(
            "UPDATE orchestration_v2_projection_subagents SET parent_node_id = char(10)
              WHERE subagent_id = ?1",
            [&delegate_id],
        )
        .unwrap();
        let snapshot = read();
        assert!(
            snapshot
                .runs
                .iter()
                .any(|run| run.run_id == "run-cancel-active")
        );
        assert_eq!(snapshot.lineage.coverage.as_str(), "invalid_identifiers");
        assert!(snapshot.lineage.dispatches.is_empty());
        assert!(snapshot.lineage.child_runs.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn incremental_snapshot_matches_a_cold_read_after_native_updates() {
        let scratch = Scratch::new();
        let path = scratch.0.join("source.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-telemetry.sql"
        ))
        .unwrap();
        db.execute_batch(
            "WITH RECURSIVE numbers(n) AS (
                SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n < 6000
            )
            INSERT INTO orchestration_v2_projection_messages
            SELECT 'synthetic-' || n, 'thread-codex', 'user', '2026-12-01T08:00:00Z',
                   '{\"createdBy\":\"user\",\"creationSource\":\"web\"}', NULL FROM numbers;",
        )
        .unwrap();
        let control = ProgressControl::default();
        let read =
            || read_with_cursor_and_control(&path, None, false, &scratch.0, &control).unwrap();
        let cold = || read_with_control(&path, None, false, &control).unwrap();
        let cursor_file = scratch.0.join(CURSOR_FILE);
        let (first, cursor) = read();
        assert!(cursor.sealed_message_rowid > 4_000);
        assert_eq!(first, cold());
        crate::t3_sidecar::write_compressed(&cursor_file, &cursor).unwrap();

        db.execute_batch(
            "UPDATE orchestration_v2_projection_messages
                SET created_at = '2026-12-01T09:00:00Z',
                    search_text = '-- WB_MSG kind=status id=wb:tail'
              WHERE message_id = 'synthetic-5999';
             INSERT INTO orchestration_v2_projection_messages VALUES
                ('append', 'thread-codex', 'user', '2026-12-01T10:00:00Z',
                 '{\"createdBy\":\"user\",\"creationSource\":\"web\"}', NULL);
             UPDATE orchestration_v2_projection_turn_items
                SET payload_json = json_set(payload_json, '$.completedAt', '2026-12-01T10:00:00Z',
                                                          '$.secretStatus', 'saved')
              WHERE turn_item_id = 'pending';
             UPDATE orchestration_v2_projection_runs
                SET completed_at = '2026-12-01T10:00:00Z', status = 'completed'
              WHERE run_id = 'run-queued';
             INSERT INTO orchestration_v2_projection_provider_turns VALUES (
                'late-turn', 'thread-codex', 'provider-codex', 'attempt-codex',
                '{\"model\":\"fixture-late-turn\"}'
             );",
        )
        .unwrap();
        let (updated, cursor) = read();
        assert_eq!(updated, cold());
        assert_ne!(updated.interactions, first.interactions);
        assert!(
            updated
                .wb_messages
                .iter()
                .any(|row| row.message_id == "synthetic-5999")
        );
        assert!(
            updated
                .runs
                .iter()
                .any(|row| row.run_id == "run-codex" && row.executed_model.is_none())
        );
        crate::t3_sidecar::write_compressed(&cursor_file, &cursor).unwrap();

        // VACUUM changes the schema cookie even when rowids and counts survive.
        db.execute_batch(
            "UPDATE orchestration_v2_projection_messages SET payload_json = '{}'
              WHERE message_id = 'synthetic-1';
             VACUUM;",
        )
        .unwrap();
        let (vacuumed, cursor) = read();
        assert_eq!(vacuumed, cold());
        assert_ne!(vacuumed.interactions, updated.interactions);
        crate::t3_sidecar::write_compressed(&cursor_file, &cursor).unwrap();

        fs::write(&cursor_file, b"partial zstd frame").unwrap();
        assert_eq!(read().0, cold());
    }

    #[cfg(unix)]
    #[test]
    fn stale_cursor_rereads_completed_claude_runs() {
        let scratch = Scratch::new();
        let path = scratch.0.join("source.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-telemetry.sql"
        ))
        .unwrap();
        db.execute(
            "UPDATE orchestration_v2_projection_messages SET rowid = 6000 WHERE rowid = 1",
            [],
        )
        .unwrap();
        let control = ProgressControl::default();
        let read =
            || read_with_cursor_and_control(&path, None, false, &scratch.0, &control).unwrap();
        let cursor_file = scratch.0.join(CURSOR_FILE);
        let (expected, mut cursor) = read();
        let source = cursor.source.unwrap();
        assert!(source.follows(source));

        // Simulate a cached completed run from before Claude IDs were extracted.
        let run = cursor
            .runs
            .values_mut()
            .find(|run| run.run_id == "run-claude-agent")
            .unwrap();
        assert!(run.native_session_id.take().is_some());
        let mut encoded = serde_json::to_value(cursor).unwrap();

        // A current cursor reuses the cached run, proving the version gates the re-read.
        crate::t3_sidecar::write_compressed(&cursor_file, &encoded).unwrap();
        assert_ne!(read().0.runs, expected.runs);

        assert!(encoded.as_object_mut().unwrap().remove("version").is_some());
        crate::t3_sidecar::write_compressed(&cursor_file, &encoded).unwrap();
        let (snapshot, cursor) = read();
        assert_eq!(snapshot.runs, expected.runs);

        crate::t3_sidecar::write_compressed(&cursor_file, &cursor).unwrap();
        let saved: serde_json::Value = crate::t3_sidecar::read_compressed(&cursor_file)
            .unwrap()
            .unwrap();
        assert_eq!(saved["version"], 2);
        assert_eq!(read().0.runs, expected.runs);
    }

    #[test]
    fn sqlite_interrupt_is_a_stopped_read() {
        use std::sync::{Arc, atomic::AtomicBool};

        let db = Connection::open_in_memory().unwrap();
        let control = ProgressControl {
            stop: Some(Arc::new(AtomicBool::new(true))),
            on_progress: None,
        };
        control.install_sqlite_progress(&db).unwrap();
        let error = db
            .query_row(
                "WITH RECURSIVE numbers(n) AS (
                SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n < 1000000
            ) SELECT sum(n) FROM numbers",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(
            source_error("T3 telemetry", error).kind(),
            io::ErrorKind::Interrupted
        );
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
        assert_eq!(count(&source), 15);
        let delete = "DELETE FROM orchestration_v2_projection_runs WHERE run_id = 'run-queued'";
        assert!(source.execute(delete, []).is_err());
        writer.execute(delete, []).unwrap();
        assert_eq!(count(&source), 15);

        let snapshot = read(&path, None, false).unwrap();
        assert_eq!(snapshot.runs.len(), 14);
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
        let run = |run_id: &str| {
            snapshot
                .runs
                .iter()
                .find(|run| run.run_id == run_id)
                .unwrap()
        };
        let native_session_id = |run_id: &str| run(run_id).native_session_id.as_deref();
        assert_eq!(
            run("run-codex").executed_model.as_deref(),
            Some("fixture-codex-executed")
        );
        assert_eq!(
            native_session_id("run-codex"),
            Some("00000000-0000-4000-8000-000000000002")
        );
        assert_eq!(native_session_id("run-claude"), Some("claude-id"));
        assert_eq!(
            native_session_id("run-claude-agent"),
            Some("00000000-0000-4000-8000-000000000003")
        );
        assert_eq!(run("run-claude-agent").provider, "claudeAgent");
        assert_eq!(run("run-claude-queued").provider, "claudeAgent");
        for run_id in [
            "run-ag",
            "run-claude-queued",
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
        assert!(run("run-claude").executed_model.is_none());
        assert!(run("run-ag").executed_model.is_none());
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
