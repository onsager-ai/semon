//! Body-free context and compaction alerts over a bounded ASI snapshot.

use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

use semon_asi::{
    query::{MAX_RESPONSE_BYTES, QueryResult, Request},
    schema::{ASI_SCHEMA_VERSION, dt_from_ms},
    store::MaterializeWatermark,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    analytics_api::{FileStamp, ReportError, unavailable},
    analytics_snapshots::{self as snapshots, REFRESH_INTERVAL, STALE_AFTER_SECONDS, millis},
    analytics_spend_window::{DAY_MS, timestamp},
    asi_error,
};

const REPORT: &str = "context-alerts";
const SCHEMA: &str = "semon-analytics-context-alerts/v1";
const HIGH: i64 = 100_000;
const CRITICAL: i64 = 272_000;
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 200;
const MAX_SNAPSHOT_BYTES: u64 = MAX_RESPONSE_BYTES as u64;
const HARNESSES: [(&str, &str, &str); 4] = [
    ("claude", "response", "recorded"),
    ("codex", "receipt_qualified_response", "recorded"),
    ("antigravity", "turn_totals_only", "unavailable"),
    ("copilot", "unavailable", "recorded"),
];

const SQL: &str = concat!(
    include_str!("context_alerts_inputs.sql"),
    include_str!("compaction_context.sql"),
    include_str!("context_alerts_report.sql"),
);

#[derive(Clone, Copy, Default)]
pub(crate) enum Range {
    #[default]
    Day,
    Week,
}

impl Range {
    pub(crate) const ALL: [Self; 2] = [Self::Day, Self::Week];

    fn label(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::Week => "7d",
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::Day => "24h-utc.json",
            Self::Week => "7d-utc.json",
        }
    }

    fn start(self, as_of: i64) -> i64 {
        as_of
            - match self {
                Self::Day => DAY_MS,
                Self::Week => 7 * DAY_MS,
            }
    }

    fn window(self, as_of: i64) -> Option<Value> {
        Some(json!({
            "kind": "rolling",
            "tz": "UTC",
            "range": self.label(),
            "start": timestamp(self.start(as_of))?,
            "end": timestamp(as_of)?,
        }))
    }
}

pub(crate) struct Params {
    pub(crate) range: Range,
    host: Option<String>,
    harness: Option<String>,
    min_context_tokens: Option<i64>,
    limit: Option<usize>,
}

impl Params {
    pub(crate) fn canonical(range: Range) -> Self {
        Self {
            range,
            host: None,
            harness: None,
            min_context_tokens: None,
            limit: None,
        }
    }

    pub(crate) fn parse(params: &BTreeMap<String, String>) -> Result<Self, Value> {
        let mut args = Self::canonical(Range::Day);
        for (key, value) in params {
            let invalid = || {
                asi_error(
                    "invalid_argument",
                    "Invalid context alert parameter",
                    "request",
                )
            };
            match key.as_str() {
                "window" => {
                    args.range = match value.as_str() {
                        "24h" => Range::Day,
                        "7d" => Range::Week,
                        _ => return Err(invalid()),
                    };
                }
                "host" if !value.trim().is_empty() => args.host = Some(value.trim().to_lowercase()),
                "harness" if HARNESSES.iter().any(|(key, _, _)| value.as_str() == *key) => {
                    args.harness = Some(value.clone());
                }
                "min_context_tokens" => {
                    args.min_context_tokens =
                        Some(value.parse().ok().filter(|&n| n >= 0).ok_or_else(invalid)?);
                }
                "limit" => {
                    args.limit = Some(
                        value
                            .parse()
                            .ok()
                            .filter(|n| (1..=MAX_LIMIT).contains(n))
                            .ok_or_else(invalid)?,
                    );
                }
                _ => return Err(invalid()),
            }
        }
        Ok(args)
    }

    pub(crate) fn is_canonical(&self) -> bool {
        self.host.is_none()
            && self.harness.is_none()
            && self.min_context_tokens.is_none()
            && self.limit.is_none()
    }

    pub(crate) fn request(&self, as_of: i64, hosts: BTreeMap<&str, String>) -> Request {
        let start = self.range.start(as_of);
        let mut request = Request::new(SQL);
        request.params = vec![
            json!(dt_from_ms(Some(start))),
            json!(dt_from_ms(Some(as_of - 1))),
            json!(start),
            json!(as_of),
            json!(json!(hosts).to_string()),
            json!(self.host),
            json!(self.harness),
            json!(self.min_context_tokens),
            json!(HIGH),
            json!(CRITICAL),
            json!(self.limit.unwrap_or(DEFAULT_LIMIT)),
        ];
        request.limit = 1;
        request.max_bytes = MAX_RESPONSE_BYTES;
        request.timeout_ms = 20_000;
        request
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    HighContext,
    CriticalContext,
    CompactionStorm,
    EarlyCompaction,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum PreTokensSource {
    Recorded,
    PrecedingStep,
    Unknown,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Trigger {
    Auto,
    Manual,
}

#[derive(Deserialize, Serialize)]
struct Compaction {
    compaction_uid: String,
    session_uid: String,
    host: String,
    thread_id: Option<String>,
    occurred_at: String,
    trigger: Option<Trigger>,
    pre_tokens: Option<u64>,
    pre_tokens_source: PreTokensSource,
    post_refill_tokens: Option<u64>,
    early: bool,
    storm: bool,
}

#[derive(Deserialize, Serialize)]
struct Session {
    session_uid: String,
    host: String,
    harness: String,
    thread_id: Option<String>,
    latest_context_tokens: Option<u64>,
    peak_context_tokens: Option<u64>,
    latest_context_at: Option<String>,
    compaction_count: u64,
    alert_reasons: Vec<Reason>,
    last_compaction: Option<Compaction>,
}

fn thresholds() -> Value {
    json!({
        "high_context_tokens": HIGH,
        "critical_context_tokens": CRITICAL,
        "storm_count": 3,
        "storm_window_seconds": 900,
    })
}

const SUMMARY_FIELDS: [&str; 6] = [
    "alerting_sessions",
    "high_context_sessions",
    "critical_context_sessions",
    "storm_sessions",
    "early_compactions",
    "compactions",
];

fn coverage(counts: [u64; 4]) -> Value {
    Value::Object(
        HARNESSES
            .into_iter()
            .zip(counts)
            .map(
                |((key, context_measurement, compaction_detection), observed_sessions)| {
                    (
                        key.into(),
                        json!({
                            "context_measurement": context_measurement,
                            "compaction_detection": compaction_detection,
                            "observed_sessions": observed_sessions,
                        }),
                    )
                },
            )
            .collect(),
    )
}

pub(crate) fn rows(result: QueryResult) -> Result<Value, ReportError> {
    assemble(result).ok_or_else(|| unavailable("report").into())
}

fn assemble(result: QueryResult) -> Option<Value> {
    let [row] = result.rows.as_slice() else {
        return None;
    };
    let [
        alerting,
        high,
        critical,
        storm,
        early,
        compactions,
        claude,
        codex,
        antigravity,
        copilot,
        session_rows,
        compaction_rows,
    ] = row.as_slice()
    else {
        return None;
    };
    let summary = SUMMARY_FIELDS
        .into_iter()
        .zip([alerting, high, critical, storm, early, compactions])
        .map(|(field, count)| Some((field.into(), json!(count.as_u64()?))))
        .collect::<Option<serde_json::Map<_, _>>>()?;
    let mut session_rows: Vec<Value> = serde_json::from_str(session_rows.as_str()?).ok()?;
    for row in &mut session_rows {
        row.get_mut("alert_reasons")?
            .as_array_mut()?
            .retain(|reason| !reason.is_null());
    }
    let sessions: Vec<Session> = serde_json::from_value(Value::Array(session_rows)).ok()?;
    let compactions: Vec<Compaction> = serde_json::from_str(compaction_rows.as_str()?).ok()?;
    Some(json!({
        "thresholds": thresholds(),
        "summary": summary,
        "coverage": coverage([claude.as_u64()?, codex.as_u64()?, antigravity.as_u64()?, copilot.as_u64()?]),
        "sessions": sessions,
        "compactions": compactions,
    }))
}

pub(crate) fn response(
    mut rows: Value,
    range: Range,
    as_of: i64,
    evaluated_at: i64,
    generated_at: i64,
    served_from: &str,
) -> Result<Value, Value> {
    let clock = || unavailable("clock");
    rows["window"] = range.window(as_of).ok_or_else(clock)?;
    rows["schema"] = json!(SCHEMA);
    rows["asi_schema_version"] = json!(ASI_SCHEMA_VERSION);
    rows["as_of"] = json!(timestamp(as_of).ok_or_else(clock)?);
    rows["evaluated_at"] = json!(timestamp(evaluated_at).ok_or_else(clock)?);
    rows["generated_at"] = json!(timestamp(generated_at).ok_or_else(clock)?);
    rows["refresh_interval_seconds"] = json!(REFRESH_INTERVAL.as_secs());
    rows["served_from"] = json!(served_from);
    Ok(snapshots::freshness(rows, generated_at, as_of))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    schema_version: u32,
    manifest_generation: u64,
    as_of: String,
    evaluated_at: String,
    generated_at: String,
    payload: Value,
}

impl Envelope {
    fn validate(&self, range: Range) -> Option<i64> {
        let as_of = millis(&self.as_of)?;
        let evaluated = millis(&self.evaluated_at)?;
        let generated = millis(&self.generated_at)?;
        let body = &self.payload;
        let summary = body["summary"].as_object()?;
        let observations =
            HARNESSES.map(|(key, _, _)| body["coverage"][key]["observed_sessions"].as_u64());
        if self.schema_version != 1
            || body.as_object()?.len() != 16
            || body["schema"] != SCHEMA
            || body["asi_schema_version"] != ASI_SCHEMA_VERSION
            || body["as_of"] != self.as_of
            || body["evaluated_at"] != self.evaluated_at
            || body["generated_at"] != self.generated_at
            || body["served_from"] != "published_snapshot"
            || body["refresh_interval_seconds"] != REFRESH_INTERVAL.as_secs()
            || body["stale_after_seconds"] != STALE_AFTER_SECONDS
            || body["snapshot_age_seconds"] != generated.saturating_sub(as_of).max(0) / 1000
            || body["stale"] != (body["snapshot_age_seconds"].as_i64()? > STALE_AFTER_SECONDS)
            || generated < evaluated
            || body["window"] != range.window(as_of)?
            || body["thresholds"] != thresholds()
            || summary.len() != SUMMARY_FIELDS.len()
            || !SUMMARY_FIELDS
                .iter()
                .all(|&key| summary.get(key).and_then(Value::as_u64).is_some())
            || body["coverage"] != coverage(observations.map(|count| count.unwrap_or_default()))
        {
            return None;
        }
        let in_window = |time: &str| {
            millis(time).is_some_and(|time| (range.start(as_of)..as_of).contains(&time))
        };
        let sessions = validate_list::<Session>(&body["sessions"])?;
        let events = validate_list::<Compaction>(&body["compactions"])?;
        if sessions.iter().any(|session| {
            session.alert_reasons.is_empty()
                || !HARNESSES.iter().any(|(key, _, _)| *key == session.harness)
                || session
                    .latest_context_at
                    .as_deref()
                    .is_some_and(|time| !in_window(time))
                || session
                    .last_compaction
                    .as_ref()
                    .is_some_and(|event| !in_window(&event.occurred_at))
        }) || events.iter().any(|event| !in_window(&event.occurred_at))
        {
            return None;
        }
        Some(as_of)
    }
}

fn validate_list<T: DeserializeOwned + Serialize>(value: &Value) -> Option<Vec<T>> {
    if value.as_array()?.len() > DEFAULT_LIMIT {
        return None;
    }
    let rows: Vec<T> = serde_json::from_value(value.clone()).ok()?;
    // Require all fields, including explicit nulls, and refuse extra data.
    (serde_json::to_value(&rows).ok()? == *value).then_some(rows)
}

pub(crate) fn publish(
    root: &Path,
    watermark: &MaterializeWatermark,
    evaluated_at: i64,
    generated_at: i64,
    reports: Vec<(Range, Value)>,
) -> Result<(), Value> {
    let evaluated = timestamp(evaluated_at).ok_or_else(|| unavailable("clock"))?;
    let generated = timestamp(generated_at).ok_or_else(|| unavailable("clock"))?;
    let envelopes = reports
        .into_iter()
        .map(|(range, rows)| {
            let payload = response(
                rows,
                range,
                watermark.as_of_ms,
                evaluated_at,
                generated_at,
                "published_snapshot",
            )?;
            Ok((
                range.file(),
                Envelope {
                    schema_version: 1,
                    manifest_generation: watermark.manifest_generation,
                    as_of: watermark.as_of.clone(),
                    evaluated_at: evaluated.clone(),
                    generated_at: generated.clone(),
                    payload,
                },
            ))
        })
        .collect::<Result<Vec<_>, Value>>()?;
    snapshots::publish(root, REPORT, envelopes, MAX_SNAPSHOT_BYTES).map_err(|_| {
        asi_error(
            "internal_error",
            "Context alert publication failed",
            "snapshot_write",
        )
    })
}

struct CachedSnapshot {
    stamp: FileStamp,
    as_of: i64,
    payload: Value,
}

#[derive(Default)]
pub(crate) struct Published {
    slots: [Mutex<Option<Arc<CachedSnapshot>>>; 2],
    live_query: Mutex<()>,
}

impl Published {
    pub(crate) fn live(&self) -> Result<MutexGuard<'_, ()>, Value> {
        snapshots::try_live(&self.live_query, || unavailable("store_busy"))
    }

    pub(crate) fn serve(&self, root: &Path, range: Range, now: i64) -> Result<Value, Value> {
        let corrupt = || {
            asi_error(
                "internal_error",
                "Context alert snapshot unreadable",
                "snapshot_corrupt",
            )
        };
        let mut slot = self.slots[range as usize].lock().map_err(|_| corrupt())?;
        let dir = snapshots::directory(root, REPORT);
        let path = dir.join(range.file());
        let read = || -> io::Result<Arc<CachedSnapshot>> {
            let stamp = snapshots::stamp(root, &dir, &path)?;
            if let Some(hit) = slot.as_ref().filter(|hit| hit.stamp == stamp) {
                return Ok(Arc::clone(hit));
            }
            let (stamp, envelope): (_, Envelope) = snapshots::read(&path, MAX_SNAPSHOT_BYTES)?;
            let as_of = envelope.validate(range).ok_or(io::ErrorKind::InvalidData)?;
            Ok(Arc::new(CachedSnapshot {
                stamp,
                as_of,
                payload: envelope.payload,
            }))
        };
        let (snapshot, fallback) = match read() {
            Ok(snapshot) => {
                *slot = Some(Arc::clone(&snapshot));
                (snapshot, false)
            }
            Err(error) => match slot.as_ref() {
                Some(snapshot) => (Arc::clone(snapshot), true),
                None if error.kind() == io::ErrorKind::NotFound => {
                    return Err(asi_error(
                        "not_materialized",
                        "Context alert snapshot unavailable",
                        "snapshot_uninitialized",
                    ));
                }
                None => return Err(corrupt()),
            },
        };
        drop(slot);
        let mut response = snapshots::freshness(snapshot.payload.clone(), now, snapshot.as_of);
        if fallback {
            response["stale"] = json!(true);
        }
        Ok(response)
    }
}

#[cfg(test)]
#[path = "analytics_context_alerts_tests.rs"]
mod tests;
