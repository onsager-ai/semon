//! Fold AWB task lifecycles and attribute activity within their T3 windows.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Condvar, Mutex, PoisonError, Weak},
    time::Instant,
};

use semon_asi::{
    Manifest,
    projection::t3::{EtaExtract, WbMessage, valid_token},
    query::{MAX_REQUEST_BYTES, QueryResult, Request},
};
use serde_json::{Value, json};

use crate::{
    analytics_api::{FileStamp, ReportError, Reports, unavailable},
    analytics_t3_snapshots::{
        DAY_MS, Evidence, Filters, LaneMap, Snapshots, Threads, evidence, evidence_request,
        invalid, median, messages, minutes, timestamp,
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

#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Spend {
    tokens: u64,
    metered_exact_usd: f64,
    metered_proxy_usd: f64,
    subscription_list_usd: f64,
    cache_unknown_tokens: u64,
    unpriced_tokens: u64,
    metered_usage_rows: u64,
    subscription_usage_rows: u64,
    pricing_catalog_version: Option<String>,
    priced_tokens: u64,
    #[serde(skip)]
    attributed_usage_rows: u64,
}

impl Spend {
    fn add(&mut self, other: &Self) {
        self.tokens += other.tokens;
        self.priced_tokens += other.priced_tokens;
        self.cache_unknown_tokens += other.cache_unknown_tokens;
        self.unpriced_tokens += other.unpriced_tokens;
        self.metered_exact_usd += other.metered_exact_usd;
        self.metered_proxy_usd += other.metered_proxy_usd;
        self.subscription_list_usd += other.subscription_list_usd;
        self.metered_usage_rows += other.metered_usage_rows;
        self.subscription_usage_rows += other.subscription_usage_rows;
        self.attributed_usage_rows += other.attributed_usage_rows;
        if other.pricing_catalog_version.is_some() {
            self.pricing_catalog_version
                .clone_from(&other.pricing_catalog_version);
        }
    }

    fn coverage(&self) -> &'static str {
        if self.metered_usage_rows + self.subscription_usage_rows == 0 {
            "none"
        } else if self.priced_tokens == 0 && self.unpriced_tokens > 0 {
            "unpriced"
        } else if self.unpriced_tokens > 0 || self.cache_unknown_tokens > 0 {
            "partial"
        } else {
            "complete"
        }
    }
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
    thread_refs: Arc<Vec<Value>>,
    thread_ref_count: u64,
    native_linked: bool,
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
    all_threads: bool,
    since_day: i64,
}

struct CachedEvidence {
    files: Vec<FileIdentity>,
    keys: EvidenceKeys,
    results: Arc<QueryResult>,
}

const RESPONSE_MAX_ENTRIES: usize = 8;
const RESPONSE_MAX_BYTES: usize = 16 * 1024 * 1024;
const RESPONSE_TTL_MS: i64 = 60_000;

#[derive(Clone)]
struct ResponseKey {
    params: BTreeMap<String, String>,
    generation: u64,
    schema_version: u32,
    config: Vec<Option<FileStamp>>,
    // SnapshotCache already validates file stamps. Weak identities detect a
    // reload without pinning old decoded telemetry outside its memory budget.
    snapshots: Vec<(String, Weak<semon_asi::projection::t3::Snapshot>)>,
    day: i64,
}

impl PartialEq for ResponseKey {
    fn eq(&self, other: &Self) -> bool {
        self.params == other.params
            && self.generation == other.generation
            && self.schema_version == other.schema_version
            && self.config == other.config
            && self.day == other.day
            && self.snapshots.len() == other.snapshots.len()
            && self.snapshots.iter().zip(&other.snapshots).all(
                |((host, snapshot), (other_host, other_snapshot))| {
                    host == other_host && snapshot.ptr_eq(other_snapshot)
                },
            )
    }
}

struct CachedResponse {
    key: ResponseKey,
    body: Vec<u8>,
    evaluated_at: i64,
    inserted: Instant,
}

struct ResponseFlight {
    key: ResponseKey,
    done: Mutex<bool>,
    ready: Condvar,
}

#[derive(Default)]
struct ResponseCache {
    entries: VecDeque<CachedResponse>,
    flights: Vec<Arc<ResponseFlight>>,
}

impl ResponseCache {
    fn load(
        cache: &Mutex<Self>,
        key: ResponseKey,
        now: i64,
        render: impl FnOnce() -> Result<Value, ReportError>,
    ) -> Result<Vec<u8>, ReportError> {
        let _leader = loop {
            let mut cache_guard = cache.lock().map_err(|_| unavailable("tasks_cache"))?;
            cache_guard.entries.retain(|entry| {
                entry.key.day == key.day
                    && now >= entry.evaluated_at
                    && now - entry.evaluated_at < RESPONSE_TTL_MS
                    && entry.inserted.elapsed().as_millis() < RESPONSE_TTL_MS as u128
            });
            if let Some(index) = cache_guard
                .entries
                .iter()
                .position(|entry| entry.key == key)
            {
                let entry = cache_guard
                    .entries
                    .remove(index)
                    .expect("cached response exists");
                let body = entry.body.clone();
                cache_guard.entries.push_back(entry);
                return Ok(body);
            }
            if let Some(flight) = cache_guard.flights.iter().find(|flight| flight.key == key) {
                let flight = Arc::clone(flight);
                drop(cache_guard);
                let done = flight.done.lock().map_err(|_| unavailable("tasks_cache"))?;
                drop(
                    flight
                        .ready
                        .wait_while(done, |done| !*done)
                        .map_err(|_| unavailable("tasks_cache"))?,
                );
                continue;
            }
            let flight = Arc::new(ResponseFlight {
                key: key.clone(),
                done: Mutex::new(false),
                ready: Condvar::new(),
            });
            cache_guard.flights.push(Arc::clone(&flight));
            break ResponseLeader { cache, flight };
        };

        let body = serde_json::to_vec(&render()?).map_err(|_| unavailable("tasks_json"))?;
        if body.len() <= RESPONSE_MAX_BYTES {
            let mut cache_guard = cache.lock().map_err(|_| unavailable("tasks_cache"))?;
            let mut bytes: usize = cache_guard
                .entries
                .iter()
                .map(|entry| entry.body.len())
                .sum();
            while cache_guard.entries.len() >= RESPONSE_MAX_ENTRIES
                || bytes + body.len() > RESPONSE_MAX_BYTES
            {
                bytes -= cache_guard
                    .entries
                    .pop_front()
                    .expect("cache has entries to evict")
                    .body
                    .len();
            }
            cache_guard.entries.push_back(CachedResponse {
                key,
                body: body.clone(),
                evaluated_at: now,
                inserted: Instant::now(),
            });
        }
        Ok(body)
    }
}

struct ResponseLeader<'a> {
    cache: &'a Mutex<ResponseCache>,
    flight: Arc<ResponseFlight>,
}

impl Drop for ResponseLeader<'_> {
    fn drop(&mut self) {
        {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            cache
                .flights
                .retain(|flight| !Arc::ptr_eq(flight, &self.flight));
            *self
                .flight
                .done
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = true;
        }
        self.flight.ready.notify_all();
    }
}

#[derive(Default)]
pub(crate) struct TaskCache {
    responses: Mutex<ResponseCache>,
    spend: Mutex<SpendCache>,
    evidence: Mutex<VecDeque<CachedEvidence>>,
    thread_days: Mutex<VecDeque<CachedThreadDay>>,
}

impl TaskCache {
    fn evidence(
        &self,
        manifest: &Manifest,
        keys: EvidenceKeys,
        query: impl FnOnce(&Request) -> Result<QueryResult, ReportError>,
    ) -> Result<Arc<QueryResult>, ReportError> {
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
        let result = query(&task_evidence_request(&keys))?;
        // Reject invalid packed evidence before storing it.
        evidence(&result)?;
        let results = Arc::new(result);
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
    thread_refs: Arc<Vec<Value>>,
    thread_ref_count: u64,
    native_linked: bool,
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
            "workerActiveMinutes": self.active, "spend": self.spend,
            "rootThreadId": self.family, "threadRefs": self.thread_refs.as_ref(),
            "threadRefCount": self.thread_ref_count,
            "threadRefsTruncated": self.thread_ref_count > self.thread_refs.len() as u64,
            "attribution": {"method": "thread_family_window", "diagnosticOnly": true,
                "overlap": self.overlap, "nativeSessionLinked": self.native_linked},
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
        thread_refs: Arc::default(),
        thread_ref_count: 0,
        native_linked: false,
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

fn active_minutes<'a>(task: &Task<'_>, runs: impl Iterator<Item = &'a Evidence<'a>>) -> f64 {
    runs.filter_map(|run| {
        let start = run.first?.max(task.opened());
        let open = run.flag?;
        let end = run
            .second
            .or_else(|| open.then_some(task.end))?
            .min(task.end);
        (end > start).then(|| minutes(end.saturating_sub(start)))
    })
    .sum()
}

fn task_evidence_request(keys: &EvidenceKeys) -> Request {
    let mut request = evidence_request(keys.since_day, 0, 0, true, None);
    let parents: Vec<_> = keys
        .parents
        .iter()
        .map(|(host, thread, family)| json!({"host": host, "thread": thread, "family": family}))
        .collect();
    request.params[5] = json!(json!(parents).to_string());
    request.params[6] = json!(u8::from(keys.all_threads));
    if serde_json::to_vec(&request)
        .expect("request serializes")
        .len()
        > MAX_REQUEST_BYTES
    {
        // NULL requests all families when the parent list cannot fit on the wire.
        request.params[5] = Value::Null;
    }
    request
}

fn spend_request(windows: &[Value], hosts: &str) -> Request {
    let min_dt =
        semon_asi::schema::dt_from_ms(windows.iter().filter_map(|w| w["opened"].as_i64()).min());
    let max_dt =
        semon_asi::schema::dt_from_ms(windows.iter().filter_map(|w| w["ended"].as_i64()).max());
    Request {
        query: semon_asi::read_pricing::task_spend_query(SQL),
        params: vec![
            json!(json!(windows).to_string()),
            json!(hosts),
            json!(min_dt),
            json!(max_dt),
        ],
        limit: 500,
        timeout_ms: 8_000,
        max_bytes: semon_asi::query::MAX_RESPONSE_BYTES,
    }
}

fn load_spend(
    tasks: &mut [Task<'_>],
    hosts: &str,
    manifest: &Manifest,
    now: i64,
    cache: &Mutex<SpendCache>,
    query: impl Fn(&Request) -> Result<QueryResult, ReportError>,
) -> Result<(), ReportError> {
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
                task.spend = spend.spend.clone();
                task.thread_refs.clone_from(&spend.thread_refs);
                task.thread_ref_count = spend.thread_ref_count;
                task.native_linked = spend.native_linked;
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
                return Err(unavailable("task_windows").into());
            }
            size /= 2;
        };
        let result = query(&request)?;
        if result.rows.len() != size {
            return Err(unavailable("task_spend").into());
        }
        // Emit family refs once per SQL batch rather than once per window.
        let mut family_refs = BTreeMap::new();
        for ((task_index, _), row) in batch[..size].iter().zip(&result.rows) {
            let refs: Vec<Value> = serde_json::from_str(
                row.get(12)
                    .and_then(Value::as_str)
                    .ok_or_else(|| unavailable("task_spend"))?,
            )
            .map_err(|_| unavailable("task_spend"))?;
            if !refs.is_empty() {
                let task = &tasks[*task_index];
                family_refs.insert(
                    (task.opening.0.to_owned(), task.family.to_owned()),
                    Arc::new(refs),
                );
            }
        }
        let mut cache = cache.lock().map_err(|_| unavailable("task_spend"))?;
        cache.select(SpendInputs::new(manifest, hosts));
        for (index, ((task_index, key), row)) in batch.drain(..size).zip(result.rows).enumerate() {
            let [
                id,
                tokens,
                exact,
                proxy,
                priced,
                attributed,
                watermark,
                listed,
                cache_unknown,
                unpriced,
                metered_rows,
                subscription_rows,
                _refs,
                linked,
                ref_count,
            ]: [Value; 15] = row.try_into().map_err(|_| unavailable("task_spend"))?;
            if id.as_u64() != Some(index as u64) {
                return Err(unavailable("task_spend").into());
            }
            let spend = serde_json::from_value(json!({
                "tokens": tokens, "meteredExactUsd": exact, "meteredProxyUsd": proxy,
                "subscriptionListUsd": listed, "cacheUnknownTokens": cache_unknown,
                "unpricedTokens": unpriced, "meteredUsageRows": metered_rows,
                "subscriptionUsageRows": subscription_rows, "pricingCatalogVersion": manifest.active_price_version,
                "pricedTokens": priced,
            }))
            .map_err(|_| unavailable("task_spend"))?;
            let mut spend: Spend = spend;
            spend.attributed_usage_rows = attributed
                .as_u64()
                .ok_or_else(|| unavailable("task_spend"))?;
            let task = &tasks[task_index];
            let refs = family_refs
                .get(&(task.opening.0.to_owned(), task.family.to_owned()))
                .cloned()
                .unwrap_or_default();
            let native_linked = linked.as_bool().ok_or_else(|| unavailable("task_spend"))?;
            let thread_ref_count = ref_count
                .as_u64()
                .ok_or_else(|| unavailable("task_spend"))?;
            tasks[task_index].thread_ref_count = thread_ref_count;
            tasks[task_index].spend = spend.clone();
            tasks[task_index].thread_refs.clone_from(&refs);
            tasks[task_index].native_linked = native_linked;
            if let Some(key) = key {
                let next_eligible_ms =
                    serde_json::from_value(watermark).map_err(|_| unavailable("task_spend"))?;
                cache.insert(
                    key,
                    CachedSpend {
                        spend,
                        evaluated_ms: now,
                        next_eligible_ms,
                        thread_refs: refs,
                        thread_ref_count,
                        native_linked,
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
    spend: Spend,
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
        self.spend.add(&task.spend);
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
            "workerActiveMinutes": self.worker_active_minutes,
            "diagnosticWindowSpend": self.spend, "diagnosticOnly": true,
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
        "schema": "semon-analytics-tasks/v2", "generatedAt": timestamp(now),
        "asiSnapshot": snapshot, "windowDays": days, "totals": totals.render(), "byGoal": goals,
        "taskRollupScope": "page", "byLane": lanes, "tasks": tasks.iter().map(Task::render).collect::<Vec<_>>(),
    })
}

// The public thread page is independent of SQL transport pages; overhead
// always covers the entire period.
const THREAD_BATCH: usize = 500;

#[cfg(test)]
fn thread_request(since: i64, now: i64, hosts: &str, after: (&str, &str)) -> Request {
    Request {
        query: semon_asi::read_pricing::task_spend_query(include_str!(
            "analytics_thread_spend.sql"
        )),
        params: vec![
            json!(since),
            json!(hosts),
            json!(semon_asi::schema::dt_from_ms(Some(since))),
            json!(semon_asi::schema::dt_from_ms(Some(now))),
            json!(now),
            json!(after.0),
            json!(after.1),
        ],
        limit: THREAD_BATCH + 1,
        timeout_ms: 8_000,
        max_bytes: 1024 * 1024,
    }
}

#[derive(Default)]
struct LaneSpend {
    child: Spend,
    root: Spend,
    unlinked: Spend,
    thread_count: u64,
    child_count: u64,
    root_count: u64,
    unlinked_count: u64,
    unpriced_count: u64,
}

fn share(part: f64, whole: f64) -> Option<f64> {
    (whole > 0.0).then(|| part / whole)
}

impl LaneSpend {
    fn add(&mut self, spend: &Spend, child: bool, linked: bool) {
        self.child
            .pricing_catalog_version
            .clone_from(&spend.pricing_catalog_version);
        self.root
            .pricing_catalog_version
            .clone_from(&spend.pricing_catalog_version);
        self.thread_count += 1;
        if child {
            self.child_count += 1;
            self.child.add(spend);
        } else {
            self.root_count += 1;
            self.root.add(spend);
        }
        if !linked {
            self.unlinked_count += 1;
            self.unlinked.add(spend);
        }
        if spend.unpriced_tokens > 0 {
            self.unpriced_count += 1;
        }
    }

    fn render(&self) -> Value {
        let mut total = self.child.clone();
        total.add(&self.root);
        let shares = |spend: &Spend| {
            json!({
                "tokens": share(spend.tokens as f64, total.tokens as f64),
                "meteredExactUsd": share(spend.metered_exact_usd, total.metered_exact_usd),
                "meteredProxyUsd": share(spend.metered_proxy_usd, total.metered_proxy_usd),
                "subscriptionListUsd": share(spend.subscription_list_usd, total.subscription_list_usd),
            })
        };
        json!({"delegatedChildSpend": self.child, "rootOverheadSpend": self.root,
            "threadCount": self.thread_count, "delegatedChildThreadCount": self.child_count,
            "rootThreadCount": self.root_count, "unlinkedThreadCount": self.unlinked_count,
            "unpricedThreadCount": self.unpriced_count,
            "coverageShares": {"attributed": shares(&self.child), "overhead": shares(&self.root),
                "unlinked": shares(&self.unlinked),
                "unpriced": {"tokens": share(total.unpriced_tokens as f64, total.tokens as f64),
                    "meteredExactUsd": null, "meteredProxyUsd": null, "subscriptionListUsd": null}}})
    }
}

struct ThreadReport {
    threads: Vec<Value>,
    overhead: BTreeMap<Option<String>, LaneSpend>,
    total: LaneSpend,
    count: usize,
    remaining: usize,
}

// SQL transport pages are independent of the public 500-thread page.
const THREAD_SQL_BATCH: usize = 4000;
const THREAD_FAMILY_BATCH: usize = 500;

type ThreadKey = (String, String);
type ThreadMetadata = [Value; 7];
type ThreadTotals = BTreeMap<ThreadKey, (ThreadMetadata, Spend)>;
type NativeKey = (String, Option<String>, String);

struct UsageSpend {
    host: String,
    is_turn: bool,
    link_id: Option<String>,
    harness: Option<String>,
    spend: Spend,
}

#[derive(Eq, PartialEq)]
struct ThreadDayKey {
    dt: String,
    hosts: String,
    active_price: Option<String>,
    files: Vec<FileIdentity>,
}

struct CachedThreadDay {
    key: ThreadDayKey,
    rows: Arc<Vec<UsageSpend>>,
}

impl ThreadDayKey {
    fn new(manifest: &Manifest, dt: String, hosts: &str) -> Self {
        let mut files = published_files(
            manifest,
            &["dim_machine", "dim_price", "dim_price_override"],
        );
        let prefix = format!("agg_task_usage/dt={dt}/");
        files.extend(
            manifest
                .files_of("agg_task_usage")
                .filter(|file| file.path.starts_with(&prefix))
                .map(|file| (file.path.clone(), file.generation)),
        );
        files.sort_unstable();
        Self {
            dt,
            hosts: hosts.into(),
            active_price: manifest.active_price_version.clone(),
            files,
        }
    }
}

fn thread_sql(query: String, params: Vec<Value>) -> Request {
    Request {
        query,
        params,
        limit: THREAD_SQL_BATCH + 1,
        timeout_ms: 8_000,
        max_bytes: semon_asi::query::MAX_RESPONSE_BYTES - 1024,
    }
}

fn thread_families_request(after: &(String, String), since: i64, now: i64) -> Request {
    Request {
        query: include_str!("analytics_thread_families.sql").into(),
        params: vec![json!(after.0), json!(after.1), json!(since), json!(now)],
        limit: THREAD_FAMILY_BATCH,
        timeout_ms: 8_000,
        max_bytes: semon_asi::query::MAX_RESPONSE_BYTES - 1024,
    }
}

fn thread_days_request(
    start: i64,
    end: i64,
    hosts: &str,
    dates: &[String],
    after: Option<&[Value]>,
) -> Request {
    thread_sql(
        semon_asi::read_pricing::task_spend_query(include_str!("analytics_thread_day.sql")),
        vec![
            json!(start),
            json!(hosts),
            json!(json!(dates).to_string()),
            json!(end),
            json!(i64::from(after.is_none())),
            after.map_or(json!(""), |key| key[0].clone()),
            after.map_or(json!(""), |key| key[1].clone()),
            after.map_or(json!("false"), |key| json!(key[2].to_string())),
            after.map_or(json!(""), |key| key[3].clone()),
            after.map_or(Value::Null, |key| key[4].clone()),
        ],
    )
}

fn has_thread_usage(manifest: &Manifest, dt: &str) -> bool {
    let prefix = format!("agg_task_usage/dt={dt}/");
    // Empty manifests also serve direct queries over in-memory test tables.
    manifest.files_of("agg_task_usage").next().is_none()
        || manifest
            .files_of("agg_task_usage")
            .any(|file| file.path.starts_with(&prefix))
}

impl TaskCache {
    fn thread_day(&self, key: &ThreadDayKey) -> Result<Option<Arc<Vec<UsageSpend>>>, ReportError> {
        let mut entries = self
            .thread_days
            .lock()
            .map_err(|_| unavailable("thread_spend"))?;
        let Some(index) = entries.iter().position(|entry| &entry.key == key) else {
            return Ok(None);
        };
        let entry = entries.remove(index).expect("entry exists");
        let rows = Arc::clone(&entry.rows);
        entries.push_back(entry);
        Ok(Some(rows))
    }

    fn insert_thread_day(
        &self,
        key: ThreadDayKey,
        rows: Arc<Vec<UsageSpend>>,
    ) -> Result<(), ReportError> {
        let mut entries = self
            .thread_days
            .lock()
            .map_err(|_| unavailable("thread_spend"))?;
        // Replace stale generations of a day rather than retaining both.
        entries.retain(|entry| entry.key.dt != key.dt || entry.key.hosts != key.hosts);
        entries.push_back(CachedThreadDay { key, rows });
        while entries.len() > 128 {
            entries.pop_front();
        }
        Ok(())
    }
}

fn thread_usage_days(
    manifest: &Manifest,
    start: i64,
    end: i64,
    hosts: &str,
    dates: &[String],
    query: &impl Fn(&Request) -> Result<QueryResult, ReportError>,
) -> Result<BTreeMap<String, Vec<UsageSpend>>, ReportError> {
    // Retain queried dates with no rows so empty results are cached too.
    let mut days: BTreeMap<_, Vec<_>> = dates.iter().map(|dt| (dt.clone(), Vec::new())).collect();
    let mut after: Option<Vec<Value>> = None;
    loop {
        let result = query(&thread_days_request(
            start,
            end,
            hosts,
            dates,
            after.as_deref(),
        ))?;
        if result.truncated {
            return Err(ReportError::Unavailable(unavailable("thread_spend")));
        }
        let size = result.rows.len();
        for row in result.rows {
            let [
                dt,
                host,
                is_turn,
                link_id,
                harness,
                tokens,
                priced,
                cache_unknown,
                unpriced,
                exact,
                proxy,
                listed,
                metered_rows,
                subscription_rows,
            ]: [Value; 14] = row.try_into().map_err(|_| unavailable("thread_spend"))?;
            after = Some(vec![
                dt.clone(),
                host.clone(),
                is_turn.clone(),
                link_id.clone(),
                harness.clone(),
            ]);
            let spend = serde_json::from_value(json!({"tokens": tokens, "pricedTokens": priced,
                "cacheUnknownTokens": cache_unknown, "unpricedTokens": unpriced,
                "meteredExactUsd": exact, "meteredProxyUsd": proxy, "subscriptionListUsd": listed,
                "meteredUsageRows": metered_rows, "subscriptionUsageRows": subscription_rows,
                "pricingCatalogVersion": manifest.active_price_version}))
            .map_err(|_| unavailable("thread_spend"))?;
            let rows = days
                .get_mut(dt.as_str().ok_or_else(|| unavailable("thread_spend"))?)
                .ok_or_else(|| unavailable("thread_spend"))?;
            rows.push(UsageSpend {
                host: host
                    .as_str()
                    .ok_or_else(|| unavailable("thread_spend"))?
                    .into(),
                is_turn: is_turn
                    .as_bool()
                    .ok_or_else(|| unavailable("thread_spend"))?,
                link_id: serde_json::from_value(link_id)
                    .map_err(|_| unavailable("thread_spend"))?,
                harness: serde_json::from_value(harness)
                    .map_err(|_| unavailable("thread_spend"))?,
                spend,
            });
        }
        if size < THREAD_SQL_BATCH {
            break;
        }
    }
    Ok(days)
}

fn thread_day(
    cache: &TaskCache,
    manifest: &Manifest,
    start: i64,
    end: i64,
    hosts: &str,
    closed: bool,
    query: &impl Fn(&Request) -> Result<QueryResult, ReportError>,
) -> Result<Arc<Vec<UsageSpend>>, ReportError> {
    let dt = semon_asi::schema::dt_from_ms(Some(start));
    if !has_thread_usage(manifest, &dt) {
        return Ok(Arc::default());
    }
    let key = ThreadDayKey::new(manifest, dt.clone(), hosts);
    if closed && let Some(rows) = cache.thread_day(&key)? {
        return Ok(rows);
    }
    let mut days = thread_usage_days(
        manifest,
        start,
        end,
        hosts,
        std::slice::from_ref(&dt),
        query,
    )?;
    let rows = Arc::new(days.remove(&dt).expect("requested day exists"));
    if closed {
        cache.insert_thread_day(key, Arc::clone(&rows))?;
    }
    Ok(rows)
}

fn thread_totals(
    cache: &TaskCache,
    manifest: &Manifest,
    since: i64,
    now: i64,
    hosts: &str,
    query: impl Fn(&Request) -> Result<QueryResult, ReportError>,
) -> Result<ThreadTotals, ReportError> {
    let mut families = BTreeMap::new();
    let mut after = (String::new(), String::new());
    loop {
        let result = query(&thread_families_request(&after, since, now))?;
        if result.truncated {
            return Err(ReportError::Unavailable(unavailable("thread_spend")));
        }
        let size = result.rows.len();
        for row in result.rows {
            let [
                host,
                thread,
                root,
                parent,
                role,
                workspace,
                repo,
                linked,
                active,
            ]: [Value; 9] = row.try_into().map_err(|_| unavailable("thread_spend"))?;
            after = (
                host.as_str()
                    .ok_or_else(|| unavailable("thread_spend"))?
                    .into(),
                thread
                    .as_str()
                    .ok_or_else(|| unavailable("thread_spend"))?
                    .into(),
            );
            families.insert(
                after.clone(),
                [root, parent, role, workspace, repo, linked, active],
            );
        }
        if size < THREAD_FAMILY_BATCH {
            break;
        }
    }
    let mut links: BTreeMap<NativeKey, String> = BTreeMap::new();
    let mut after: Option<Vec<Value>> = None;
    loop {
        let result = query(&thread_sql(
            include_str!("analytics_thread_links.sql").into(),
            vec![
                json!(i64::from(after.is_none())),
                after.as_ref().map_or(json!(""), |key| key[0].clone()),
                after.as_ref().map_or(json!(""), |key| key[2].clone()),
                after.as_ref().map_or(Value::Null, |key| key[1].clone()),
            ],
        ))?;
        if result.truncated {
            return Err(ReportError::Unavailable(unavailable("thread_spend")));
        }
        let size = result.rows.len();
        for row in result.rows {
            after = Some(row.clone());
            let [host, provider, native, thread]: [Value; 4] =
                row.try_into().map_err(|_| unavailable("thread_spend"))?;
            links.insert(
                (
                    host.as_str()
                        .ok_or_else(|| unavailable("thread_spend"))?
                        .into(),
                    serde_json::from_value(provider).map_err(|_| unavailable("thread_spend"))?,
                    native
                        .as_str()
                        .ok_or_else(|| unavailable("thread_spend"))?
                        .into(),
                ),
                thread
                    .as_str()
                    .ok_or_else(|| unavailable("thread_spend"))?
                    .into(),
            );
        }
        if size < THREAD_SQL_BATCH {
            break;
        }
    }
    let mut totals: ThreadTotals = families
        .iter()
        .filter(|(_, row)| row[6] == true)
        .map(|(key, row)| {
            (
                key.clone(),
                (
                    row.clone(),
                    Spend {
                        pricing_catalog_version: manifest.active_price_version.clone(),
                        ..Spend::default()
                    },
                ),
            )
        })
        .collect();
    let mut slices = Vec::new();
    let mut missing = Vec::new();
    let mut start = since;
    while start < now {
        let next_day = (start.div_euclid(DAY_MS) + 1) * DAY_MS;
        let end = next_day.min(now);
        let dt = semon_asi::schema::dt_from_ms(Some(start));
        if has_thread_usage(manifest, &dt) {
            let closed = start.rem_euclid(DAY_MS) == 0 && end == next_day;
            if closed {
                let key = ThreadDayKey::new(manifest, dt, hosts);
                if let Some(rows) = cache.thread_day(&key)? {
                    slices.push(rows);
                } else {
                    missing.push(key);
                }
            } else {
                slices.push(thread_day(
                    cache, manifest, start, end, hosts, false, &query,
                )?);
            }
        }
        start = end;
    }
    if !missing.is_empty() {
        let dates: Vec<_> = missing.iter().map(|key| key.dt.clone()).collect();
        let mut days = thread_usage_days(manifest, since, now, hosts, &dates, &query)?;
        for key in missing {
            let rows = Arc::new(days.remove(&key.dt).expect("requested day exists"));
            cache.insert_thread_day(key, Arc::clone(&rows))?;
            slices.push(rows);
        }
    }
    for rows in slices {
        for row in rows.iter() {
            let Some(link) = row.link_id.as_ref() else {
                continue;
            };
            let thread = if row.is_turn {
                Some(link)
            } else {
                links.get(&(row.host.clone(), row.harness.clone(), link.clone()))
            };
            let Some(key) = thread.map(|thread| (row.host.clone(), thread.clone())) else {
                continue;
            };
            let Some(metadata) = families.get(&key) else {
                continue;
            };
            totals
                .entry(key)
                .or_insert_with(|| (metadata.clone(), Spend::default()))
                .1
                .add(&row.spend);
        }
    }
    Ok(totals)
}

fn load_threads(
    backend: &Reports,
    manifest: &Manifest,
    filters: &Filters<'_>,
    lanes: &crate::analytics_t3_snapshots::LaneMap,
    hosts: &str,
    now: i64,
    after: (&str, &str),
) -> Result<ThreadReport, ReportError> {
    let mut report = ThreadReport {
        threads: Vec::new(),
        overhead: BTreeMap::new(),
        total: LaneSpend::default(),
        count: 0,
        remaining: 0,
    };
    let since = now - filters.days * DAY_MS;
    let threads = thread_totals(
        &backend.task_cache,
        manifest,
        since,
        now,
        hosts,
        |request| backend.query(manifest, request),
    )?;
    for ((host, thread), (metadata, spend)) in threads {
        let [root, parent, role, workspace, repo, linked, _active] = metadata;
        let linked = linked
            .as_bool()
            .ok_or_else(|| unavailable("thread_spend"))?;
        let lane = lanes.lane_for_scope(
            host.as_str(),
            thread.as_str(),
            root.as_str(),
            workspace.as_str(),
            repo.as_str(),
        );
        if !filters.matches(host.as_str(), lane) {
            continue;
        }
        let lane = (lane != "unattributed").then(|| lane.to_owned());
        let child = role == "delegated_child";
        report
            .overhead
            .entry(lane.clone())
            .or_default()
            .add(&spend, child, linked);
        report.total.add(&spend, child, linked);
        if (host.as_str(), thread.as_str()) > after {
            report.remaining += 1;
        }
        if (host.as_str(), thread.as_str()) > after && report.threads.len() < THREAD_BATCH {
            report.threads.push(json!({"host": host, "threadId": thread, "rootThreadId": root,
                    "parentThreadId": parent, "threadRole": role, "lane": lane,
                    "spend": spend, "nativeSessionLinked": linked, "costAttributionCoverage": spend.coverage()}));
        }
        report.count += 1;
    }
    Ok(report)
}

fn task_page_len(tasks: &[Task<'_>]) -> usize {
    let mut bytes = 0;
    let mut page_len = 0;
    for task in tasks {
        let size = serde_json::to_vec(&task.render())
            .expect("task serializes")
            .len();
        if page_len > 0 && bytes + size > 1024 * 1024 {
            break;
        }
        bytes += size;
        page_len += 1;
    }
    page_len
}

pub(crate) fn report(
    backend: &Reports,
    params: &BTreeMap<String, String>,
    now: i64,
) -> Result<Vec<u8>, Value> {
    let filters = Filters::parse(
        params,
        30,
        &[
            "status",
            "goalId",
            "planned",
            "asOfMs",
            "afterHost",
            "afterThreadId",
            "afterTaskId",
        ],
    )?;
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
    let evaluated_at = evaluation_time(params, now)?;
    let key = |name: &str| -> Result<Option<&str>, Value> {
        params
            .get(name)
            .map(|value| {
                if valid_token(value) {
                    Ok(value.as_str())
                } else {
                    Err(invalid(name))
                }
            })
            .transpose()
    };
    let after_host = key("afterHost")?;
    let after_thread = key("afterThreadId")?;
    if after_host.is_some() != after_thread.is_some() {
        return Err(invalid("afterThreadId"));
    }
    let selection = TaskSelection {
        status,
        goal,
        planned,
        after_thread: (after_host.unwrap_or(""), after_thread.unwrap_or("")),
        after_task: key("afterTaskId")?,
    };
    // Validate arguments and admit current sources even on a response-cache hit.
    let mut normalized = params.clone();
    normalized.insert("days".into(), filters.days.to_string());
    if let Some(host) = &filters.host {
        normalized.insert("host".into(), host.clone());
    }
    if planned.is_none() {
        normalized.remove("planned");
    }
    if params.contains_key("asOfMs") {
        normalized.insert("asOfMs".into(), evaluated_at.to_string());
    }
    backend.with_snapshot(|manifest| {
        let snapshots = backend.t3_snapshots_window(
            manifest,
            evaluated_at - (filters.days + 7) * DAY_MS,
            evaluated_at,
        )?;
        let config = backend.task_config_stamps()?;
        let lanes = backend.lanes()?;
        let key = ResponseKey {
            params: normalized.clone(),
            generation: manifest.generation,
            schema_version: manifest.schema_version,
            config,
            snapshots: snapshots
                .iter()
                .map(|(host, snapshot)| (host.clone(), Arc::downgrade(snapshot)))
                .collect(),
            day: now.div_euclid(DAY_MS),
        };
        // A single tasks miss owns the loader. Other requests wait and recheck,
        // sharing both SQL execution and JSON serialization for identical inputs.
        ResponseCache::load(&backend.task_cache.responses, key, now, || {
            report_at(
                backend,
                manifest,
                &filters,
                &selection,
                evaluated_at,
                &snapshots,
                &lanes,
            )
        })
    })
}

// Keep rolling windows, lifecycle state and spend fixed across continuation requests.
fn evaluation_time(params: &BTreeMap<String, String>, now: i64) -> Result<i64, Value> {
    match params.get("asOfMs") {
        Some(value) => value
            .parse::<i64>()
            .ok()
            .filter(|at| *at >= 0 && *at <= now)
            .ok_or_else(|| invalid("asOfMs")),
        None if ["afterHost", "afterThreadId", "afterTaskId"]
            .iter()
            .any(|key| params.contains_key(*key)) =>
        {
            Err(invalid("asOfMs"))
        }
        None => Ok(now),
    }
}

struct TaskSelection<'a> {
    status: Option<&'a str>,
    goal: Option<&'a str>,
    planned: Option<bool>,
    after_thread: (&'a str, &'a str),
    after_task: Option<&'a str>,
}

fn report_at(
    backend: &Reports,
    manifest: &Manifest,
    filters: &Filters<'_>,
    selection: &TaskSelection<'_>,
    now: i64,
    snapshots: &Snapshots,
    lanes: &LaneMap,
) -> Result<Value, ReportError> {
    let TaskSelection {
        status,
        goal,
        planned,
        after_thread,
        after_task,
    } = *selection;
    let since = now - filters.days * DAY_MS;
    let mut openings = BTreeMap::new();
    let mut replies = Replies::new();
    for (host, row) in messages(snapshots)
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
    let chief_needed = openings.iter().any(|(&id, &(_, opening))| {
        let replies = after(&replies, id, opening.observed_at);
        !replies.iter().any(|(_, row)| row.kind == "result")
            && replies
                .iter()
                .any(|(_, row)| row.kind == "decision-request")
    });
    let explicit_chief = chief_needed.then(|| lanes.explicit_chief()).flatten();
    let all_threads = chief_needed && explicit_chief.is_none();
    let mut threads = Threads::from_snapshots(snapshots);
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
    let result = backend.task_cache.evidence(
        manifest,
        EvidenceKeys {
            parents,
            all_threads,
            since_day: since.div_euclid(DAY_MS) * DAY_MS,
        },
        |request| backend.query(manifest, request),
    )?;
    let mut waits = Vec::new();
    let mut runs = Vec::new();
    for row in evidence(&result)? {
        match row.kind {
            "thread" => threads.apply(row),
            "wait" if row.first.is_some_and(|issued| issued <= now) => waits.push(row),
            "run"
                if row.requested.is_some_and(|requested| requested <= now)
                    && row.first.is_some_and(|started| started <= now)
                    && row.second.is_none_or(|ended| ended >= since) =>
            {
                runs.push(row);
            }
            _ => {}
        }
    }
    let mut by_family = BTreeMap::<_, Vec<_>>::new();
    for run in &runs {
        by_family
            .entry((run.host, run.thread))
            .or_default()
            .push(run);
    }
    let chief = explicit_chief.or_else(|| all_threads.then(|| lanes.chief(&threads)).flatten());
    let extracts = extracts(snapshots);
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
            by_family
                .get(&(task.opening.0, task.family))
                .into_iter()
                .flatten()
                .copied(),
        );
    }
    tasks.sort_by_key(|task| (std::cmp::Reverse(task.opened()), task.id));
    let mut hosts = backend.hostnames(manifest);
    for (origin, identity) in &manifest.origin_identities {
        if let Some((host, _)) = manifest.t3_snapshots.iter().find(|(_, published)| {
            identity.enrollment_id.is_some() && published.enrollment_id == identity.enrollment_id
        }) {
            hosts.insert(origin, host.clone());
        }
    }
    if !manifest.task_usage_current() {
        return Err(unavailable("task_usage").into());
    }
    let hosts: Vec<_> = hosts
        .into_iter()
        .map(|(machine_key, host)| json!({"machine_key": machine_key, "host": host}))
        .collect();
    let task_count = tasks.len();
    if let Some(after) = after_task {
        let key = tasks
            .iter()
            .find(|task| task.id == after)
            .map(|task| (std::cmp::Reverse(task.opened()), task.id))
            .ok_or_else(|| invalid("afterTaskId"))?;
        tasks.retain(|task| (std::cmp::Reverse(task.opened()), task.id) > key);
    }
    let remaining_tasks = tasks.len();
    let mut tasks: Vec<_> = tasks.into_iter().take(100).collect();
    load_spend(
        &mut tasks,
        &json!(hosts).to_string(),
        manifest,
        now,
        &backend.task_cache.spend,
        |request| backend.query(manifest, request),
    )?;
    let page_len = task_page_len(&tasks);
    tasks.truncate(page_len);
    let threads = load_threads(
        backend,
        manifest,
        filters,
        lanes,
        &json!(hosts).to_string(),
        now,
        after_thread,
    )?;
    let mut report = render(&tasks, now, filters.days, manifest.generation.to_string());
    report["threads"] = json!(&threads.threads);
    report["laneOverhead"] = json!({"totals": threads.total.render(),
        "byLane": threads.overhead.into_iter().map(|(lane, spend)| {
            let mut row = spend.render(); row["lane"] = json!(lane); row
        }).collect::<Vec<_>>()});
    report["asOfMs"] = json!(now);
    report["windowStartMs"] = json!(since);
    report["windowEndMs"] = json!(now);
    report["pagination"] = json!({
        "threads": {"limit": THREAD_BATCH, "totalCount": threads.count,
            "nextCursor": threads.threads.last().filter(|_| threads.remaining > THREAD_BATCH)
                .map(|row| json!({"asOfMs": now, "afterHost": row["host"], "afterThreadId": row["threadId"]}))},
        "tasks": {"limit": 100, "totalCount": task_count,
            "nextCursor": tasks.last().filter(|_| remaining_tasks > page_len)
                .map(|task| json!({"asOfMs": now, "afterTaskId": task.id}))}});
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;

    pub(super) fn message(kind: &str, time: i64) -> WbMessage {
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

    pub(super) fn published(table: &str, path: &str, generation: u64) -> semon_asi::FileEntry {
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
            thread_refs: Arc::default(),
            thread_ref_count: 0,
            native_linked: false,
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
                                json!(1.25),
                                json!(0),
                                json!(1),
                                json!(2),
                                json!(1),
                                json!(if i == 0 { r#"[{"host":"host","threadId":"child","parentThreadId":"manager","threadRole":"delegated_child"}]"# } else { "[]" }),
                                json!(true),
                                json!(1),
                            ]
                        })
                        .collect(),
                ))
            })
            .unwrap();
            assert_eq!(looked_up.into_inner(), expected);
            assert!(tasks.iter().all(|task| task.spend.tokens == 7
                && task.spend.metered_exact_usd == 0.5
                && task.spend.metered_proxy_usd == 0.75
                && task.spend.priced_tokens == 6
                && task.spend.attributed_usage_rows == 3
                && task.thread_refs.len() == 1
                && task.native_linked));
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
        let load = |manifest: &Manifest, parent: &str, all_threads, since_day| {
            cache
                .evidence(
                    manifest,
                    EvidenceKeys {
                        parents: vec![("host".into(), parent.into(), parent.into())],
                        all_threads,
                        since_day,
                    },
                    |_| {
                        lookups.set(lookups.get() + 1);
                        Ok(query_result(Vec::new()))
                    },
                )
                .unwrap()
        };
        let first = load(&manifest, "manager", false, 0);
        manifest.generation += 1;
        manifest.global_files[3].generation += 1;
        assert!(Arc::ptr_eq(&first, &load(&manifest, "manager", false, 0)));
        assert_eq!(lookups.get(), 1);
        assert!(!Arc::ptr_eq(&first, &load(&manifest, "manager", true, 0)));
        assert!(!Arc::ptr_eq(&first, &load(&manifest, "other", false, 0)));
        assert!(!Arc::ptr_eq(
            &first,
            &load(&manifest, "manager", false, DAY_MS)
        ));
        for index in [0, 1, 2, 4] {
            manifest.global_files[index].generation += 1;
            assert!(!Arc::ptr_eq(&first, &load(&manifest, "manager", false, 0)));
        }
        assert_eq!(lookups.get(), 8);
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
    fn oversized_task_parent_lookup_requests_all_families() {
        let keys = EvidenceKeys {
            parents: (0..5_000)
                .map(|i| ("host".into(), format!("thread-{i}"), "family".into()))
                .collect(),
            all_threads: false,
            since_day: 0,
        };
        let request = task_evidence_request(&keys);
        assert_eq!(request.params[5], Value::Null);
        assert!(serde_json::to_vec(&request).unwrap().len() <= MAX_REQUEST_BYTES);
    }

    #[test]
    fn eta_mismatch_uses_the_footer_due_time_and_worker_intervals() {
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
        let run = Evidence {
            kind: "run",
            host: "host",
            thread: "worker",
            item: Some("run"),
            text: None,
            extra: None,
            flag: Some(false),
            first: Some(-MINUTE),
            second: Some(4 * MINUTE),
            count: Some(1),
            requested: Some(-MINUTE),
        };
        assert_eq!(active_minutes(&task, [&run].into_iter()), 3.0);
    }
}

#[cfg(test)]
#[path = "analytics_tasks_tests.rs"]
mod spend_tests;
