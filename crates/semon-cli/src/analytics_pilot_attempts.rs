//! Fold AWB pilot events and enrich them with body-free T3 run metadata.
use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    fs,
    io::{self, Read},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use chrono::{DateTime, Days, SecondsFormat, Utc};
use semon_asi::query::{self, QueryResult, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::analytics_api::{FileStamp, env_path};

const PILOT_EVENTS_MAX_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn source_path(explicit: Option<PathBuf>) -> Option<PathBuf> {
    explicit
        .or_else(|| env_path("SEMON_PILOT_EVENTS"))
        .or_else(|| {
            let state = env_path("XDG_STATE_HOME")
                .or_else(|| Some(env_path("HOME")?.join(".local/state")))?;
            Some(state.join("agent-workbench/pilot-events.jsonl"))
        })
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Bucket {
    Confirmed,
    Provisional,
    InFlight,
}

struct Filters<'a> {
    days: u64,
    host: Option<&'a str>,
    job_kind: Option<&'a str>,
    tier: Option<&'a str>,
    lane: Option<&'a str>,
    bucket: Option<Bucket>,
}

impl<'a> Filters<'a> {
    fn parse(params: &'a BTreeMap<String, String>) -> Result<Self, Value> {
        let mut filters = Self {
            days: 30,
            host: None,
            job_kind: None,
            tier: None,
            lane: None,
            bucket: None,
        };
        let invalid = |name: &str| {
            crate::asi_error("invalid_argument", "Invalid pilot attempts parameter", name)
        };
        for (key, value) in params {
            if value.trim().is_empty() || value.chars().any(char::is_control) {
                return Err(invalid(key));
            }
            match key.as_str() {
                "days" => {
                    filters.days = value
                        .parse::<u64>()
                        .ok()
                        .filter(|days| {
                            (1..=90).contains(days) && value.bytes().all(|b| b.is_ascii_digit())
                        })
                        .ok_or_else(|| invalid(key))?;
                }
                "host" => filters.host = Some(value),
                "jobKind" => filters.job_kind = Some(value),
                "tier" => filters.tier = Some(value),
                "lane" => filters.lane = Some(value),
                "bucket" => {
                    filters.bucket = Some(match value.as_str() {
                        "confirmed" => Bucket::Confirmed,
                        "provisional" => Bucket::Provisional,
                        "in_flight" => Bucket::InFlight,
                        _ => return Err(invalid(key)),
                    });
                }
                _ => return Err(invalid("request")),
            }
        }
        Ok(filters)
    }

    fn retains(&self, attempt: &Attempt, start: DateTime<Utc>) -> bool {
        attempt.dispatched_at >= start
            && self.host.is_none_or(|host| attempt.host == host)
            && self
                .job_kind
                .is_none_or(|kind| attempt.dispatch.job_kind == kind)
            && self.tier.is_none_or(|tier| attempt.dispatch.tier == tier)
            && self.lane.is_none_or(|lane| attempt.dispatch.lane == lane)
            && self.bucket.is_none_or(|bucket| attempt.bucket() == bucket)
    }
}

#[derive(Clone, Deserialize)]
struct Dispatch {
    lane: String,
    job_kind: String,
    tier: String,
    model: String,
    est_min: Option<f64>,
    parent_thread_id: Option<String>,
    child_thread_id: Option<String>,
    child_run_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Accepted,
    Failed,
    EarlyStop,
    Blocked,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum FailureReason {
    ReviewFinding,
    CiFail,
    MissedRequirement,
    EarlyStop,
    QuotaOrRoute,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Pass,
    Fail,
    Blocked,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Handback {
    attempt_outcome: Outcome,
    failure_reason: Option<FailureReason>,
    verdict: Option<Verdict>,
    head_sha: Option<String>,
    wall_clock_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Dispatch(Dispatch),
    Handback(Handback),
}

#[derive(Clone)]
struct Attempt {
    host: String,
    attempt_id: String,
    attempt_n: u64,
    dispatched_at: DateTime<Utc>,
    dispatch: Dispatch,
    early_stop: Option<(DateTime<Utc>, Handback)>,
    terminal: Option<(DateTime<Utc>, Handback)>,
}

impl Attempt {
    fn bucket(&self) -> Bucket {
        if self.terminal.is_some() {
            Bucket::Confirmed
        } else if self.early_stop.is_some() {
            Bucket::Provisional
        } else {
            Bucket::InFlight
        }
    }

    fn handback(&self) -> Option<&(DateTime<Utc>, Handback)> {
        self.terminal.as_ref().or(self.early_stop.as_ref())
    }

    fn has_t3_ids(&self) -> bool {
        self.dispatch.child_run_id.is_some() || self.dispatch.child_thread_id.is_some()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Unjoined {
    line: usize,
    host: Option<String>,
    event: Option<String>,
    reason: &'static str,
    ts_utc: Option<String>,
    attempt_id: Option<String>,
    attempt_n: Option<u64>,
}

struct Events {
    attempts: Vec<Attempt>,
    unjoined: Vec<(Option<DateTime<Utc>>, Unjoined)>,
}

fn fold(input: &[u8]) -> Events {
    let mut positions = HashMap::new();
    let mut attempts = Vec::<Attempt>::new();
    let mut unjoined = Vec::new();
    for (index, line) in input.split(|&byte| byte == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value: Value = serde_json::from_slice(line).unwrap_or(Value::Null);
        let timestamp = value["ts_utc"]
            .as_str()
            .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            .map(|date| date.to_utc());
        let diagnostic = Unjoined {
            line: index + 1,
            host: value["host"].as_str().map(str::to_owned),
            event: value["event"].as_str().map(str::to_owned),
            reason: "malformed",
            ts_utc: timestamp.map(format_time),
            attempt_id: value["attempt_id"].as_str().map(str::to_ascii_lowercase),
            attempt_n: value["attempt_n"].as_u64(),
        };
        let reason = match (
            value["schema"].as_str(),
            &diagnostic.host,
            &diagnostic.attempt_id,
            diagnostic.attempt_n,
            timestamp,
        ) {
            (Some(schema), ..) if schema != "awb-pilot/v1" => Some("unsupported_schema"),
            (
                Some("awb-pilot/v1"),
                Some(host),
                Some(attempt_id),
                Some(attempt_n @ 1..),
                Some(ts),
            ) if !host.is_empty() && !attempt_id.is_empty() => {
                let key = (host.clone(), attempt_id.clone(), attempt_n);
                let position = positions.entry(key);
                match serde_json::from_value::<Event>(value) {
                    Ok(Event::Dispatch(dispatch)) => match position {
                        Entry::Occupied(_) => Some("duplicate_dispatch"),
                        Entry::Vacant(position) => {
                            position.insert(attempts.len());
                            attempts.push(Attempt {
                                host: host.clone(),
                                attempt_id: attempt_id.clone(),
                                attempt_n,
                                dispatched_at: ts,
                                dispatch,
                                early_stop: None,
                                terminal: None,
                            });
                            None
                        }
                    },
                    Ok(Event::Handback(handback))
                        if handback.head_sha.as_ref().is_none_or(|sha| {
                            sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
                        }) =>
                    {
                        let attempt = match position {
                            Entry::Occupied(position) => Some(&mut attempts[*position.get()]),
                            Entry::Vacant(_) => None,
                        };
                        apply_handback(attempt, ts, handback)
                    }
                    _ => Some("malformed"),
                }
            }
            _ => Some("malformed"),
        };
        if let Some(reason) = reason {
            unjoined.push((
                timestamp,
                Unjoined {
                    reason,
                    ..diagnostic
                },
            ));
        }
    }
    Events { attempts, unjoined }
}

fn apply_handback(
    attempt: Option<&mut Attempt>,
    ts: DateTime<Utc>,
    handback: Handback,
) -> Option<&'static str> {
    let Some(attempt) = attempt else {
        return Some(if handback.attempt_outcome == Outcome::Blocked {
            "pre_launch_blocked"
        } else {
            "missing_dispatch"
        });
    };
    if handback.attempt_outcome == Outcome::EarlyStop {
        if attempt.terminal.is_none() {
            attempt.early_stop.get_or_insert((ts, handback));
        }
    } else if let Some(terminal) = &attempt.terminal {
        return (terminal != &(ts, handback)).then_some("conflicting_terminal");
    } else {
        attempt.terminal = Some((ts, handback));
    }
    None
}

pub(crate) fn run_request(start_ms: i64) -> Request {
    Request {
        query: include_str!("analytics_pilot_attempts.sql").to_owned(),
        params: vec![json!(start_ms)],
        limit: 10_000,
        timeout_ms: 5_000,
        max_bytes: query::MAX_RESPONSE_BYTES,
    }
}

#[derive(Deserialize)]
pub(crate) struct T3Run {
    pub(crate) machine_key: String,
    pub(crate) run_id: String,
    pub(crate) thread_id: String,
    ordinal: u64,
    status: String,
    executed_model: Option<String>,
    pub(crate) started_ms: Option<i64>,
    pub(crate) completed_ms: Option<i64>,
    duration_ms: Option<u64>,
}

type RunIndex<'a> = HashMap<(&'a str, &'a str), &'a T3Run>;

fn run_indexes(runs: &[T3Run]) -> (RunIndex<'_>, RunIndex<'_>) {
    let mut by_run = HashMap::new();
    let mut by_thread = HashMap::new();
    let order = |run: &T3Run| (run.ordinal != 1, run.started_ms.unwrap_or(i64::MAX));
    for run in runs {
        let host = run.machine_key.as_str();
        by_run.insert((host, run.run_id.as_str()), run);
        let best = by_thread
            .entry((host, run.thread_id.as_str()))
            .or_insert(run);
        if order(run) < order(best) {
            *best = run;
        }
    }
    (by_run, by_thread)
}

fn timing<'a>(
    attempt: &Attempt,
    by_run: &RunIndex<'a>,
    by_thread: &RunIndex<'a>,
) -> (Option<&'a T3Run>, Option<u64>, Option<&'static str>) {
    let host = attempt.host.as_str();
    if let Some(run) = attempt
        .dispatch
        .child_run_id
        .as_deref()
        .and_then(|id| by_run.get(&(host, id)))
    {
        return (Some(run), run.duration_ms, Some("t3_run_id"));
    }
    if let Some(run) = attempt
        .dispatch
        .child_thread_id
        .as_deref()
        .and_then(|id| by_thread.get(&(host, id)))
    {
        return (Some(run), run.duration_ms, Some("t3_thread_id"));
    }
    if !attempt.has_t3_ids()
        && let Some(ms) = attempt
            .handback()
            .and_then(|(_, handback)| handback.wall_clock_ms)
    {
        return (None, Some(ms), Some("wall_clock_ms"));
    }
    (None, None, None)
}

pub(crate) struct TaskDispatches(Vec<Attempt>);

impl TaskDispatches {
    pub(crate) fn load(
        events: &PilotEvents,
        openings: &std::collections::BTreeSet<(&str, &str)>,
        start_ms: i64,
    ) -> Result<Self, Value> {
        if openings.is_empty() {
            return Ok(Self(vec![]));
        }
        let content = events.load()?;
        let attempts = content
            .iter()
            .flat_map(|events| &events.attempts)
            .filter_map(|attempt| {
                let parent = attempt.dispatch.parent_thread_id.as_deref()?;
                if attempt.dispatched_at.timestamp_millis() < start_ms || !attempt.has_t3_ids() {
                    return None;
                }
                let host = crate::analytics_t3_snapshots::normalize(&attempt.host);
                openings
                    .contains(&(host.as_str(), parent))
                    .then(|| Attempt {
                        host,
                        ..attempt.clone()
                    })
            })
            .collect();
        Ok(Self(attempts))
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        self.0
            .iter()
            .flat_map(|attempt| {
                [
                    attempt
                        .dispatch
                        .child_thread_id
                        .as_ref()
                        .map(|id| format!("t:{id}")),
                    attempt
                        .dispatch
                        .child_run_id
                        .as_ref()
                        .map(|id| format!("r:{id}")),
                ]
                .into_iter()
                .flatten()
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn joined<'a>(
        &'a self,
        runs: &'a [T3Run],
    ) -> impl Iterator<Item = (&'a str, &'a T3Run)> {
        let (by_run, by_thread) = run_indexes(runs);
        self.0.iter().filter_map(move |attempt| {
            let parent = attempt.dispatch.parent_thread_id.as_deref()?;
            let (run, _, _) = timing(attempt, &by_run, &by_thread);
            Some((parent, run?))
        })
    }
}

impl T3Run {
    pub(crate) fn active_end(&self, window_end: i64) -> Option<i64> {
        self.completed_ms
            .or_else(|| matches!(self.status.as_str(), "running" | "waiting").then_some(window_end))
    }

    pub(crate) fn from_task_evidence(
        row: crate::analytics_t3_snapshots::Evidence<'_>,
    ) -> Option<Self> {
        let duration_ms = row
            .second
            .zip(row.first)
            .and_then(|(end, start)| u64::try_from(end.saturating_sub(start)).ok());
        Some(Self {
            machine_key: row.host.to_owned(),
            run_id: row.item?.to_owned(),
            thread_id: row.thread.to_owned(),
            ordinal: row.count?,
            status: row.text?.to_owned(),
            executed_model: row.extra.map(str::to_owned),
            started_ms: row.first,
            completed_ms: row.second,
            duration_ms,
        })
    }
}

pub(crate) struct PilotEvents {
    path: Option<PathBuf>,
    cached: Mutex<Option<(FileStamp, Arc<Events>)>>,
}

impl PilotEvents {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            cached: Mutex::new(None),
        }
    }

    fn load(&self) -> Result<Option<Arc<Events>>, Value> {
        fn unavailable() -> Value {
            crate::asi_error(
                "capability_unavailable",
                "Pilot events unavailable",
                "pilot_events",
            )
        }

        let Some(path) = &self.path else {
            return Ok(None);
        };
        let mut cache = self.cached.lock().map_err(|_| unavailable())?;
        let previous = cache.take();
        let path_stamp = || FileStamp::regular(&fs::symlink_metadata(path)?);
        let stamp = match path_stamp() {
            Ok(stamp) => stamp,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(unavailable()),
        };
        // Match the named file and the descriptor, refusing symlinked inputs.
        let read = || -> io::Result<Arc<Events>> {
            let file = semon_sessions::open_read_only_input(path)?;
            let descriptor = || FileStamp::regular(&file.metadata()?);
            if stamp.len > PILOT_EVENTS_MAX_BYTES || stamp != descriptor()? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if let Some((_, events)) = previous.filter(|(stored, _)| *stored == stamp) {
                return Ok(events);
            }
            let mut bytes = Vec::new();
            (&file)
                .take(PILOT_EVENTS_MAX_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > PILOT_EVENTS_MAX_BYTES
                || stamp != descriptor()?
                || stamp != path_stamp()?
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Arc::new(fold(&bytes)))
        };
        match read() {
            Ok(events) => {
                *cache = Some((stamp, Arc::clone(&events)));
                Ok(Some(events))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(unavailable()),
        }
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    confirmed: usize,
    provisional: usize,
    in_flight: usize,
}

impl Counts {
    fn add(&mut self, bucket: Bucket) {
        match bucket {
            Bucket::Confirmed => self.confirmed += 1,
            Bucket::Provisional => self.provisional += 1,
            Bucket::InFlight => self.in_flight += 1,
        }
    }
}

#[derive(Default)]
struct Cohort {
    counts: Counts,
    outcomes: BTreeMap<Outcome, usize>,
    failure_reasons: BTreeMap<FailureReason, usize>,
    durations: Vec<f64>,
    estimates: Vec<f64>,
}

pub(crate) fn median(numbers: &mut [f64]) -> Option<f64> {
    numbers.sort_unstable_by(f64::total_cmp);
    let middle = numbers.len() / 2;
    let upper = *numbers.get(middle)?;
    Some(if numbers.len().is_multiple_of(2) {
        f64::midpoint(numbers[middle - 1], upper)
    } else {
        upper
    })
}

fn format_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn format_ms(ms: Option<i64>) -> Option<String> {
    DateTime::from_timestamp_millis(ms?).map(format_time)
}

pub(crate) fn report(
    events: &PilotEvents,
    params: &BTreeMap<String, String>,
    load_runs: impl FnOnce(i64) -> Option<QueryResult>,
) -> Result<Value, Value> {
    report_at(events, params, load_runs, SystemTime::now().into())
}

fn report_at(
    events: &PilotEvents,
    params: &BTreeMap<String, String>,
    load_runs: impl FnOnce(i64) -> Option<QueryResult>,
    now: DateTime<Utc>,
) -> Result<Value, Value> {
    let filters = Filters::parse(params)?;
    let start = now
        .date_naive()
        .checked_sub_days(Days::new(filters.days - 1))
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .expect("UTC window within 90 days")
        .and_utc();
    let content = events.load()?;
    let attempts: Vec<_> = content
        .iter()
        .flat_map(|events| &events.attempts)
        .filter(|attempt| filters.retains(attempt, start))
        .collect();
    let unjoined: Vec<_> = content
        .iter()
        .flat_map(|events| &events.unjoined)
        .filter(|(ts, diagnostic)| {
            ts.is_none_or(|ts| ts >= start)
                && filters
                    .host
                    .is_none_or(|host| diagnostic.host.as_deref() == Some(host))
        })
        .map(|(_, diagnostic)| diagnostic)
        .collect();
    let t3 = if attempts.iter().any(|attempt| attempt.has_t3_ids()) {
        load_runs(start.timestamp_millis() - 86_400_000).and_then(|result| {
            let runs = result
                .rows
                .into_iter()
                .map(|row| serde_json::from_value(Value::Array(row)))
                .collect::<Result<Vec<T3Run>, _>>()
                .ok()?;
            Some((result.snapshot, runs))
        })
    } else {
        None
    };
    let runs = t3.as_ref().map_or(&[][..], |(_, runs)| runs.as_slice());
    let (by_run, by_thread) = run_indexes(runs);
    let mut totals = Counts::default();
    let mut cohorts = BTreeMap::<(&str, &str), Cohort>::new();
    let rows: Vec<_> = attempts.iter().map(|attempt| {
        let dispatch = &attempt.dispatch;
        let bucket = attempt.bucket();
        let (run, duration, source) = timing(attempt, &by_run, &by_thread);
        let handback = attempt.handback();
        let outcome = handback.map(|(_, handback)| handback.attempt_outcome);
        let failure = handback.and_then(|(_, handback)| handback.failure_reason);
        totals.add(bucket);
        let cohort = cohorts.entry((&dispatch.job_kind, &dispatch.tier)).or_default();
        cohort.counts.add(bucket);
        if let Some(outcome) = outcome {
            *cohort.outcomes.entry(outcome).or_default() += 1;
        }
        if let Some(failure) = failure {
            *cohort.failure_reasons.entry(failure).or_default() += 1;
        }
        if let Some(duration) = duration {
            cohort.durations.push(duration as f64);
        }
        if let Some(estimate) = dispatch.est_min {
            cohort.estimates.push(estimate);
        }
        json!({
            "host": attempt.host, "bucket": bucket, "attemptId": attempt.attempt_id,
            "attemptN": attempt.attempt_n, "lane": dispatch.lane, "jobKind": dispatch.job_kind,
            "tier": dispatch.tier, "model": dispatch.model, "estMin": dispatch.est_min,
            "dispatchedAt": format_time(attempt.dispatched_at),
            "handbackAt": handback.map(|(ts, _)| format_time(*ts)),
            "earlyStopAt": attempt.early_stop.as_ref().map(|(ts, _)| format_time(*ts)),
            "outcome": outcome, "failureReason": failure,
            "verdict": handback.and_then(|(_, handback)| handback.verdict),
            "headSha": handback.and_then(|(_, handback)| handback.head_sha.as_deref()),
            "parentThreadId": dispatch.parent_thread_id, "childThreadId": dispatch.child_thread_id,
            "childRunId": dispatch.child_run_id, "runStatus": run.map(|run| &run.status),
            "executedModel": run.and_then(|run| run.executed_model.as_deref()),
            "runStartedAt": format_ms(run.and_then(|run| run.started_ms)),
            "runCompletedAt": format_ms(run.and_then(|run| run.completed_ms)),
            "activeDurationMs": duration, "durationSource": source,
        })
    }).collect();
    let cohorts: Vec<_> = cohorts
        .into_iter()
        .map(|((job, tier), mut cohort)| {
            json!({
                "jobKind": job, "tier": tier, "confirmed": cohort.counts.confirmed,
                "provisional": cohort.counts.provisional, "inFlight": cohort.counts.in_flight,
                "outcomes": cohort.outcomes, "failureReasons": cohort.failure_reasons,
                "timedAttempts": cohort.durations.len(),
                "medianActiveDurationMs": median(&mut cohort.durations),
                "medianEstMin": median(&mut cohort.estimates),
            })
        })
        .collect();
    Ok(json!({
        "schema": "semon-pilot-attempts/v1", "available": content.is_some(),
        "t3StoreAvailable": t3.is_some(), "asiSnapshot": t3.as_ref().map(|(snapshot, _)| snapshot),
        "windowDays": filters.days, "generatedAt": format_time(now),
        "totals": {
            "confirmed": totals.confirmed, "provisional": totals.provisional,
            "inFlight": totals.in_flight, "unjoined": unjoined.len(),
        },
        "byCohort": cohorts, "attempts": rows, "unjoined": unjoined,
    }))
}

#[cfg(test)]
#[path = "analytics_pilot_attempts_tests.rs"]
mod tests;
