//! Fold AWB task lifecycles and attribute activity within their T3 windows.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
};

use semon_asi::{
    Manifest,
    projection::t3::{EtaExtract, WbMessage, valid_token},
    query::{MAX_REQUEST_BYTES, QueryResult, Request},
};
use serde_json::{Value, json};

use crate::{
    analytics_api::{Reports, unavailable},
    analytics_pilot_attempts::{T3Run, TaskDispatches, median},
    analytics_t3_snapshots::{
        DAY_MS, Evidence, Filters, Snapshots, Threads, evidence, evidence_request, invalid,
        messages, minutes, timestamp,
    },
};

const SQL: &str = include_str!("analytics_tasks.sql");
type Message<'a> = (&'a str, &'a WbMessage);
type Replies<'a> = BTreeMap<&'a str, Vec<Message<'a>>>;
type Extracts<'a> = BTreeMap<(&'a str, &'a str, &'a str, i64), &'a EtaExtract>;

#[derive(Default)]
struct Eta {
    initial: Option<i64>,
    current: Option<i64>,
    source: Option<&'static str>,
    revisions: u64,
    total: u64,
    footer: u64,
    text_only: u64,
    mismatches: u64,
    max_mismatch: Option<i64>,
}

impl Eta {
    fn observe(&mut self, footer: Option<i64>, text: Option<&EtaExtract>, status: bool) {
        let text_eta = text.and_then(|row| row.due_at_utc);
        if status {
            self.total += 1;
            self.footer += u64::from(footer.is_some());
            self.text_only += u64::from(footer.is_none() && text_eta.is_some());
            if let Some(mismatch) = footer
                .zip(text_eta)
                .map(|(footer, due)| footer.abs_diff(due).div_ceil(60_000) as i64)
                .filter(|minutes| *minutes > 0)
            {
                self.mismatches += 1;
                self.max_mismatch = self.max_mismatch.max(Some(mismatch));
            }
        }
        let Some((eta, source)) = footer
            .map(|eta| (eta, "footer"))
            .or_else(|| text_eta.map(|eta| (eta, "text_backfill")))
        else {
            return;
        };
        if let Some(current) = self.current {
            if current == eta {
                return;
            }
            self.revisions += 1;
        } else {
            self.initial = Some(eta);
        }
        self.current = Some(eta);
        self.source = Some(source);
    }

    fn compliance(&self) -> Value {
        let status = if self.mismatches > 0 {
            "footer_text_mismatch"
        } else if self.footer == 0 && self.text_only == 0 {
            "no_eta"
        } else if self.footer < self.total {
            "missing_footer_eta"
        } else {
            "compliant"
        };
        json!({"status": status, "statusRepliesTotal": self.total, "withFooterEta": self.footer,
            "withTextEtaOnly": self.text_only, "mismatchCount": self.mismatches, "maxMismatchMinutes": self.max_mismatch})
    }
}

#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Spend {
    tokens: u64,
    exact_usd: f64,
    exact_plus_proxy_usd: f64,
    priced_tokens: u64,
    attributed_usage_rows: u64,
}

type FileIdentity = (String, u64);

fn published_files(manifest: &Manifest, tables: &[&str]) -> Vec<FileIdentity> {
    let mut files: Vec<_> = tables
        .iter()
        .flat_map(|table| manifest.files_of(table))
        .map(|file| (file.path.clone(), file.generation))
        .collect();
    files.sort_unstable();
    files
}

#[derive(Eq, PartialEq)]
struct SpendInputs {
    hosts: String,
    active_price: Option<String>,
    files: Vec<FileIdentity>,
}

impl SpendInputs {
    fn new(manifest: &Manifest, hosts: &str) -> Self {
        Self {
            hosts: hosts.to_owned(),
            active_price: manifest.active_price_version.clone(),
            files: published_files(
                manifest,
                &["dim_price", "dim_machine", "dim_t3_thread", "fact_t3_run"],
            ),
        }
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct SpendWindow {
    opened: i64,
    ended: i64,
    moving: bool,
    host: String,
    family: String,
    files: Vec<FileIdentity>,
}

impl SpendWindow {
    fn new(task: &Task<'_>, now: i64, usage: &BTreeMap<&str, FileIdentity>) -> Option<Self> {
        let moving = task.closed.is_none();
        let ended = match task.closed {
            Some(ended) if ended < now => ended,
            Some(_) => return None,
            None => (now.div_euclid(DAY_MS) + 1) * DAY_MS - 1,
        };
        let opened = task.opened();
        let from = semon_asi::schema::dt_from_ms(Some(opened));
        let through = semon_asi::schema::dt_from_ms(Some(ended));
        if from == semon_asi::schema::UNKNOWN_DT
            || through == semon_asi::schema::UNKNOWN_DT
            || from > through
        {
            return None;
        }
        let files = usage
            .range::<str, _>((
                std::ops::Bound::Included(from.as_str()),
                std::ops::Bound::Included(through.as_str()),
            ))
            .map(|(_, file)| file.clone())
            .collect();
        Some(Self {
            opened,
            ended,
            moving,
            host: task.opening.0.into(),
            family: task.family.into(),
            files,
        })
    }
}

#[derive(Default)]
struct SpendCache {
    inputs: Option<SpendInputs>,
    windows: BTreeMap<SpendWindow, CachedSpend>,
}

struct CachedSpend {
    spend: Spend,
    evaluated_ms: i64,
    next_eligible_ms: Option<i64>,
}

impl CachedSpend {
    fn valid(&self, moving: bool, now: i64) -> bool {
        !moving || (now >= self.evaluated_ms && self.next_eligible_ms.is_none_or(|next| now < next))
    }
}

impl SpendCache {
    fn select(&mut self, inputs: SpendInputs) {
        if self.inputs.as_ref() != Some(&inputs) {
            self.inputs = Some(inputs);
            self.windows.clear();
        }
    }

    fn insert(&mut self, key: SpendWindow, spend: CachedSpend) {
        const MAX_WINDOWS: usize = 4096;
        self.windows.insert(key, spend);
        if self.windows.len() > MAX_WINDOWS {
            self.windows.pop_first();
        }
    }
}

#[derive(Default, Eq, PartialEq)]
struct EvidenceKeys {
    parents: Vec<(String, String, String)>,
    pilots: Vec<String>,
    all_threads: bool,
}

struct CachedEvidence {
    files: Vec<FileIdentity>,
    keys: EvidenceKeys,
    results: Arc<Vec<QueryResult>>,
}

#[derive(Default)]
pub(crate) struct TaskCache {
    spend: Mutex<SpendCache>,
    evidence: Mutex<VecDeque<CachedEvidence>>,
}

impl TaskCache {
    fn evidence(
        &self,
        manifest: &Manifest,
        keys: EvidenceKeys,
        query: impl FnMut(&Request) -> Result<QueryResult, Value>,
    ) -> Result<Arc<Vec<QueryResult>>, Value> {
        let files = published_files(manifest, &["dim_t3_thread", "fact_t3_run", "fact_t3_wait"]);
        {
            let mut entries = self
                .evidence
                .lock()
                .map_err(|_| unavailable("t3_evidence"))?;
            if let Some(index) = entries
                .iter()
                .position(|entry| entry.files == files && entry.keys == keys)
            {
                let entry = entries.remove(index).expect("entry exists");
                let results = Arc::clone(&entry.results);
                entries.push_back(entry);
                return Ok(results);
            }
        }
        let mut parts = Vec::new();
        load_task_evidence(&keys, query, |result| {
            // Reject invalid packed evidence before storing it.
            evidence(&result)?;
            parts.push(result);
            Ok(())
        })?;
        let results = Arc::new(parts);
        let mut entries = self
            .evidence
            .lock()
            .map_err(|_| unavailable("t3_evidence"))?;
        if entries.len() == 4 {
            entries.pop_front();
        }
        entries.push_back(CachedEvidence {
            files,
            keys,
            results: Arc::clone(&results),
        });
        Ok(results)
    }
}

struct Task<'a> {
    id: &'a str,
    opening: Message<'a>,
    replies: &'a [Message<'a>],
    lane: &'a str,
    family: &'a str,
    closed: Option<i64>,
    end: i64,
    status: &'static str,
    eta: Eta,
    past_eta: bool,
    overlap: bool,
    active: f64,
    spend: Spend,
}

impl Task<'_> {
    fn opened(&self) -> i64 {
        self.opening.1.observed_at
    }

    fn goal(&self) -> Option<&str> {
        self.opening.1.goal_id.as_deref()
    }

    fn estimate(&self) -> Option<f64> {
        self.eta
            .initial
            .filter(|eta| *eta >= self.opened())
            .map(|eta| minutes(eta.saturating_sub(self.opened())))
    }

    fn actual(&self) -> Option<f64> {
        self.closed
            .map(|at| minutes(at.saturating_sub(self.opened())))
    }

    fn render(&self) -> Value {
        json!({
            "taskId": self.id, "goalId": self.goal(), "planned": self.goal().is_some(),
            "host": self.opening.0, "lane": self.lane, "threadId": self.opening.1.thread_id,
            "openedAt": timestamp(self.opened()), "closedAt": self.closed.and_then(timestamp),
            "status": self.status, "initialEtaAt": self.eta.initial.and_then(timestamp),
            "etaAt": self.eta.current.and_then(timestamp), "etaSource": self.eta.source,
            "etaRevisionCount": self.eta.revisions, "estimateMinutes": self.estimate(),
            "actualWallClockMinutes": self.actual(),
            "deltaMinutes": self.actual().zip(self.estimate()).map(|(actual, estimate)| actual - estimate),
            "isPastEta": self.past_eta, "etaCompliance": self.eta.compliance(),
            "workerActiveMinutes": self.active, "tokens": self.spend.tokens,
            "exactUsd": self.spend.exact_usd, "exactPlusProxyUsd": self.spend.exact_plus_proxy_usd,
            "concurrentTaskOverlap": self.overlap,
            "costAttributionCoverage": {
                "attributedUsageRows": self.spend.attributed_usage_rows,
                "pricedTokens": self.spend.priced_tokens,
                "pricedTokenFraction": (self.spend.tokens > 0)
                    .then(|| self.spend.priced_tokens as f64 / self.spend.tokens as f64),
            },
            "replies": self.replies.iter().map(|(host, row)| json!({
                "messageId": row.message_id, "kind": row.kind, "host": host, "threadId": row.thread_id,
                "observedAt": timestamp(row.observed_at), "goalId": self.goal(),
            })).collect::<Vec<_>>(),
        })
    }
}

fn extracts(snapshots: &Snapshots) -> Extracts<'_> {
    snapshots
        .iter()
        .flat_map(|(host, snapshot)| {
            snapshot
                .eta_extracts
                .iter()
                .filter(|eta| {
                    eta.is_valid() && matches!(eta.confidence.as_str(), "high" | "medium")
                })
                .map(|eta| {
                    (
                        (
                            host.as_str(),
                            eta.thread_id.as_str(),
                            eta.message_id.as_str(),
                            eta.observed_at,
                        ),
                        eta,
                    )
                })
        })
        .collect()
}

fn after<'a>(replies: &'a Replies<'a>, id: &str, opened: i64) -> &'a [Message<'a>] {
    replies.get(id).map_or(&[], |rows| {
        &rows[rows.partition_point(|(_, row)| row.observed_at < opened)..]
    })
}

pub(crate) fn is_response(row: &WbMessage) -> bool {
    matches!(row.kind.as_str(), "decision" | "result")
}

struct TaskEvidence<'a> {
    replies: &'a Replies<'a>,
    extracts: &'a Extracts<'a>,
    waits: &'a [Evidence<'a>],
    threads: &'a Threads,
    chief: Option<&'a str>,
}

impl TaskEvidence<'_> {
    fn waiting_for_chief(&self, replies: &[Message<'_>]) -> bool {
        replies.iter().any(|(host, row)| {
            row.kind == "decision-request"
                && Some(row.thread_id.as_str()) == self.chief
                && row.wb_id.as_deref().is_some_and(|id| {
                    !after(self.replies, id, row.observed_at)
                        .iter()
                        .any(|(_, answer)| is_response(answer))
                })
                && self.waits.iter().any(|wait| {
                    wait.host == *host
                        && Some(wait.thread) == self.chief
                        && wait.first > Some(row.observed_at)
                })
        })
    }
}

fn lifecycle<'a>(
    id: &'a str,
    opening: Message<'a>,
    lane: &'a str,
    evidence: &TaskEvidence<'a>,
    now: i64,
) -> Task<'a> {
    let (host, message) = opening;
    let family = evidence.threads.family(host, &message.thread_id);
    let replies = after(evidence.replies, id, message.observed_at);
    let closed = replies
        .iter()
        .find(|(_, row)| row.kind == "result")
        .map(|(_, row)| row.observed_at);
    let mut eta = Eta::default();
    eta.observe(message.eta_at, None, false);
    for (host, row) in replies
        .iter()
        .take_while(|(_, row)| closed.is_none_or(|at| row.observed_at <= at))
        .filter(|(_, row)| row.kind == "status")
    {
        let text = evidence.extracts.get(&(
            *host,
            row.thread_id.as_str(),
            row.message_id.as_str(),
            row.observed_at,
        ));
        eta.observe(row.eta_at, text.copied(), true);
    }
    let end = closed.unwrap_or(now);
    let past_eta = eta.current.is_some_and(|eta| end > eta);
    let status =
        if closed.is_some() {
            "done"
        } else if evidence.waits.iter().any(|wait| {
            wait.host == host && evidence.threads.family(wait.host, wait.thread) == family
        }) || evidence.waiting_for_chief(replies)
        {
            "waiting_on_owner"
        } else if past_eta {
            "late"
        } else {
            "open"
        };
    Task {
        id,
        opening,
        replies,
        lane,
        family,
        closed,
        end,
        status,
        eta,
        past_eta,
        overlap: false,
        active: 0.0,
        spend: Spend::default(),
    }
}

fn mark_overlap(tasks: &mut [Task<'_>]) {
    tasks.sort_by_key(|task| (task.opening.0, task.family, task.opened(), task.id));
    let mut family = None;
    let mut max_end = 0;
    for i in 0..tasks.len() {
        let key = (tasks[i].opening.0, tasks[i].family);
        let previous = family == Some(key) && max_end >= tasks[i].opened();
        let next = tasks.get(i + 1).is_some_and(|next| {
            (next.opening.0, next.family) == key && next.opened() <= tasks[i].end
        });
        tasks[i].overlap = previous || next;
        max_end = if family == Some(key) {
            max_end.max(tasks[i].end)
        } else {
            tasks[i].end
        };
        family = Some(key);
    }
}

fn active_minutes<'a>(task: &Task<'_>, runs: impl Iterator<Item = &'a T3Run>) -> f64 {
    let mut seen = BTreeSet::new();
    runs.filter_map(|run| {
        let start = run.started_ms?.max(task.opened());
        let end = run.active_end(task.end)?.min(task.end);
        (end > start && seen.insert((run.machine_key.as_str(), run.run_id.as_str())))
            .then(|| minutes(end.saturating_sub(start)))
    })
    .sum()
}

fn task_evidence_request(keys: &EvidenceKeys, pilots: &[String], base: bool) -> Request {
    let mut request = evidence_request(0, 0, 0, true, None, pilots, base);
    if base {
        let parents: Vec<_> = keys
            .parents
            .iter()
            .map(|(host, thread, family)| json!({"host": host, "thread": thread, "family": family}))
            .collect();
        request.params[7] = json!(json!(parents).to_string());
        request.params[8] = json!(u8::from(keys.all_threads));
    }
    request
}

fn load_task_evidence(
    keys: &EvidenceKeys,
    mut query: impl FnMut(&Request) -> Result<QueryResult, Value>,
    mut accept: impl FnMut(QueryResult) -> Result<(), Value>,
) -> Result<(), Value> {
    let mut remaining = keys.pilots.as_slice();
    let mut base_evidence = true;
    while base_evidence || !remaining.is_empty() {
        let mut size = remaining.len();
        let result = loop {
            let mut request = task_evidence_request(keys, &remaining[..size], base_evidence);
            let request_len = |request: &Request| {
                serde_json::to_vec(request)
                    .expect("request serializes")
                    .len()
            };
            if base_evidence && size == 0 && request_len(&request) > MAX_REQUEST_BYTES {
                // Keep exact attribution even when the parent list cannot fit
                // on the query wire. NULL requests the full base lookup.
                request.params[7] = Value::Null;
            }
            if request_len(&request) <= MAX_REQUEST_BYTES {
                let result = query(&request)?;
                if !result.truncated {
                    break result;
                }
                // A thread key can match many runs. Discard partial results
                // and retry with fewer keys, keeping base evidence in one call.
                if size == 0 || (size == 1 && !base_evidence) {
                    return Err(unavailable("snapshot"));
                }
            } else if size == 1 && !base_evidence {
                return Err(unavailable("pilot_keys"));
            }
            size /= 2;
        };
        accept(result)?;
        remaining = &remaining[size..];
        base_evidence = false;
    }
    Ok(())
}

fn spend_request(windows: &[Value], hosts: &str) -> Request {
    let min_dt =
        semon_asi::schema::dt_from_ms(windows.iter().filter_map(|w| w["opened"].as_i64()).min());
    let max_dt =
        semon_asi::schema::dt_from_ms(windows.iter().filter_map(|w| w["ended"].as_i64()).max());
    Request {
        query: semon_asi::read_pricing::task_usage_query(SQL),
        params: vec![
            json!(json!(windows).to_string()),
            json!(hosts),
            json!(min_dt),
            json!(max_dt),
        ],
        limit: 500,
        timeout_ms: 8_000,
        max_bytes: 1024 * 1024,
    }
}

fn load_spend(
    tasks: &mut [Task<'_>],
    hosts: &str,
    manifest: &Manifest,
    now: i64,
    cache: &Mutex<SpendCache>,
    query: impl Fn(&Request) -> Result<QueryResult, Value>,
) -> Result<(), Value> {
    if tasks.is_empty() {
        return Ok(());
    }
    let usage: BTreeMap<_, _> = manifest
        .files_of("agg_task_usage")
        .filter_map(|file| {
            let (date, _) = file
                .path
                .strip_prefix("agg_task_usage/dt=")?
                .split_once('/')?;
            Some((date, (file.path.clone(), file.generation)))
        })
        .collect();
    let mut missing = Vec::new();
    {
        let mut cache = cache.lock().map_err(|_| unavailable("task_spend"))?;
        cache.select(SpendInputs::new(manifest, hosts));
        for (index, task) in tasks.iter_mut().enumerate() {
            let key = SpendWindow::new(task, now, &usage);
            if let Some(spend) = key.as_ref().and_then(|key| {
                cache
                    .windows
                    .get(key)
                    .filter(|spend| spend.valid(key.moving, now))
            }) {
                task.spend = spend.spend;
            } else {
                missing.push((index, key));
            }
        }
    }
    let mut missing = missing.into_iter();
    let mut batch: Vec<_> = missing.by_ref().take(500).collect();
    while !batch.is_empty() {
        let mut size = batch.len();
        let request = loop {
            let windows: Vec<_> = batch[..size]
                .iter()
                .enumerate()
                .map(|(task_index, (index, _))| {
                    let task = &tasks[*index];
                    json!({
                        "task_index": task_index, "host": task.opening.0, "family": task.family,
                        "opened": task.opened(), "ended": task.end, "moving": task.closed.is_none(),
                    })
                })
                .collect();
            let request = spend_request(&windows, hosts);
            if serde_json::to_vec(&request)
                .expect("request serializes")
                .len()
                <= MAX_REQUEST_BYTES
            {
                break request;
            }
            if size == 1 {
                return Err(unavailable("task_windows"));
            }
            size /= 2;
        };
        let result = query(&request)?;
        if result.rows.len() != size {
            return Err(unavailable("task_spend"));
        }
        let mut cache = cache.lock().map_err(|_| unavailable("task_spend"))?;
        cache.select(SpendInputs::new(manifest, hosts));
        for (index, ((task_index, key), row)) in batch.drain(..size).zip(result.rows).enumerate() {
            let [id, tokens, exact, combined, priced, attributed, watermark]: [Value; 7] =
                row.try_into().map_err(|_| unavailable("task_spend"))?;
            if id.as_u64() != Some(index as u64) {
                return Err(unavailable("task_spend"));
            }
            let spend = serde_json::from_value(json!({
                "tokens": tokens, "exactUsd": exact, "exactPlusProxyUsd": combined,
                "pricedTokens": priced, "attributedUsageRows": attributed,
            }))
            .map_err(|_| unavailable("task_spend"))?;
            tasks[task_index].spend = spend;
            if let Some(key) = key {
                let next_eligible_ms =
                    serde_json::from_value(watermark).map_err(|_| unavailable("task_spend"))?;
                cache.insert(
                    key,
                    CachedSpend {
                        spend,
                        evaluated_ms: now,
                        next_eligible_ms,
                    },
                );
            }
        }
        let fill = 500 - batch.len();
        batch.extend(missing.by_ref().take(fill));
    }
    Ok(())
}

#[derive(Default)]
struct Rollup<'a> {
    task_count: usize,
    by_status: BTreeMap<&'a str, usize>,
    planned_count: usize,
    unplanned_count: usize,
    worker_active_minutes: f64,
    tokens: u64,
    exact_usd: f64,
    exact_plus_proxy_usd: f64,
    estimate_minutes: f64,
    actual_wall_clock_minutes: f64,
    concurrent_task_overlap_count: usize,
}

impl Rollup<'_> {
    fn add(&mut self, task: &Task<'_>) {
        self.task_count += 1;
        *self.by_status.entry(task.status).or_default() += 1;
        self.planned_count += usize::from(task.goal().is_some());
        self.unplanned_count += usize::from(task.goal().is_none());
        self.worker_active_minutes += task.active;
        self.tokens += task.spend.tokens;
        self.exact_usd += task.spend.exact_usd;
        self.exact_plus_proxy_usd += task.spend.exact_plus_proxy_usd;
        self.estimate_minutes += task.estimate().unwrap_or_default();
        self.actual_wall_clock_minutes += task.actual().unwrap_or_default();
        self.concurrent_task_overlap_count += usize::from(task.overlap);
    }

    fn render(&self) -> Value {
        json!({
            "taskCount": self.task_count, "byStatus": self.by_status,
            "plannedCount": self.planned_count, "unplannedCount": self.unplanned_count,
            "plannedShare": (self.task_count > 0)
                .then(|| self.planned_count as f64 / self.task_count as f64),
            "unplannedShare": (self.task_count > 0)
                .then(|| self.unplanned_count as f64 / self.task_count as f64),
            "workerActiveMinutes": self.worker_active_minutes, "tokens": self.tokens,
            "exactUsd": self.exact_usd, "exactPlusProxyUsd": self.exact_plus_proxy_usd,
            "estimateMinutes": self.estimate_minutes, "actualWallClockMinutes": self.actual_wall_clock_minutes,
            "concurrentTaskOverlapCount": self.concurrent_task_overlap_count,
        })
    }
}

fn calibration(task: &Task<'_>) -> Option<f64> {
    let estimate = task.estimate().filter(|estimate| *estimate > 0.0)?;
    Some(task.actual()? / estimate)
}

fn render(tasks: &[Task<'_>], now: i64, days: i64, snapshot: String) -> Value {
    let mut totals = Rollup::default();
    let mut goals = BTreeMap::<_, Rollup<'_>>::from([(None, Rollup::default())]);
    let mut lanes = BTreeMap::<_, (Rollup<'_>, Vec<f64>)>::new();
    for task in tasks {
        totals.add(task);
        goals.entry(task.goal()).or_default().add(task);
        let (rollup, ratios) = lanes.entry(task.lane).or_default();
        rollup.add(task);
        ratios.extend(calibration(task));
    }
    let goals: Vec<_> = goals
        .into_iter()
        .map(|(goal, rollup)| {
            json!({
                "goalId": goal, "planned": goal.is_some(), "totals": rollup.render(),
            })
        })
        .collect();
    let lanes: Vec<_> = lanes
        .into_iter()
        .map(|(lane, (rollup, mut ratios))| {
            json!({
                "lane": lane, "totals": rollup.render(), "calibratedTaskCount": ratios.len(),
                "calibrationRatio": median(&mut ratios),
            })
        })
        .collect();
    json!({
        "schema": "semon-analytics-tasks/v1", "generatedAt": timestamp(now),
        "asiSnapshot": snapshot, "windowDays": days, "totals": totals.render(), "byGoal": goals,
        "byLane": lanes, "tasks": tasks.iter().map(Task::render).collect::<Vec<_>>(),
    })
}

pub(crate) fn report(
    backend: &Reports,
    params: &BTreeMap<String, String>,
    now: i64,
) -> Result<Value, Value> {
    let filters = Filters::parse(params, 30, &["status", "goalId", "planned"])?;
    let status = params.get("status").map(String::as_str);
    if status.is_some_and(|status| !matches!(status, "open" | "waiting_on_owner" | "late" | "done"))
    {
        return Err(invalid("status"));
    }
    let goal = params.get("goalId").map(String::as_str);
    if goal.is_some_and(|goal| !valid_token(goal)) {
        return Err(invalid("goalId"));
    }
    let planned = match params.get("planned").map(String::as_str) {
        None | Some("all") => None,
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => return Err(invalid("planned")),
    };
    let manifest = backend.manifest()?;
    let since = now - filters.days * DAY_MS;
    let snapshots = backend.t3_snapshots_window(&manifest, since - 7 * DAY_MS, now)?;
    let lanes = backend.lanes()?;
    let mut openings = BTreeMap::new();
    let mut replies = Replies::new();
    for (host, row) in messages(&snapshots)
        .into_iter()
        .filter(|(_, row)| row.observed_at <= now)
    {
        if row.kind == "task"
            && let Some(id) = row.wb_id.as_deref()
        {
            openings.entry(id).or_insert((host, row));
        }
        if let Some(id) = row.re.as_deref() {
            replies.entry(id).or_default().push((host, row));
        }
    }
    let retained = openings.iter().filter_map(|(&id, &(host, row))| {
        (row.observed_at >= since
            || !after(&replies, id, row.observed_at)
                .iter()
                .any(|(_, reply)| reply.kind == "result"))
        .then_some((host, row))
    });
    // A worker can be dispatched before the task opens and still overlap it.
    let dispatch_start = retained
        .clone()
        .map(|(_, row)| row.observed_at)
        .min()
        .unwrap_or(since)
        - DAY_MS;
    let parents = retained
        .map(|(host, row)| (host, row.thread_id.as_str()))
        .collect();
    let dispatches = TaskDispatches::load(backend.pilot_events(), &parents, dispatch_start)?;
    let chief_needed = openings.iter().any(|(&id, &(_, opening))| {
        let replies = after(&replies, id, opening.observed_at);
        !replies.iter().any(|(_, row)| row.kind == "result")
            && replies
                .iter()
                .any(|(_, row)| row.kind == "decision-request")
    });
    let explicit_chief = chief_needed.then(|| lanes.explicit_chief()).flatten();
    let all_threads = chief_needed && explicit_chief.is_none();
    let mut threads = Threads::from_snapshots(&snapshots);
    let parents = openings
        .values()
        .map(|(host, row)| {
            (
                *host,
                row.thread_id.as_str(),
                threads.family(host, &row.thread_id),
            )
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|(host, thread, family)| (host.into(), thread.into(), family.into()))
        .collect();
    let parts = backend.task_cache.evidence(
        &manifest,
        EvidenceKeys {
            parents,
            pilots: dispatches.keys(),
            all_threads,
        },
        |request| backend.query_snapshot(&manifest, request),
    )?;
    let mut waits = Vec::new();
    let mut runs = Vec::new();
    let mut pilot_runs = Vec::new();
    for part in parts.iter() {
        for row in evidence(part)? {
            match row.kind {
                "thread" => threads.apply(row),
                "wait" if row.first.is_some_and(|issued| issued <= now) => waits.push(row),
                "run"
                    if row.requested.is_some_and(|requested| requested <= now)
                        && row.first.is_some_and(|started| started <= now)
                        && row.second.is_none_or(|ended| ended >= since) =>
                {
                    runs.extend(T3Run::from_task_evidence(row));
                }
                "pilot_run" if row.requested.is_some_and(|requested| requested <= now) => {
                    pilot_runs.extend(T3Run::from_task_evidence(row));
                }
                _ => {}
            }
        }
    }
    let base_run_count = runs.len();
    runs.extend(pilot_runs);
    let mut by_family = BTreeMap::<_, Vec<_>>::new();
    for run in &runs[..base_run_count] {
        if threads.is_subagent(&run.machine_key, &run.thread_id) {
            by_family
                .entry((
                    run.machine_key.as_str(),
                    threads.family(&run.machine_key, &run.thread_id),
                ))
                .or_default()
                .push(run);
        }
    }
    let mut by_parent = BTreeMap::<_, Vec<_>>::new();
    for (parent, run) in dispatches.joined(&runs) {
        by_parent
            .entry((run.machine_key.as_str(), parent))
            .or_default()
            .push(run);
    }
    let chief = explicit_chief.or_else(|| all_threads.then(|| lanes.chief(&threads)).flatten());
    let extracts = extracts(&snapshots);
    let evidence = TaskEvidence {
        replies: &replies,
        extracts: &extracts,
        waits: &waits,
        threads: &threads,
        chief: chief.as_deref(),
    };
    let mut tasks: Vec<_> = openings
        .into_iter()
        .map(|(id, opening)| {
            let (host, row) = opening;
            lifecycle(
                id,
                opening,
                lanes.lane(host, &row.thread_id, &threads),
                &evidence,
                now,
            )
        })
        .collect();
    mark_overlap(&mut tasks);
    tasks.retain(|task| {
        (task.opened() >= since || task.closed.is_none())
            && filters.matches(task.opening.0, task.lane)
            && status.is_none_or(|status| task.status == status)
            && goal.is_none_or(|goal| task.goal() == Some(goal))
            && planned.is_none_or(|planned| task.goal().is_some() == planned)
    });
    for task in &mut tasks {
        task.active = active_minutes(
            task,
            by_parent
                .get(&(task.opening.0, task.opening.1.thread_id.as_str()))
                .into_iter()
                .flatten()
                .chain(
                    by_family
                        .get(&(task.opening.0, task.family))
                        .into_iter()
                        .flatten(),
                )
                .copied(),
        );
    }
    tasks.sort_by_key(|task| (std::cmp::Reverse(task.opened()), task.id));
    let mut hosts = backend.hostnames(&manifest);
    for (origin, identity) in &manifest.origin_identities {
        if let Some((host, _)) = manifest.t3_snapshots.iter().find(|(_, published)| {
            identity.enrollment_id.is_some() && published.enrollment_id == identity.enrollment_id
        }) {
            hosts.insert(origin, host.clone());
        }
    }
    if !tasks.is_empty() && !manifest.task_usage_current() {
        return Err(unavailable("task_usage"));
    }
    let hosts: Vec<_> = hosts
        .into_iter()
        .map(|(machine_key, host)| json!({"machine_key": machine_key, "host": host}))
        .collect();
    load_spend(
        &mut tasks,
        &json!(hosts).to_string(),
        &manifest,
        now,
        &backend.task_cache.spend,
        |request| backend.query(&manifest, request),
    )?;
    Ok(render(
        &tasks,
        now,
        filters.days,
        manifest.generation.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;

    fn message(kind: &str, time: i64) -> WbMessage {
        WbMessage {
            message_id: format!("{kind}-{time}"),
            thread_id: "manager".into(),
            observed_at: time,
            kind: kind.to_owned(),
            wb_id: None,
            re: None,
            from_env: None,
            from_thread: None,
            sender_thread_id: None,
            footer_sent_at: None,
            eta_at: None,
            goal_id: None,
        }
    }

    fn published(table: &str, path: &str, generation: u64) -> semon_asi::FileEntry {
        semon_asi::FileEntry {
            table: table.into(),
            path: path.into(),
            generation,
            level: 0,
            min_row_gen: generation,
            max_row_gen: generation,
            rows: 1,
            bytes: 1,
            memory: 1,
            dead: None,
        }
    }

    fn query_result(rows: Vec<Vec<Value>>) -> QueryResult {
        QueryResult {
            asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
            snapshot: "1".into(),
            row_count: rows.len(),
            rows,
            columns: Vec::new(),
            truncated: false,
            elapsed_ms: 0,
            data_notice: String::new(),
        }
    }

    #[test]
    fn open_spend_expires_at_the_first_eligible_timestamp() {
        let mut cached = CachedSpend {
            spend: Spend::default(),
            evaluated_ms: 10,
            next_eligible_ms: Some(15),
        };
        assert!(!cached.valid(true, 9));
        assert!(cached.valid(true, 14));
        assert!(!cached.valid(true, 15));
        cached.next_eligible_ms = None;
        assert!(cached.valid(true, 15));
    }

    #[test]
    fn spend_reuses_only_matching_window_inputs() {
        let opening = message("task", 3);
        let other_opening = message("task", 4);
        let closed = message("result", 12);
        let evidence = TaskEvidence {
            replies: &Replies::from([("closed", vec![("host", &closed)])]),
            extracts: &Extracts::new(),
            waits: &[],
            threads: &Threads::default(),
            chief: None,
        };
        let now = 2 * DAY_MS;
        let mut tasks = [
            lifecycle("closed", ("host", &opening), "lane", &evidence, now),
            lifecycle("open", ("host", &opening), "lane", &evidence, now),
        ];
        let mut manifest = Manifest::empty();
        manifest.global_files = vec![
            published(
                "agg_task_usage",
                "agg_task_usage/dt=1970-01-01/g1.parquet",
                1,
            ),
            published(
                "agg_task_usage",
                "agg_task_usage/dt=1970-01-03/g1.parquet",
                1,
            ),
            published("dim_price", "dim_price/g1.parquet", 1),
            published("dim_t3_thread", "dim_t3_thread/g1.parquet", 1),
            published("fact_t3_run", "fact_t3_run/g1.parquet", 1),
            published("dim_machine", "dim_machine/g1.parquet", 1),
        ];
        let cache = Mutex::default();
        let run = |tasks: &mut [Task<'_>], manifest: &Manifest, hosts, clock, expected: &[i64]| {
            let looked_up = std::cell::RefCell::new(Vec::new());
            load_spend(tasks, hosts, manifest, clock, &cache, |request| {
                let windows: Vec<Value> =
                    serde_json::from_str(request.params[0].as_str().unwrap()).unwrap();
                looked_up.borrow_mut().extend(
                    windows
                        .iter()
                        .map(|window| window["ended"].as_i64().unwrap()),
                );
                Ok(query_result(
                    windows
                        .iter()
                        .enumerate()
                        .map(|(i, _)| {
                            vec![
                                json!(i),
                                json!(7),
                                json!(0.5),
                                json!(0.75),
                                json!(6),
                                json!(3),
                                Value::Null,
                            ]
                        })
                        .collect(),
                ))
            })
            .unwrap();
            assert_eq!(looked_up.into_inner(), expected);
            assert!(tasks.iter().all(|task| task.spend.tokens == 7
                && task.spend.exact_usd == 0.5
                && task.spend.exact_plus_proxy_usd == 0.75
                && task.spend.priced_tokens == 6
                && task.spend.attributed_usage_rows == 3));
        };
        run(&mut tasks, &manifest, "[]", now, &[12, now]);
        run(&mut tasks, &manifest, "[]", now + 1, &[]);
        manifest.global_files[1].path = "agg_task_usage/dt=1970-01-03/g2.parquet".into();
        manifest.generation += 1;
        run(&mut tasks, &manifest, "[]", now, &[now]);
        for index in [0, 2, 3, 4, 5] {
            manifest.global_files[index].generation += 1;
            run(&mut tasks, &manifest, "[]", now, &[12, now]);
        }
        manifest.active_price_version = Some("another-price".into());
        run(&mut tasks, &manifest, "[]", now, &[12, now]);
        run(&mut tasks, &manifest, "[{}]", now, &[12, now]);
        tasks[0].opening.1 = &other_opening;
        run(&mut tasks, &manifest, "[{}]", now, &[12]);
        tasks[0].closed = Some(13);
        tasks[0].end = 13;
        run(&mut tasks, &manifest, "[{}]", now, &[13]);
        run(&mut tasks, &manifest, "[{}]", now, &[]);
    }

    #[test]
    fn task_evidence_cache_tracks_requested_keys_and_published_files() {
        let mut manifest = Manifest::empty();
        manifest.global_files = vec![
            published("dim_t3_thread", "dim_t3_thread/g1.parquet", 1),
            published(
                "fact_t3_run",
                "fact_t3_run/g1-mhost-2026-12-04-digest.parquet",
                1,
            ),
            published("fact_t3_wait", "fact_t3_wait/g1.parquet", 1),
            published("dim_price", "dim_price/g1.parquet", 1),
            published(
                "fact_t3_run",
                "fact_t3_run/g1-mhost-2026-12-05-digest.parquet",
                1,
            ),
        ];
        let cache = TaskCache::default();
        let lookups = std::cell::Cell::new(0);
        let load = |manifest: &Manifest, parent: &str, pilot: &str| {
            cache
                .evidence(
                    manifest,
                    EvidenceKeys {
                        parents: vec![("host".into(), parent.into(), parent.into())],
                        pilots: vec![pilot.into()],
                        all_threads: false,
                    },
                    |_| {
                        lookups.set(lookups.get() + 1);
                        Ok(query_result(vec![run_evidence_row("pilot_run", &[pilot])]))
                    },
                )
                .unwrap()
        };
        let first = load(&manifest, "manager", "r:worker");
        manifest.generation += 1;
        manifest.global_files[3].generation += 1;
        assert!(Arc::ptr_eq(&first, &load(&manifest, "manager", "r:worker")));
        assert_eq!(lookups.get(), 1);
        assert!(!Arc::ptr_eq(&first, &load(&manifest, "manager", "r:other")));
        assert!(!Arc::ptr_eq(&first, &load(&manifest, "other", "r:worker")));
        for index in [0, 1, 2, 4] {
            manifest.global_files[index].generation += 1;
            assert!(!Arc::ptr_eq(
                &first,
                &load(&manifest, "manager", "r:worker")
            ));
        }
        assert_eq!(lookups.get(), 7);
    }

    #[test]
    fn exact_replies_and_status_precedence_determine_task_lifetime() {
        let mut opening = message("task", 0);
        opening.eta_at = Some(10 * MINUTE);
        let early = message("result", -MINUTE);
        let prefix = message("result", MINUTE);
        let close = message("result", 40 * MINUTE);
        let later = message("result", 50 * MINUTE);
        let revision = message("status", 3 * MINUTE);
        let extract = EtaExtract {
            message_id: revision.message_id.clone(),
            thread_id: revision.thread_id.clone(),
            observed_at: revision.observed_at,
            due_at_utc: Some(20 * MINUTE),
            method: "absolute_utc".into(),
            confidence: "high".into(),
            relative_minutes: None,
            mismatch_minutes: None,
        };
        let mut replies = Replies::from([
            ("task", vec![("other", &prefix)]),
            (
                "task-a",
                vec![
                    ("other", &early),
                    ("local", &revision),
                    ("third", &close),
                    ("other", &later),
                ],
            ),
        ]);
        let extracts = Extracts::from([(
            (
                "local",
                revision.thread_id.as_str(),
                revision.message_id.as_str(),
                revision.observed_at,
            ),
            &extract,
        )]);
        let threads = Threads::default();
        let waits = [Evidence {
            kind: "wait",
            host: "local",
            thread: "manager",
            item: None,
            text: Some("pending"),
            extra: None,
            flag: None,
            first: Some(MINUTE),
            second: None,
            count: None,
            requested: None,
        }];
        let evidence = TaskEvidence {
            replies: &replies,
            extracts: &extracts,
            waits: &waits,
            threads: &threads,
            chief: None,
        };
        let task = lifecycle(
            "task-a",
            ("local", &opening),
            "lane",
            &evidence,
            55 * MINUTE,
        );
        assert_eq!(task.status, "done");
        assert!(task.past_eta);
        assert_eq!(task.closed, Some(40 * MINUTE));
        assert_eq!(task.replies.len(), 3);
        assert_eq!(task.eta.initial, Some(10 * MINUTE));
        assert_eq!(task.eta.current, Some(20 * MINUTE));
        assert_eq!(task.eta.source, Some("text_backfill"));
        assert_eq!(task.eta.revisions, 1);
        assert_eq!(task.eta.compliance()["status"], "missing_footer_eta");
        assert_eq!(task.render()["goalId"], Value::Null);
        let mut second = lifecycle(
            "task-a",
            ("local", &opening),
            "lane",
            &evidence,
            55 * MINUTE,
        );
        second.eta.initial = Some(20 * MINUTE);
        let report = render(&[task, second], 55 * MINUTE, 30, "1".into());
        assert_eq!(report["byGoal"][0]["planned"], false);
        for totals in [
            &report["totals"],
            &report["byGoal"][0]["totals"],
            &report["byLane"][0]["totals"],
        ] {
            assert_eq!(totals["plannedCount"], 0);
            assert_eq!(totals["unplannedCount"], 2);
            assert_eq!(totals["plannedShare"], 0.0);
            assert_eq!(totals["unplannedShare"], 1.0);
            assert!(totals.get("planned").is_none());
            assert!(totals.get("unplanned").is_none());
        }
        let empty = render(&[], 55 * MINUTE, 30, "1".into());
        assert!(empty["totals"]["plannedShare"].is_null());
        assert!(empty["totals"]["unplannedShare"].is_null());
        assert_eq!(report["byLane"][0]["calibrationRatio"], 3.0);
        assert_eq!(report["byLane"][0]["calibratedTaskCount"], 2);

        replies.remove("task-a");
        let mut evidence = TaskEvidence {
            replies: &replies,
            extracts: &extracts,
            waits: &waits,
            threads: &threads,
            chief: None,
        };
        let status = |evidence: &TaskEvidence<'_>, now| {
            lifecycle("task-a", ("local", &opening), "lane", evidence, now).status
        };
        assert_eq!(status(&evidence, 55 * MINUTE), "waiting_on_owner");
        evidence.waits = &[];
        assert_eq!(status(&evidence, 55 * MINUTE), "late");
        assert_eq!(status(&evidence, 10 * MINUTE), "open");
    }

    #[test]
    fn closed_tasks_use_the_eta_at_completion() {
        let opening = message("task", 0);
        let mut revision = message("status", MINUTE);
        revision.eta_at = Some(10 * MINUTE);
        let mut late_status = message("status", 15 * MINUTE);
        late_status.eta_at = Some(30 * MINUTE);
        for (completed_at, past_eta) in [(8 * MINUTE, false), (12 * MINUTE, true)] {
            let result = message("result", completed_at);
            let evidence = TaskEvidence {
                replies: &Replies::from([(
                    "id",
                    vec![
                        ("host", &revision),
                        ("host", &result),
                        ("host", &late_status),
                    ],
                )]),
                extracts: &Extracts::new(),
                waits: &[],
                threads: &Threads::default(),
                chief: None,
            };
            let task = lifecycle("id", ("host", &opening), "lane", &evidence, 20 * MINUTE);
            let rendered = task.render();
            assert_eq!(rendered["status"], "done");
            assert_eq!(rendered["isPastEta"], past_eta);
            assert_eq!(rendered["etaAt"], json!(timestamp(10 * MINUTE)));
            assert_eq!(rendered["etaRevisionCount"], 0);
            assert_eq!(rendered["etaCompliance"]["statusRepliesTotal"], 1);
            assert_eq!(rendered["etaCompliance"]["withFooterEta"], 1);
            assert_eq!(rendered["replies"].as_array().unwrap().len(), 3);
        }
    }

    #[test]
    fn combined_task_evidence_fits_thousands_of_keys_and_keeps_base_and_pilot_runs() {
        let keys: Vec<_> = (0..2_501)
            .map(|index| format!("r:00000000-0000-4000-8000-{index:012}"))
            .collect();
        let measured = task_evidence_request(&EvidenceKeys::default(), &keys[..2_219], true);
        let bytes = serde_json::to_vec(&measured).unwrap().len();
        assert!((80_000..100_000).contains(&bytes), "{bytes} request bytes");

        let long_keys: Vec<_> = keys.iter().map(|key| key.repeat(7)).collect();
        for (keys, expected_queries, truncate_first) in [
            (keys.as_slice(), Some(1), false),
            (keys.as_slice(), Some(3), true),
            (long_keys.as_slice(), None, false),
        ] {
            let mut queries = 0;
            let mut results = Vec::new();
            load_task_evidence(
                &EvidenceKeys {
                    pilots: keys.to_vec(),
                    ..EvidenceKeys::default()
                },
                |request| {
                    queries += 1;
                    assert!(serde_json::to_vec(request).unwrap().len() <= MAX_REQUEST_BYTES);
                    let batch = request.params[5].as_str().unwrap().split(',');
                    let mut rows = Vec::new();
                    if request.params[6] == json!(1) {
                        rows.push(run_evidence_row("run", &["base"]));
                    }
                    rows.push(run_evidence_row(
                        "pilot_run",
                        &batch.map(|key| &key[2..]).collect::<Vec<_>>(),
                    ));
                    Ok(QueryResult {
                        asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
                        snapshot: "1".into(),
                        columns: Vec::new(),
                        row_count: rows.len(),
                        rows,
                        truncated: truncate_first && queries == 1,
                        elapsed_ms: 0,
                        data_notice: String::new(),
                    })
                },
                |result| {
                    results.push(result);
                    Ok(())
                },
            )
            .unwrap();
            if let Some(expected) = expected_queries {
                assert_eq!(queries, expected);
            } else {
                assert!(queries > 1);
            }
            let rows: Vec<_> = results
                .iter()
                .flat_map(|result| evidence(result).unwrap())
                .collect();
            assert_eq!(rows.iter().filter(|row| row.kind == "run").count(), 1);
            assert_eq!(rows[0].item, Some("base"));
            for (row, key) in rows[1..].iter().zip(keys) {
                assert_eq!(row.kind, "pilot_run");
                let run = T3Run::from_task_evidence(*row).unwrap();
                assert_eq!(run.run_id, key[2..]);
                assert_eq!(run.machine_key, "host");
                assert_eq!(run.thread_id, "worker");
                assert_eq!(run.started_ms, Some(0));
                assert_eq!(run.completed_ms, Some(MINUTE));
            }
            assert_eq!(rows.len(), 1 + keys.len());
        }
    }

    fn run_evidence_row(kind: &str, ids: &[&str]) -> Vec<Value> {
        vec![
            json!(kind),
            json!("host"),
            json!(vec!["worker"; ids.len()]),
            json!(ids),
            json!(vec!["completed"; ids.len()]),
            json!(vec!["model"; ids.len()]),
            json!(vec![Value::Null; ids.len()]),
            json!(vec![0; ids.len()]),
            json!(vec![MINUTE; ids.len()]),
            json!(vec![1; ids.len()]),
            json!(vec![0; ids.len()]),
        ]
    }

    #[test]
    fn eta_mismatch_uses_the_footer_due_time_and_worker_intervals_are_deduplicated() {
        let mut eta = Eta::default();
        let extract = EtaExtract {
            message_id: "status".into(),
            thread_id: "manager".into(),
            observed_at: MINUTE,
            due_at_utc: Some(4 * MINUTE),
            method: "absolute_utc".into(),
            confidence: "high".into(),
            relative_minutes: None,
            mismatch_minutes: Some(-11),
        };
        eta.observe(Some(2 * MINUTE), Some(&extract), true);
        assert_eq!(eta.compliance()["status"], "footer_text_mismatch");
        assert_eq!(eta.compliance()["maxMismatchMinutes"], 2);
        let row = message("task", 0);
        let evidence = TaskEvidence {
            replies: &Replies::new(),
            extracts: &Extracts::new(),
            waits: &[],
            threads: &Threads::default(),
            chief: None,
        };
        let task = lifecycle("id", ("host", &row), "lane", &evidence, 3 * MINUTE);
        let run = T3Run::from_task_evidence(Evidence {
            kind: "run",
            host: "host",
            thread: "worker",
            item: Some("run"),
            text: Some("completed"),
            extra: None,
            flag: None,
            first: Some(-MINUTE),
            second: Some(4 * MINUTE),
            count: Some(1),
            requested: Some(-MINUTE),
        })
        .unwrap();
        assert_eq!(active_minutes(&task, [&run, &run].into_iter()), 3.0);
    }
}

#[cfg(test)]
#[path = "analytics_tasks_tests.rs"]
mod spend_tests;
