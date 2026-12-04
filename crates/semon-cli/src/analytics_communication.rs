//! Report body-free T3 communication, queue and owner-wait observations.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use chrono::{DateTime, Utc};
use semon_asi::projection::t3::{PromptTriageEntry, Snapshot};
use serde_json::{Value, json};

use crate::{
    analytics_api::Reports,
    analytics_pilot_attempts::median,
    analytics_t3_snapshots::{
        DAY_MS, Evidence, Filters, LaneMap, Threads, evidence, evidence_request, local_host,
        messages, minutes, timestamp,
    },
    analytics_tasks::is_response,
};

struct Window {
    prior: i64,
    current: i64,
    now: i64,
}

impl Window {
    fn new(days: i64, now: i64) -> Self {
        Self {
            prior: now - 2 * days * DAY_MS,
            current: now - days * DAY_MS,
            now,
        }
    }

    fn bucket(&self, time: i64) -> Option<usize> {
        (self.prior..=self.now)
            .contains(&time)
            .then_some(usize::from(time >= self.current))
    }
}

#[derive(Default)]
struct Counts {
    messages: u64,
    direct_to_chief: u64,
    routine_to_chief: u64,
    pickups: u64,
    pickup_ms: i64,
    triage_keep: u64,
    triage_drop: u64,
    lane_to_chief: Turnaround,
    chief_to_owner: Turnaround,
}

#[derive(Default)]
struct Turnaround {
    issued: u64,
    open: u64,
    completed: Vec<f64>,
}

impl Turnaround {
    fn add(&mut self, elapsed: Option<i64>, open: bool) {
        self.issued += 1;
        self.open += u64::from(open);
        self.completed.extend(elapsed.map(minutes));
    }

    fn render(&mut self) -> Value {
        json!({"issued": self.issued, "open": self.open, "completed": self.completed.len(),
               "medianMinutes": median(&mut self.completed)})
    }
}

impl Counts {
    fn render(&self) -> Value {
        json!({
            "messages": self.messages, "directToChief": self.direct_to_chief,
            "routineStatusDirect": self.routine_to_chief,
            "routineStatusDirectShare": (self.direct_to_chief > 0)
                .then(|| self.routine_to_chief as f64 / self.direct_to_chief as f64),
            "pickupCount": self.pickups,
            "meanPickupMinutes": (self.pickups > 0).then(|| minutes(self.pickup_ms) / self.pickups as f64),
            "triageKeep": self.triage_keep, "triageDropCandidate": self.triage_drop,
            "laneToCoaseCompleted": self.lane_to_chief.completed.len(),
            "coaseToOwnerCompleted": self.chief_to_owner.completed.len(),
        })
    }
}

fn delta(current: &Value, prior: &Value) -> Value {
    Value::Object(
        current
            .as_object()
            .expect("summary object")
            .iter()
            .map(|(key, value)| {
                let before = &prior[key];
                let difference = if let Some((value, before)) = value.as_i64().zip(before.as_i64())
                {
                    json!(value - before)
                } else {
                    json!(
                        value
                            .as_f64()
                            .zip(before.as_f64())
                            .map(|(value, before)| value - before)
                    )
                };
                (key.to_owned(), difference)
            })
            .collect(),
    )
}

#[derive(Default)]
struct Pair {
    counts: [u64; 2],
    routine: [u64; 2],
    turnaround: [Turnaround; 2],
}

type Key<'a> = (&'a str, &'a str);
type PairKey<'a> = (Key<'a>, Key<'a>);

#[derive(Default)]
struct ReportRows<'a> {
    summary: [Counts; 2],
    days: BTreeMap<(&'a str, &'a str, i64), [Counts; 2]>,
    pairs: BTreeMap<PairKey<'a>, Pair>,
    backlog: BTreeMap<(&'a str, &'a str, &'a str), (u64, i64)>,
    open_waits: Vec<Value>,
}

impl<'a> ReportRows<'a> {
    fn buckets(&mut self, key: Key<'a>, bucket: usize, time: i64) -> [&mut Counts; 2] {
        let day = time.div_euclid(DAY_MS) * DAY_MS;
        let counts = self.days.entry((key.0, key.1, day)).or_default();
        [&mut self.summary[bucket], &mut counts[bucket]]
    }

    fn collect_messages(
        &mut self,
        context: &Context<'a>,
        snapshots: &'a BTreeMap<String, Snapshot>,
    ) {
        let mut answers = BTreeMap::<&str, Vec<i64>>::new();
        let messages = messages(snapshots);
        for (_, row) in &messages {
            if row.observed_at <= context.window.now
                && is_response(row)
                && let Some(id) = row.re.as_deref()
            {
                answers.entry(id).or_default().push(row.observed_at);
            }
        }
        let mut matched = BTreeSet::new();
        for (host, row) in messages {
            let Some(bucket) = context.window.bucket(row.observed_at) else {
                continue;
            };
            let sender = row
                .sender_thread_id
                .as_deref()
                .or(row.from_thread.as_deref())
                .unwrap_or("");
            let source = context.sender(host, sender);
            if !context.filters.matches(source.0, source.1) {
                continue;
            }
            let target = context.thread(host, &row.thread_id);
            let direct = Some(row.thread_id.as_str()) == context.chief;
            let routine = direct && row.kind == "status" && row.re.is_none();
            let turnaround = direct
                && matches!(
                    row.kind.as_str(),
                    "decision-request" | "blocked" | "alert" | "request"
                )
                && row.wb_id.as_deref().is_some_and(|id| matched.insert(id));
            let elapsed = row
                .wb_id
                .as_deref()
                .and_then(|id| answers.get(id))
                .and_then(|times| times.get(times.partition_point(|time| *time < row.observed_at)))
                .map(|answer| answer.saturating_sub(row.observed_at));
            for counts in self.buckets(source, bucket, row.observed_at) {
                counts.messages += 1;
                counts.direct_to_chief += u64::from(direct);
                counts.routine_to_chief += u64::from(routine);
                if turnaround {
                    counts.lane_to_chief.add(elapsed, elapsed.is_none());
                }
            }
            let pair = self.pairs.entry((source, target)).or_default();
            pair.counts[bucket] += 1;
            pair.routine[bucket] += u64::from(routine);
            if turnaround {
                pair.turnaround[bucket].add(elapsed, elapsed.is_none());
            }
        }
    }

    fn collect_evidence(&mut self, context: &Context<'a>, rows: &[Evidence<'a>]) {
        for row in rows {
            let key = context.thread(row.host, row.thread);
            if !context.filters.matches(key.0, key.1) {
                continue;
            }
            let Some(time) = row.first else {
                continue;
            };
            match row.kind {
                "pickup" => {
                    let bucket = usize::from(row.flag == Some(true));
                    for counts in self.buckets(key, bucket, time) {
                        counts.pickups += row.count.unwrap_or_default();
                        counts.pickup_ms += row.second.unwrap_or_default();
                    }
                }
                "queue" => {
                    let item = self
                        .backlog
                        .entry((key.0, key.1, row.text.unwrap_or_default()))
                        .or_insert((0, time));
                    item.0 += row.count.unwrap_or_default();
                    item.1 = item.1.min(time);
                }
                "wait" if Some(row.thread) == context.chief => {
                    let pending = row.text == Some("pending");
                    if pending {
                        self.open_waits.push(json!({
                            "host": row.host, "threadId": row.thread, "requestId": row.item,
                            "issuedAt": timestamp(time), "ageMinutes": minutes(context.window.now - time),
                        }));
                    }
                    let answer = row.second.filter(|resolved| {
                        row.text == Some("resolved")
                            && row.flag == Some(true)
                            && (time..=context.window.now).contains(resolved)
                    });
                    if let Some(bucket) = context.window.bucket(time) {
                        for counts in self.buckets(key, bucket, time) {
                            counts
                                .chief_to_owner
                                .add(answer.map(|end| end - time), pending);
                        }
                    }
                }
                _ => (),
            }
        }
    }

    fn collect_triage(&mut self, context: &Context<'a>, host: &'a str, entry: &PromptTriageEntry) {
        let Some(bucket) = context.window.bucket(entry.observed_at) else {
            return;
        };
        let key = context.sender(host, entry.sender_thread_id.as_deref().unwrap_or(""));
        if !context.filters.matches(key.0, key.1) {
            return;
        }
        for counts in self.buckets(key, bucket, entry.observed_at) {
            if entry.action == "keep" {
                counts.triage_keep += 1;
            } else {
                counts.triage_drop += 1;
            }
        }
    }

    fn render(
        mut self,
        window: &Window,
        days: i64,
        snapshot: String,
        sources: Value,
        triage: Value,
    ) -> Value {
        let current = self.summary[1].render();
        let prior = self.summary[0].render();
        let by_lane_day: Vec<_> = self.days.into_iter().map(|((host, lane, day), counts)| json!({
            "host": host, "lane": lane, "day": timestamp(day), "current": counts[1].render(), "prior": counts[0].render(),
        })).collect();
        let by_pair: Vec<_> = self.pairs.into_iter().map(|((from, to), mut pair)| json!({
            "fromHost": from.0, "fromLane": from.1, "toHost": to.0, "toLane": to.1,
            "current": pair.counts[1], "prior": pair.counts[0],
            "routineStatusDirectCurrent": pair.routine[1], "routineStatusDirectPrior": pair.routine[0],
            "turnaroundCurrent": pair.turnaround[1].render(), "turnaroundPrior": pair.turnaround[0].render(),
        })).collect();
        let backlog: Vec<_> = self.backlog.into_iter().map(|((host, lane, status), (count, time))| json!({
            "host": host, "lane": lane, "status": status, "count": count, "oldestRequestedAt": timestamp(time),
            "oldestAgeMinutes": minutes(window.now - time),
        })).collect();
        self.open_waits
            .sort_by(|a, b| a["issuedAt"].as_str().cmp(&b["issuedAt"].as_str()));
        json!({
            "schema": "semon-analytics-communication/v1", "generatedAt": timestamp(window.now),
            "asiSnapshot": snapshot, "window": {"days": days,
                "current": {"from": timestamp(window.current), "through": timestamp(window.now)},
                "prior": {"from": timestamp(window.prior), "until": timestamp(window.current)}},
            "sources": sources, "summary": {"delta": delta(&current, &prior), "current": current, "prior": prior},
            "byLaneDay": by_lane_day, "byPair": by_pair, "queueBacklog": backlog, "triage": triage,
            "turnaround": {
                "laneToCoase": {"current": self.summary[1].lane_to_chief.render(), "prior": self.summary[0].lane_to_chief.render()},
                "coaseToOwner": {"current": self.summary[1].chief_to_owner.render(), "prior": self.summary[0].chief_to_owner.render(),
                    "openWaits": self.open_waits},
            },
        })
    }
}

struct Context<'a> {
    window: &'a Window,
    chief: Option<&'a str>,
    filters: &'a Filters<'a>,
    lanes: &'a LaneMap,
    threads: &'a Threads,
}

impl<'a> Context<'a> {
    fn thread(&self, host: &'a str, thread: &str) -> Key<'a> {
        (host, self.lanes.lane(host, thread, self.threads))
    }

    fn sender(&self, host: &'a str, thread: &str) -> Key<'a> {
        self.thread(self.threads.sender_host(host, thread), thread)
    }
}

fn audit(dir: Option<&Path>, window: &Window, days: i64) -> Vec<PromptTriageEntry> {
    dir.zip(DateTime::<Utc>::from_timestamp_millis(window.now))
        .map_or_else(Vec::new, |(dir, now)| {
            semon_sessions::read_prompt_triage(dir, now, (days * 2 + 1) as u64)
        })
}

fn triage<'a>(
    rows: &mut ReportRows<'a>,
    context: &Context<'a>,
    snapshots: &'a BTreeMap<String, Snapshot>,
    local: &'a str,
    audit: &[PromptTriageEntry],
) -> Value {
    let entries = snapshots
        .iter()
        .flat_map(|(host, snapshot)| {
            snapshot
                .prompt_triage
                .iter()
                .map(|entry| (host.as_str(), entry))
        })
        .chain(audit.iter().map(|entry| (local, entry)));
    let mut seen = BTreeSet::new();
    let mut hosts = BTreeSet::new();
    for (host, entry) in entries {
        if !entry.is_valid() {
            continue;
        }
        let key = (
            host,
            entry.observed_at,
            entry.message_id.as_deref(),
            entry.sender_thread_id.as_deref(),
            entry.action.as_str(),
            entry.reason.as_deref(),
        );
        if seen.insert(key) {
            hosts.insert(host);
            rows.collect_triage(context, host, entry);
        }
    }
    let summarize =
        |counts: &Counts| json!({"keep": counts.triage_keep, "dropCandidate": counts.triage_drop});
    json!({"available": !seen.is_empty(), "hosts": hosts,
           "current": summarize(&rows.summary[1]), "prior": summarize(&rows.summary[0])})
}

pub(crate) fn report(
    backend: &Reports,
    params: &BTreeMap<String, String>,
    now: i64,
) -> Result<Value, Value> {
    let filters = Filters::parse(params, 7, &[])?;
    let window = Window::new(filters.days, now);
    let manifest = backend.manifest()?;
    let snapshots = backend.t3_snapshots_window(&manifest, window.prior, window.now)?;
    let lanes = backend.lanes()?;
    let mut threads = Threads::from_snapshots(&snapshots);
    let chief = lanes.chief(&threads);
    let request = evidence_request(
        window.prior,
        window.current,
        now,
        false,
        chief.as_deref(),
        &[],
    );
    let result = backend.query(&manifest, &request)?;
    let rows = evidence(&result)?;
    for row in rows.iter().filter(|row| row.kind == "thread") {
        threads.apply(*row);
    }
    let chief = chief.or_else(|| lanes.chief(&threads));
    let context = Context {
        window: &window,
        chief: chief.as_deref(),
        filters: &filters,
        lanes: &lanes,
        threads: &threads,
    };
    let mut report = ReportRows::default();
    report.collect_messages(&context, &snapshots);
    report.collect_evidence(&context, &rows);
    let local = local_host();
    let audit = audit(backend.triage_dir(), &window, filters.days);
    let triage = triage(&mut report, &context, &snapshots, &local, &audit);
    let sources = json!({
        "telemetryHosts": snapshots.keys().collect::<Vec<_>>(),
        "chiefThreadId": chief, "triageDirectoryAvailable": !audit.is_empty(),
    });
    Ok(report.render(
        &window,
        filters.days,
        manifest.generation.to_string(),
        sources,
        triage,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_windows_and_report_numeric_delta_without_imputing_missing_ratios() {
        let window = Window::new(7, 20 * DAY_MS);
        assert_eq!(window.bucket(window.prior - 1), None);
        assert_eq!(window.bucket(window.prior), Some(0));
        assert_eq!(window.bucket(window.current - 1), Some(0));
        assert_eq!(window.bucket(window.current), Some(1));
        assert_eq!(window.bucket(window.now), Some(1));
        assert_eq!(window.bucket(window.now + 1), None);
        assert_eq!(
            delta(
                &json!({"count": 2, "fraction": 0.75, "unknown": null}),
                &json!({"count": 5, "fraction": 0.5, "unknown": 0.5})
            ),
            json!({"count": -3, "fraction": 0.25, "unknown": null})
        );
        assert!(
            Filters::parse(
                &BTreeMap::from([("status".to_owned(), "open".to_owned())]),
                7,
                &[]
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn optional_triage_deduplicates_audit_rows_and_refuses_symlinks() {
        use std::{fs, os::unix::fs::symlink};

        let temp = tempfile::tempdir().unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-04T01:00:00Z")
            .unwrap()
            .timestamp_millis();
        let window = Window::new(7, now);
        assert!(audit(Some(&temp.path().join("missing")), &window, 7).is_empty());
        let row = json!({"time":"2026-12-04T00:00:00Z","message_id":"m","action":"keep"});
        let actual = temp.path().join("actual.jsonl");
        fs::write(&actual, format!("{row}\n")).unwrap();
        let dated = temp.path().join("2026-12-04.jsonl");
        symlink(&actual, &dated).unwrap();
        assert!(audit(Some(temp.path()), &window, 7).is_empty());
        fs::remove_file(&dated).unwrap();
        fs::rename(actual, dated).unwrap();
        let audit = audit(Some(temp.path()), &window, 7);
        assert_eq!(audit.len(), 1);
        let snapshots = BTreeMap::from([(
            "local".to_owned(),
            Snapshot {
                prompt_triage: audit.clone(),
                ..Snapshot::default()
            },
        )]);
        let params = BTreeMap::new();
        let filters = Filters::parse(&params, 7, &[]).unwrap();
        let context = Context {
            window: &window,
            chief: None,
            filters: &filters,
            lanes: &LaneMap::load(None).unwrap(),
            threads: &Threads::default(),
        };
        let mut rows = ReportRows::default();
        let report = triage(&mut rows, &context, &snapshots, "local", &audit);
        assert_eq!(report["available"], true);
        assert_eq!(report["current"]["keep"], 1);
        assert_eq!(report["prior"]["keep"], 0);
        rows = ReportRows::default();
        assert_eq!(
            triage(&mut rows, &context, &BTreeMap::new(), "local", &[])["available"],
            false
        );
    }
}
