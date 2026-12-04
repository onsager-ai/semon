//! Origin-local metadata from Antigravity ACP 1.5.18, T3 and native transcripts.
//! Read-only SQLite connections retain WAL visibility. The source files never
//! enter the Event Index, the body channel or a remote receiver.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, FixedOffset};
use rusqlite::{Connection, Params};
use semon_asi::input::{
    AdmittedSession, AntigravityTranscriptStep, Coverage, Derivation, ManagedAntigravity,
    ManagedRun, ManagedThread, ManagedTiming, ManagedTurn, ManagedUsage, ParentMethod, Price,
    RateKind, RecordedVersions, Repo, Role, Session, SourceWitness, Status, StepCoverage,
    UNKNOWN_REPO_KEY, UsageCoverage, encode_component,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    ProgressControl,
    origin_projection::decode_prices,
    pricing::{self, EffectiveTable, runtime::recorded_snapshot},
    t3_telemetry::{open_source, source_error},
};

pub const EXECUTED_MODEL_WRITER: &str = "5d94090ed031fd37d27cca847f571ab5ce2da26c";

mod transcript;
pub use transcript::AntigravityTranscriptSource;

/// One locally authorized cohort. An execution writer pin is an attestation
/// about the selected observations, not a claim based on an installed version.
pub struct ManagedAntigravitySources {
    pub conversations: PathBuf,
    pub t3_db: PathBuf,
    pub provider_instances: BTreeSet<String>,
    pub executed_model_writer: bool,
    pub transcript: Option<AntigravityTranscriptSource>,
}

#[derive(Default)]
struct NativeSession {
    trajectory: String,
    current: Vec<ManagedThread>,
    runs: Vec<ManagedRun>,
    transcript_steps: Vec<AntigravityTranscriptStep>,
}

#[derive(Clone, PartialEq, Eq)]
struct Owner {
    thread: String,
    provider: String,
    instance: String,
}

impl ManagedAntigravitySources {
    pub(crate) fn read_with_control(
        &self,
        origin: &str,
        control: &ProgressControl,
    ) -> io::Result<Vec<AdmittedSession>> {
        control.check()?;
        let mut native = read_native(&self.conversations, control)?;
        let t3 = open_source(&self.t3_db).map_err(|e| source_error("T3 projections", e))?;
        control
            .install_sqlite_progress(&t3)
            .map_err(|error| source_error("T3 projections", error))?;
        self.link(&t3, &mut native, control)
            .map_err(|e| source_error("T3 projections", e))?;
        if let Some(source) = &self.transcript {
            source.validate_account_root()?;
            let selected: Vec<String> = match &source.conversation_id {
                Some(id) => vec![id.clone()],
                None => native
                    .iter()
                    .filter_map(|(id, session)| (!session.current.is_empty()).then_some(id.clone()))
                    .collect(),
            };
            for id in selected {
                control.check()?;
                let Some(session) = native.get_mut(&id) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "transcript lacks a matching ACP conversation",
                    ));
                };
                // Check for competing references even outside the selected instance.
                // Neither current nor historical T3 IDs are attributed to the steps.
                let references = t3.query_row(
                    "SELECT count(*) FROM (
                        SELECT DISTINCT provider_thread_id FROM orchestration_v2_projection_provider_threads
                        WHERE driver = 'antigravity' AND payload_json ->> '$.nativeThreadRef.nativeId' = ?1
                        LIMIT 2
                    )",
                    [&id],
                    |row| row.get::<_, u32>(0),
                ).map_err(|error| source_error("T3 transcript binding", error))?;
                if session.current.len() != 1 || references != 1 {
                    if source.conversation_id.is_none() {
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "transcript requires one strong binding to the authorized Antigravity provider instance",
                    ));
                }
                match source.read_with_control(&id, control) {
                    Ok(steps) => session.transcript_steps = steps,
                    Err(error)
                        if source.conversation_id.is_none()
                            && error.kind() == io::ErrorKind::NotFound =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        let table = pricing::snapshot();
        let google_rates: Vec<_> = decode_prices(&recorded_snapshot(&table), &table.fingerprint)
            .map_err(|error| source_error("Antigravity pricing snapshot", error))?
            .into_iter()
            .filter(|rate| {
                rate.provider == "google"
                    && rate.speed.is_none()
                    && rate.threshold_tokens.is_none()
                    && matches!(
                        rate.rate_kind,
                        RateKind::Input | RateKind::CacheRead | RateKind::Output
                    )
            })
            .collect();
        native
            .into_iter()
            .map(|(cascade, evidence)| {
                control.check()?;
                Ok(self.session(origin, cascade, evidence, &table, &google_rates))
            })
            .collect()
    }

    fn link(
        &self,
        db: &Connection,
        native: &mut BTreeMap<String, NativeSession>,
        control: &ProgressControl,
    ) -> rusqlite::Result<()> {
        let mut providers = BTreeSet::new();
        for instance in &self.provider_instances {
            control.check_sqlite()?;
            providers.extend(read(
                db,
                "SELECT DISTINCT provider_thread_id FROM orchestration_v2_projection_provider_threads
                 WHERE provider_instance_id = ?1 AND driver = 'antigravity'",
                [instance],
                |row| row.get::<_, String>(0),
            )?);
        }
        for provider in providers {
            control.check_sqlite()?;
            let rows = read(
                db,
                "SELECT thread_id, provider_thread_id, provider_instance_id, driver,
                        payload_json -> '$.nativeThreadRef.driver',
                        payload_json -> '$.nativeThreadRef.strength',
                        payload_json -> '$.nativeThreadRef.nativeId'
                 FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id = ?1",
                [&provider],
                |row| {
                    Ok((
                        owner(row)?,
                        row.get::<_, String>(3)?,
                        (
                            json_string(row, 4)?,
                            json_string(row, 5)?,
                            json_string(row, 6)?,
                        ),
                    ))
                },
            )?;
            let Some((Some(owner), driver)) =
                agreed(rows.iter().map(|row| (row.0.as_ref(), row.1.as_str())))
            else {
                continue;
            };
            if driver != "antigravity" || !self.provider_instances.contains(&owner.instance) {
                continue;
            }
            let threads = read(
                db,
                "SELECT created_at, updated_at, payload_json -> '$.modelSelection.model',
                        payload_json -> '$.modelSelection.instanceId'
                 FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                [&owner.thread],
                |row| {
                    Ok((
                        read_time(row, 0)?,
                        read_time(row, 1)?,
                        selection(row, 2, &owner.instance)?,
                    ))
                },
            )?;
            if threads.is_empty() {
                continue;
            }
            // A conflicting current reference cannot veto a separately qualified
            // historical binding.
            if let Some((Some(driver), Some(strength), Some(cascade))) =
                agreed(rows.iter().map(|row| &row.2))
                && driver == "antigravity"
                && strength == "strong"
                && let Some(session) = native.get_mut(cascade)
            {
                session.current.push(ManagedThread {
                    thread_id: owner.thread.clone(),
                    provider_instance_id: owner.instance.clone(),
                    created_at: agreed(threads.iter().map(|row| row.0))
                        .flatten()
                        .map(utc_ms),
                    updated_at: agreed(threads.iter().map(|row| row.1))
                        .flatten()
                        .map(utc_ms),
                    selected_model: agreed(threads.iter().map(|row| row.2.clone())).flatten(),
                });
            }
            self.link_runs(db, owner, native, control)?;
        }
        Ok(())
    }

    fn link_runs(
        &self,
        db: &Connection,
        provider: &Owner,
        native: &mut BTreeMap<String, NativeSession>,
        control: &ProgressControl,
    ) -> rusqlite::Result<()> {
        let run_ids = read(
            db,
            "SELECT DISTINCT run_id FROM orchestration_v2_projection_runs
             WHERE provider_thread_id = ?1 AND status = 'completed' ORDER BY run_id",
            [&provider.provider],
            |row| row.get::<_, String>(0),
        )?;
        for run_id in run_ids {
            control.check_sqlite()?;
            let runs = read(
                db,
                "SELECT thread_id, provider_thread_id, provider_instance_id, status,
                        payload_json -> '$.startedAt', payload_json -> '$.completedAt',
                        payload_json -> '$.modelSelection.model', payload_json -> '$.modelSelection.instanceId'
                 FROM orchestration_v2_projection_runs WHERE run_id = ?1",
                [&run_id],
                |row| {
                    Ok((
                        owner(row)?,
                        row.get::<_, String>(3)?,
                        parse_time(json_string(row, 4)?.as_deref()),
                        parse_time(json_string(row, 5)?.as_deref()),
                        selection(row, 6, &provider.instance)?,
                    ))
                },
            )?;
            if !runs
                .iter()
                .all(|run| run.0.as_ref() == Some(provider) && run.1 == "completed")
            {
                continue;
            }
            let attempts = completed_attempts(db, provider, &run_id)?;
            let Some(cascade) = agreed(attempts.iter().map(|attempt| attempt.cascade.as_str()))
            else {
                continue;
            };
            let Some(session) = native.get_mut(cascade) else {
                continue;
            };
            let mut turns = Vec::new();
            for attempt in &attempts {
                if let Some(turn) = self.link_turn(db, provider, cascade, attempt)? {
                    turns.push(turn);
                }
            }
            session.runs.push(ManagedRun {
                run_id,
                thread_id: provider.thread.clone(),
                provider_instance_id: provider.instance.clone(),
                timing: timing(runs.iter().map(|run| (run.2, run.3))),
                selected_model: agreed(runs.into_iter().map(|run| run.4)).flatten(),
                turns,
            });
        }
        Ok(())
    }

    fn link_turn(
        &self,
        db: &Connection,
        provider: &Owner,
        cascade: &str,
        attempt: &Attempt,
    ) -> rusqlite::Result<Option<ManagedTurn>> {
        let ids = read(
            db,
            "SELECT DISTINCT provider_turn_id FROM orchestration_v2_projection_provider_turns
             WHERE run_attempt_id = ?1 AND status = 'completed'",
            [&attempt.id],
            |row| row.get::<_, String>(0),
        )?;
        let [id] = ids.as_slice() else {
            return Ok(None);
        };
        if attempt.forward.iter().any(|pointer| pointer != id) {
            return Ok(None);
        }
        let rows = read(
            db,
            "SELECT thread_id, provider_thread_id, run_attempt_id, status, started_at, completed_at,
                    CASE WHEN ?2 THEN payload_json -> '$.model' END,
                    json_object(
                        'scope', payload_json -> '$.turnTokenUsage.usageScope',
                        'status', payload_json -> '$.turnTokenUsage.usageStatus',
                        'input', payload_json -> '$.turnTokenUsage.inputTokens',
                        'output', payload_json -> '$.turnTokenUsage.outputTokens',
                        'cached', payload_json -> '$.turnTokenUsage.cachedInputTokens',
                        'creation', payload_json -> '$.turnTokenUsage.cacheCreationTokens',
                        'reasoning', payload_json -> '$.turnTokenUsage.reasoningTokens',
                        'children', payload_json -> '$.turnTokenUsage.hasSubagents'
                    )
             FROM orchestration_v2_projection_provider_turns WHERE provider_turn_id = ?1",
            rusqlite::params![id, self.executed_model_writer && eligible_model_cascade(cascade)],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?.as_ref() == Some(&provider.thread)
                        && row.get::<_, Option<String>>(1)?.as_ref() == Some(&provider.provider)
                        && row.get::<_, Option<String>>(2)?.as_ref() == Some(&attempt.id)
                        && row.get::<_, String>(3)? == "completed",
                    read_time(row, 4)?,
                    read_time(row, 5)?,
                    json_string(row, 6)?,
                    usage(&json(row, 7)?),
                ))
            },
        )?;
        if rows.is_empty() || rows.iter().any(|row| !row.0) {
            return Ok(None);
        }
        Ok(Some(ManagedTurn {
            provider_turn_id: id.clone(),
            timing: timing(rows.iter().map(|row| (row.1, row.2))),
            executed_model: agreed(rows.iter().map(|row| row.3.clone())).flatten(),
            usage: agreed(rows.into_iter().map(|row| row.4)).unwrap_or_default(),
            usd_est: None,
        }))
    }

    fn session(
        &self,
        origin: &str,
        cascade: String,
        evidence: NativeSession,
        table: &EffectiveTable,
        google_rates: &[Price],
    ) -> AdmittedSession {
        let session_uid = format!(
            "{}/antigravity/{}",
            encode_component(origin),
            encode_component(&cascade)
        );
        let current_thread = agreed(evidence.current);
        let mut managed_antigravity = ManagedAntigravity {
            trajectory_id: evidence.trajectory,
            current_thread,
            runs: evidence.runs,
            transcript_steps: evidence.transcript_steps,
        };
        // This is a witness to the admitted metadata, never a claimed byte
        // prefix of either SQLite file. No source path or payload is published.
        let generation = format!(
            "{:x}",
            Sha256::digest(format!("{session_uid}\n{managed_antigravity:?}"))
        );
        let mut used = BTreeMap::<_, BTreeSet<_>>::new();
        for run in &mut managed_antigravity.runs {
            for turn in &mut run.turns {
                let model = turn
                    .executed_model
                    .as_deref()
                    .or(run.selected_model.as_deref());
                let at = turn.timing.ended_at.or(turn.timing.started_at);
                if let (Some(model), Some(at)) = (model, at)
                    && let Some(cost) = turn_cost(table, model, at, &turn.usage)
                {
                    turn.usd_est = Some(cost);
                    used.entry(model.strip_prefix("google/").unwrap_or(model))
                        .or_default()
                        .insert(at);
                }
            }
        }
        let prices = google_rates
            .iter()
            .filter(|rate| {
                used.get(rate.model.as_str()).is_some_and(|times| {
                    times
                        .range(rate.valid_from..)
                        .next()
                        .is_some_and(|at| rate.valid_to.is_none_or(|end| *at < end))
                })
            })
            .cloned()
            .collect();
        let price_version = if used.is_empty() {
            "unpriced"
        } else {
            &table.fingerprint
        };
        let profile = if self.executed_model_writer {
            EXECUTED_MODEL_WRITER
        } else {
            "execution-unqualified"
        };
        let last_event_at_ms = managed_antigravity
            .current_thread
            .iter()
            .flat_map(|thread| [thread.created_at, thread.updated_at])
            .chain(managed_antigravity.runs.iter().flat_map(|run| {
                [run.timing.started_at, run.timing.ended_at]
                    .into_iter()
                    .chain(
                        run.turns
                            .iter()
                            .flat_map(|turn| [turn.timing.started_at, turn.timing.ended_at]),
                    )
            }))
            .chain(
                managed_antigravity
                    .transcript_steps
                    .iter()
                    .map(|step| Some(step.observed_at)),
            )
            .flatten()
            .max();
        AdmittedSession {
            session_uid,
            last_event_at_ms,
            source_witness: SourceWitness {
                generation: generation.clone(),
                sources: Vec::new(),
            },
            derivation: Derivation {
                activity_generation: generation,
                producer_version: format!("managed-acp-1.5.18/t3/{profile}"),
                parser_version: None,
                index_incarnation: None,
                computed_at: None,
            },
            versions: RecordedVersions {
                transform: semon_asi::ANALYTICS_TRANSFORM_VERSION,
                rules: 0,
                price: price_version.into(),
                taxonomy: None,
                coverage: Coverage {
                    session_count: 1,
                    ..Coverage::default()
                },
            },
            session: Session {
                machine: origin.to_owned(),
                machine_display_name: None,
                harness: "antigravity".into(),
                native_session_id: cascade,
                role: Role::Unknown,
                parent_session_uid: None,
                parent_method: ParentMethod::None,
                lane_root_uid: None,
                repo: Repo {
                    key: UNKNOWN_REPO_KEY.into(),
                    repo_id: None,
                    local_path: None,
                    display_name: UNKNOWN_REPO_KEY.into(),
                },
                branch: None,
                status: Status::Unknown,
                started_at: None,
                ended_at: None,
                reported_usd: None,
            },
            managed_antigravity: Some(managed_antigravity),
            steps: Vec::new(),
            compactions: Vec::new(),
            step_coverage: StepCoverage::None,
            usage_coverage: UsageCoverage::None,
            prices,
        }
    }
}

pub fn turn_cost(
    table: &EffectiveTable,
    model: &str,
    at: i64,
    usage: &ManagedUsage,
) -> Option<f64> {
    let id = model.strip_prefix("google/").unwrap_or(model);
    if !matches!(id, "gemini-4-neon" | "gemini-4-hydrogen" | "gemini-4-argon")
        || usage.status != Some("complete")
        || usage.cache_creation_tokens.unwrap_or(0) != 0
    {
        return None;
    }
    let input = usage.input_tokens?;
    let cached = usage.cached_input_tokens?;
    let output = usage.output_tokens?;
    if input < cached || output < usage.reasoning_tokens.unwrap_or(0) {
        return None;
    }
    let rate = table.execution_price("google", id, at)?;
    // The reported output already includes reasoning.
    Some(
        ((input - cached) as f64 * rate.input?
            + cached as f64 * rate.cache_read?
            + output as f64 * rate.output?)
            / 1_000_000.0,
    )
}

struct Attempt {
    id: String,
    cascade: String,
    forward: BTreeSet<String>,
}

fn completed_attempts(
    db: &Connection,
    provider: &Owner,
    run: &str,
) -> rusqlite::Result<Vec<Attempt>> {
    let ids = read(
        db,
        "SELECT DISTINCT attempt_id FROM orchestration_v2_projection_run_attempts
         WHERE run_id = ?1 AND status = 'completed' ORDER BY attempt_id",
        [run],
        |row| row.get::<_, String>(0),
    )?;
    let mut attempts = Vec::new();
    for id in ids {
        let rows = read(
            db,
            "SELECT thread_id, provider_thread_id, provider_instance_id, run_id, status,
                    attempt_ordinal, payload_json -> '$.nativeThreadId', provider_turn_id
             FROM orchestration_v2_projection_run_attempts WHERE attempt_id = ?1",
            [&id],
            |row| {
                Ok((
                    owner(row)?.as_ref() == Some(provider)
                        && row.get::<_, String>(3)? == run
                        && row.get::<_, String>(4)? == "completed"
                        && row.get::<_, i64>(5)? > 0,
                    json_string(row, 6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )?;
        if rows.iter().any(|row| !row.0) {
            return Ok(Vec::new());
        }
        let Some(cascade) = agreed(rows.iter().map(|row| row.1.clone())).flatten() else {
            return Ok(Vec::new());
        };
        attempts.push(Attempt {
            id,
            cascade,
            forward: rows.into_iter().filter_map(|row| row.2).collect(),
        });
    }
    Ok(attempts)
}

fn read_native(
    directory: &Path,
    control: &ProgressControl,
) -> io::Result<BTreeMap<String, NativeSession>> {
    let mut sessions = BTreeMap::new();
    for entry in fs::read_dir(directory)? {
        control.check()?;
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("db")
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let cascade = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid Antigravity cascade filename",
                )
            })?;
        let db = open_source(&path).map_err(|e| source_error("ACP conversation", e))?;
        let rows = read(
            &db,
            "SELECT trajectory_id, cascade_id FROM trajectory_meta LIMIT 2",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .map_err(|e| source_error("ACP conversation identity", e))?;
        match rows.as_slice() {
            [(Some(trajectory), Some(id))]
                if id == cascade && trajectory != id && !trajectory.is_empty() =>
            {
                sessions.insert(
                    cascade.to_owned(),
                    NativeSession {
                        trajectory: trajectory.clone(),
                        ..NativeSession::default()
                    },
                );
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ACP conversation does not have one matching cascade and distinct trajectory",
                ));
            }
        }
    }
    Ok(sessions)
}

fn read<T>(
    db: &Connection,
    sql: &str,
    args: impl Params,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    db.prepare_cached(sql)?.query_map(args, map)?.collect()
}

fn owner(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Owner>> {
    let (Some(thread), Some(provider), Some(instance)) = (row.get(0)?, row.get(1)?, row.get(2)?)
    else {
        return Ok(None);
    };
    Ok(Some(Owner {
        thread,
        provider,
        instance,
    }))
}

fn json(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Value> {
    Ok(row
        .get::<_, Option<String>>(column)?
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or(Value::Null))
}

fn json_string(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<String>> {
    Ok(json(row, column)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned))
}

fn selection(
    row: &rusqlite::Row<'_>,
    column: usize,
    instance: &str,
) -> rusqlite::Result<Option<String>> {
    if json_string(row, column + 1)?.as_deref() == Some(instance) {
        json_string(row, column)
    } else {
        Ok(None)
    }
}

fn eligible_model_cascade(cascade: &str) -> bool {
    !cascade.is_empty()
        && cascade.len() <= 64
        && cascade
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn usage(value: &Value) -> ManagedUsage {
    if value["scope"].as_str() != Some("main_agent") {
        return ManagedUsage::default();
    }
    let status = match value["status"].as_str() {
        Some("complete") => "complete",
        Some("partial") => "partial",
        Some("unavailable") => "unavailable",
        _ => return ManagedUsage::default(),
    };
    let counter = |key: &str| {
        value[key]
            .as_i64()
            .filter(|count| status != "unavailable" && *count >= 0)
    };
    ManagedUsage {
        scope: Some("main_agent"),
        status: Some(status),
        input_tokens: counter("input"),
        output_tokens: counter("output"),
        cached_input_tokens: counter("cached"),
        cache_creation_tokens: counter("creation"),
        reasoning_tokens: counter("reasoning"),
        has_subagents: value["children"].as_bool(),
    }
}

fn agreed<T: PartialEq>(observations: impl IntoIterator<Item = T>) -> Option<T> {
    let mut observations = observations.into_iter();
    let first = observations.next()?;
    observations.all(|next| next == first).then_some(first)
}

type Instant = DateTime<FixedOffset>;

fn parse_time(value: Option<&str>) -> Option<Instant> {
    DateTime::parse_from_rfc3339(value?).ok()
}

fn read_time(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<Instant>> {
    Ok(parse_time(row.get::<_, Option<String>>(column)?.as_deref()))
}

fn utc_ms(time: Instant) -> i64 {
    time.timestamp_millis()
}

fn timing(rows: impl Iterator<Item = (Option<Instant>, Option<Instant>)> + Clone) -> ManagedTiming {
    let start = agreed(rows.clone().map(|row| row.0)).flatten();
    let end = agreed(rows.map(|row| row.1)).flatten();
    let duration_ms = match (start, end) {
        (Some(start), Some(end)) if end >= start => Some((end - start).num_milliseconds()),
        _ => None,
    };
    ManagedTiming {
        started_at: start.map(utc_ms),
        ended_at: end.map(utc_ms),
        duration_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_progress_refuses_before_opening_sources() {
        let sources = ManagedAntigravitySources {
            conversations: PathBuf::new(),
            t3_db: PathBuf::new(),
            provider_instances: BTreeSet::new(),
            executed_model_writer: false,
            transcript: None,
        };
        let control = ProgressControl {
            stop: Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                true,
            ))),
            on_progress: None,
        };
        assert_eq!(
            sources
                .read_with_control("fixture", &control)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }

    fn complete_usage() -> ManagedUsage {
        ManagedUsage {
            status: Some("complete"),
            input_tokens: Some(12),
            cached_input_tokens: Some(3),
            output_tokens: Some(4),
            reasoning_tokens: Some(2),
            ..ManagedUsage::default()
        }
    }

    #[test]
    fn turn_cost_uses_dated_gemini_rates_and_inclusive_counters() {
        let table = pricing::snapshot();
        let usage = complete_usage();
        for (model, at, usd_per_million) in [
            ("google/gemini-4-neon", "2026-11-18T22:06:46Z", 87.45),
            ("gemini-4-hydrogen", "2026-11-12T18:23:38Z", 43.725),
            ("gemini-4-argon", "2026-11-30T23:59:59.999Z", 58.3),
            ("gemini-4-argon", "2026-12-01T00:00:00Z", 116.6),
        ] {
            let at = utc_ms(parse_time(Some(at)).unwrap());
            let cost = turn_cost(&table, model, at, &usage).unwrap();
            assert!((cost - usd_per_million / 1_000_000.0).abs() < 1e-15);
        }
    }

    #[test]
    fn turn_cost_requires_complete_consistent_usage_and_a_covering_rate() {
        let table = pricing::snapshot();
        let usage = complete_usage();
        let model = "gemini-4-neon";
        let start = utc_ms(parse_time(Some("2026-11-18T22:06:46Z")).unwrap());
        for unsupported in [
            ManagedUsage {
                status: Some("partial"),
                ..usage.clone()
            },
            ManagedUsage {
                input_tokens: None,
                ..usage.clone()
            },
            ManagedUsage {
                cached_input_tokens: None,
                ..usage.clone()
            },
            ManagedUsage {
                output_tokens: None,
                ..usage.clone()
            },
            ManagedUsage {
                cached_input_tokens: Some(13),
                ..usage.clone()
            },
            ManagedUsage {
                reasoning_tokens: Some(5),
                ..usage.clone()
            },
            ManagedUsage {
                cache_creation_tokens: Some(1),
                ..usage.clone()
            },
        ] {
            assert_eq!(turn_cost(&table, model, start, &unsupported), None);
        }
        assert_eq!(turn_cost(&table, model, start - 1, &usage), None);
        assert_eq!(turn_cost(&table, "gemini-unknown", start, &usage), None);
    }
}
