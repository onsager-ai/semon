//! The per-machine SQLite transaction is both request staging and the commit
//! boundary. SQLite's rollback journal has one fixed name and is removed after
//! commit. A crash leaves at most one journal for SQLite to recover.

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use semon_sessions::{ANTIGRAVITY_TELEMETRY_DB, ANTIGRAVITY_TELEMETRY_DIR};

use super::{MACHINES_DIR, Receiver, Refusal, Reply, check_machine, create_new, sync_dir};
use crate::wire::{
    AntigravityRun, AntigravityStep, AntigravityTelemetryAck, AntigravityTelemetryPush,
    AntigravityTimestamp, RejectedAntigravityRow,
};
use std::{fs, io, path::Path};

impl Receiver {
    pub(super) fn try_antigravity_telemetry(
        &self,
        machine: &str,
        payload: AntigravityTelemetryPush,
    ) -> Result<Reply, Refusal> {
        let _write = self.custody.admit_write().ok_or(Refusal::Rebuilding)?;
        check_machine(machine)?;
        self.locks
            .with(&format!("{machine}/{ANTIGRAVITY_TELEMETRY_DIR}"), || {
                let dir = self.directories(&[MACHINES_DIR, machine, ANTIGRAVITY_TELEMETRY_DIR])?;
                let path = dir.join(ANTIGRAVITY_TELEMETRY_DB);
                let journal = dir.join(format!("{ANTIGRAVITY_TELEMETRY_DB}-journal"));
                let old_bytes = regular_size(&path)? + regular_size(&journal)?;
                // Hold the shared quota fence while SQLite determines and commits
                // the growth. Other writes cannot reserve the same free space.
                let mut usage = self.usage();
                let used = usage.entry(machine.to_owned()).or_default();
                let allowance = self
                    .max_bytes
                    .saturating_sub(*used)
                    .saturating_add(old_bytes);
                if !path.exists() {
                    create_new(&path)?.sync_all()?;
                    sync_dir(&dir)?;
                }
                let result = commit(&path, payload, allowance);
                let bytes = regular_size(&path)? + regular_size(&journal)?;
                *used = used.saturating_sub(old_bytes).saturating_add(bytes);
                match result {
                    Ok(ack) => Ok(Reply::new(200, serde_json::json!(ack))),
                    Err(rusqlite::Error::SqliteFailure(error, _))
                        if error.code == rusqlite::ErrorCode::DiskFull =>
                    {
                        Err(Refusal::Full(
                            "Antigravity telemetry storage is full".into(),
                        ))
                    }
                    Err(error) => Err(io::Error::other(error).into()),
                }
            })
    }
}

fn regular_size(path: &Path) -> Result<u64, Refusal> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(metadata.len()),
        Ok(_) => Err(Refusal::Invalid(
            "Antigravity telemetry storage is not a regular file".into(),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

fn commit(
    path: &Path,
    payload: AntigravityTelemetryPush,
    allowance: u64,
) -> rusqlite::Result<AntigravityTelemetryAck> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.pragma_update(None, "synchronous", "EXTRA")?;
    let page_bytes: i64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    if page_bytes <= 0 || allowance < page_bytes as u64 {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            None,
        ));
    }
    let max_pages = i64::try_from(allowance / page_bytes as u64).unwrap_or(i64::MAX);
    db.pragma_update(None, "max_page_count", max_pages.max(1))?;
    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS runs (run_id TEXT PRIMARY KEY, row TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS steps (session_uid TEXT NOT NULL, step_index INTEGER NOT NULL,
             row TEXT NOT NULL, PRIMARY KEY (session_uid, step_index)) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS watermark (
             id INTEGER PRIMARY KEY CHECK (id = 1), acknowledged TEXT NOT NULL
         );",
    )?;
    let mut rejected = Vec::new();
    for run in payload.runs {
        if !upsert_run(&tx, &run)? {
            rejected.push(RejectedAntigravityRow::Run { run_id: run.run_id });
        }
    }
    for step in payload.transcript_steps {
        if !insert_step(&tx, &step)? {
            rejected.push(RejectedAntigravityRow::TranscriptStep {
                session_uid: step.session_uid,
                step_index: step.step_index,
            });
        }
    }
    let previous: Option<String> = tx
        .query_row(
            "SELECT acknowledged FROM watermark WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let previous: Option<AntigravityTimestamp> = previous.as_deref().map(decode).transpose()?;
    if previous.is_none_or(|prior| payload.watermark > prior) {
        tx.execute(
            "INSERT OR REPLACE INTO watermark VALUES (1, ?1)",
            [encode(&payload.watermark)?],
        )?;
    }
    tx.commit()?;
    Ok(AntigravityTelemetryAck {
        watermark: payload.watermark,
        rejected,
    })
}

fn upsert_run(tx: &Transaction<'_>, run: &AntigravityRun) -> rusqlite::Result<bool> {
    let previous: Option<String> = tx
        .prepare_cached("SELECT row FROM runs WHERE run_id = ?1")?
        .query_row([&run.run_id], |row| row.get(0))
        .optional()?;
    if let Some(previous) = previous {
        let mut prior: AntigravityRun = decode(&previous)?;
        if run.updated_at <= prior.updated_at {
            prior.updated_at = run.updated_at;
            return Ok(&prior == run);
        }
    }
    tx.prepare_cached("INSERT OR REPLACE INTO runs VALUES (?1, ?2)")?
        .execute(params![run.run_id, encode(run)?])?;
    Ok(true)
}

fn insert_step(tx: &Transaction<'_>, step: &AntigravityStep) -> rusqlite::Result<bool> {
    let encoded = encode(step)?;
    let inserted = tx
        .prepare_cached("INSERT OR IGNORE INTO steps VALUES (?1, ?2, ?3)")?
        .execute(params![step.session_uid, step.step_index, encoded])?;
    if inserted != 0 {
        return Ok(true);
    }
    let previous: String = tx
        .prepare_cached("SELECT row FROM steps WHERE session_uid = ?1 AND step_index = ?2")?
        .query_row(params![step.session_uid, step.step_index], |row| row.get(0))?;
    Ok(&decode::<AntigravityStep>(&previous)? == step)
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn encode<T: serde::Serialize>(row: &T) -> rusqlite::Result<String> {
    serde_json::to_string(row)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}
