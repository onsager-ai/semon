//! UTC rollups over published T3 owner interaction counts and wait metadata.
use std::{collections::BTreeMap, path::Path, time::SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};
use semon_asi::query::{self, Request};
use serde_json::{Value, json};

use crate::{ReportAdmission, admit_report_store, analytics_api::unavailable};

const SOURCES_SQL: &str = include_str!("analytics_owner_interaction_sources.sql");
const COUNTS_SQL: &str = include_str!("analytics_owner_interactions.sql");
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

struct Window {
    days: u32,
    now: DateTime<Utc>,
    cutoff: i64,
    current_hour: i64,
}

impl Window {
    fn new(days: u32, now: DateTime<Utc>) -> Self {
        let now_ms = now.timestamp_millis();
        Self {
            days,
            now,
            cutoff: floor(now_ms, DAY_MS) - i64::from(days - 1) * DAY_MS,
            current_hour: floor(now_ms, HOUR_MS),
        }
    }

    fn hours(&self, coverage: Option<i64>) -> impl Iterator<Item = i64> {
        coverage.into_iter().flat_map(move |start| {
            let start = self.cutoff.max(floor(start, HOUR_MS));
            (start..=self.current_hour).step_by(HOUR_MS as usize)
        })
    }
}

fn floor(timestamp_ms: i64, unit: i64) -> i64 {
    timestamp_ms.div_euclid(unit) * unit
}

pub(crate) fn report(
    executable: &Path,
    index_path: &Path,
    store_root: &Path,
    days: u32,
    host: Option<&str>,
) -> Result<Value, Value> {
    let (manifest, _) = admit_report_store(index_path, store_root, ReportAdmission::Data)
        .map_err(|_| unavailable("store"))?
        .ok_or_else(|| unavailable("store"))?;
    let generation = manifest.generation.to_string();
    let window = Window::new(days, SystemTime::now().into());
    let run = |sql: &str, params| {
        let result = query::run(
            executable,
            store_root,
            &Request {
                query: sql.to_owned(),
                params,
                limit: 10_000,
                timeout_ms: 8_000,
                max_bytes: query::MAX_RESPONSE_BYTES,
            },
        )
        .map_err(|failure| unavailable(&failure.error.code))?;
        if result.truncated || result.snapshot != generation {
            return Err(unavailable("snapshot"));
        }
        Ok(result.rows)
    };
    let sources = run(SOURCES_SQL, vec![json!(host)])?;
    let counts = if sources.is_empty() {
        Vec::new()
    } else {
        run(
            COUNTS_SQL,
            vec![
                json!(host),
                json!(window.cutoff),
                json!(window.current_hour + HOUR_MS),
            ],
        )?
    };
    render(&window, &generation, &sources, &counts).ok_or_else(|| unavailable("report"))
}

#[derive(Clone, Copy, Default)]
struct Counts {
    typed_messages: u64,
    card_answers: u64,
    user_input_issued: u64,
    secret_prompts: u64,
    secret_saved: u64,
    wait_prompts: u64,
}

impl Counts {
    fn add(&mut self, other: Self) {
        self.typed_messages += other.typed_messages;
        self.card_answers += other.card_answers;
        self.user_input_issued += other.user_input_issued;
        self.secret_prompts += other.secret_prompts;
        self.secret_saved += other.secret_saved;
        self.wait_prompts += other.wait_prompts;
    }

    fn row(self, time_field: &str, timestamp: i64, format: &str) -> Option<Value> {
        let timestamp = DateTime::from_timestamp_millis(timestamp)?.format(format);
        let card_prompts = if self.wait_prompts > 0 {
            self.wait_prompts
        } else {
            self.user_input_issued
        };
        Some(json!({
            (time_field): timestamp.to_string(),
            "typedMessages": self.typed_messages,
            "cardAnswers": self.card_answers,
            "cardPrompts": card_prompts,
            "secretPrompts": self.secret_prompts,
            "secretSaved": self.secret_saved,
        }))
    }
}

#[derive(Default)]
struct Buckets {
    days: BTreeMap<i64, Counts>,
    hours: BTreeMap<i64, Counts>,
}

fn counts_by_host(rows: &[Vec<Value>]) -> Option<BTreeMap<&str, Buckets>> {
    let mut hosts = BTreeMap::<&str, Buckets>::new();
    for row in rows {
        let [
            host,
            hourly,
            bucket,
            typed,
            answered,
            issued,
            prompted,
            saved,
            waits,
        ] = row.as_slice()
        else {
            return None;
        };
        let buckets = hosts.entry(host.as_str()?).or_default();
        let bucket = bucket.as_i64()?;
        let counts = Counts {
            typed_messages: typed.as_u64()?,
            card_answers: answered.as_u64()?,
            user_input_issued: issued.as_u64()?,
            secret_prompts: prompted.as_u64()?,
            secret_saved: saved.as_u64()?,
            wait_prompts: waits.as_u64()?,
        };
        // Resolve the wait preference after summing the complete day, since
        // presence of any qualifying wait controls the daily fallback.
        buckets
            .days
            .entry(floor(bucket, DAY_MS))
            .or_default()
            .add(counts);
        if hourly.as_bool()? {
            buckets.hours.insert(bucket, counts);
        }
    }
    Some(hosts)
}

fn nullable_timestamp(value: &Value) -> Option<Value> {
    if value.is_null() {
        return Some(Value::Null);
    }
    Some(json!(iso_timestamp(DateTime::from_timestamp_millis(
        value.as_i64()?
    )?)))
}

fn iso_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn render(
    window: &Window,
    generation: &str,
    source_rows: &[Vec<Value>],
    count_rows: &[Vec<Value>],
) -> Option<Value> {
    let mut buckets = counts_by_host(count_rows)?;
    let mut sources = Vec::with_capacity(source_rows.len());
    let mut hosts = Vec::with_capacity(source_rows.len());
    for row in source_rows {
        let [host, coverage, latest_interaction, latest_run, materialized] = row.as_slice() else {
            return None;
        };
        let host = host.as_str()?;
        let data = buckets.remove(host).unwrap_or_default();
        let days = data
            .days
            .into_iter()
            .map(|(day, counts)| counts.row("day", day, "%Y-%m-%d"))
            .collect::<Option<Vec<_>>>()?;
        let hours = window
            .hours(coverage.as_i64())
            .map(|hour| {
                data.hours.get(&hour).copied().unwrap_or_default().row(
                    "hourUtc",
                    hour,
                    "%Y-%m-%dT%H",
                )
            })
            .collect::<Option<Vec<_>>>()?;
        let coverage = nullable_timestamp(coverage)?;
        let latest_interaction = nullable_timestamp(latest_interaction)?;
        let materialized = nullable_timestamp(materialized)?;
        sources.push(json!({
            "hostId": host,
            "coverageStartAt": coverage,
            "latestInteractionAt": latest_interaction,
            "latestRunAt": nullable_timestamp(latest_run)?,
            "materializedAt": materialized,
        }));
        hosts.push(json!({
            "hostId": host,
            "coverageStartAt": coverage,
            "latestInteractionAt": latest_interaction,
            "materializedAt": materialized,
            "days": days,
            "hours": hours,
        }));
    }
    Some(json!({
        "schema": "semon-owner-interactions/v1",
        "windowDays": window.days,
        "generatedAt": iso_timestamp(window.now),
        "asiSnapshot": format!("gen-{generation}"),
        "sources": sources,
        "hosts": hosts,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_start_at_coverage_or_the_first_utc_day_and_include_the_current_hour() {
        let today = 20_791 * DAY_MS;
        let now = DateTime::from_timestamp_millis(today + 3 * HOUR_MS + 42).unwrap();
        let window = Window::new(2, now);
        assert_eq!(window.hours(Some(today - 3 * DAY_MS)).count(), 28);
        assert_eq!(
            window.hours(Some(today - 3 * DAY_MS)).next(),
            Some(today - DAY_MS)
        );
        assert_eq!(
            window.hours(Some(today + HOUR_MS + 42)).collect::<Vec<_>>(),
            [today + HOUR_MS, today + 2 * HOUR_MS, today + 3 * HOUR_MS]
        );
        assert_eq!(window.hours(None).count(), 0);
        assert_eq!(window.hours(Some(today + 4 * HOUR_MS)).count(), 0);
        let today_only = Window::new(1, now);
        assert_eq!(today_only.hours(Some(today - DAY_MS)).count(), 4);
    }

    #[test]
    fn daily_wait_preference_and_hourly_fallback_are_independent_for_each_host() {
        let window = Window::new(1, DateTime::from_timestamp_millis(3 * HOUR_MS).unwrap());
        let sources: Vec<Vec<Value>> = serde_json::from_value(json!([
            ["alpha", 1, HOUR_MS, null, 1],
            ["beta", 2 * HOUR_MS + 1, null, null, 1],
            ["empty", null, null, null, 1],
        ]))
        .unwrap();
        let counts: Vec<Vec<Value>> = serde_json::from_value(json!([
            ["alpha", true, 0, 2, 1, 3, 0, 0, 0],
            ["alpha", true, HOUR_MS, 0, 0, 0, 0, 0, 1],
            ["beta", true, 2 * HOUR_MS, 1, 0, 2, 0, 0, 0],
        ]))
        .unwrap();
        let report = render(&window, "48", &sources, &counts).unwrap();
        let alpha = &report["hosts"][0];
        let beta = &report["hosts"][1];
        assert_eq!(alpha["days"][0]["cardPrompts"], 1);
        assert_eq!(alpha["hours"][0]["cardPrompts"], 3);
        assert_eq!(alpha["hours"][1]["cardPrompts"], 1);
        assert_eq!(
            alpha["hours"][2],
            json!({
                "hourUtc": "1970-01-01T02",
                "typedMessages": 0, "cardAnswers": 0, "cardPrompts": 0,
                "secretPrompts": 0, "secretSaved": 0,
            })
        );
        assert_eq!(beta["days"][0]["cardPrompts"], 2);
        assert_eq!(beta["hours"].as_array().unwrap().len(), 2);
        assert_eq!(report["hosts"][2]["hours"], json!([]));
    }
}
