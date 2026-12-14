//! Bounded, identity-free lane/day publication from the canonical Spend facts.

use std::{collections::BTreeMap, io, path::Path};

use semon_asi::query::QueryResult;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    analytics_api::unavailable,
    analytics_snapshots::{self as snapshots, REFRESH_INTERVAL, freshness, millis},
    analytics_spend::{Cost, LaneDailyCost, NativeSession, sum},
    analytics_spend_snapshots::Canonical,
    analytics_spend_window::{Window, timestamp},
    analytics_t3_snapshots::{LaneMap, valid_lane_slug},
    asi_error,
};

const REPORT: &str = "spend-lane-daily";
const FILE: &str = "30d-utc.json";
const SCHEMA: &str = "semon-analytics-spend-lane-daily/v1";
pub(crate) const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn is_lane_map_digest(revision: &str) -> bool {
    revision.len() == 64
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Deserialize)]
pub(crate) struct Scope {
    host: Option<String>,
    workspace: Option<String>,
    repo: Option<String>,
    thread: Option<String>,
    native: Option<NativeSession>,
    days: Vec<ScopeDay>,
}

#[derive(Deserialize)]
struct ScopeDay(String, Cost, Option<f64>, Option<f64>);

impl Scope {
    pub(crate) fn workspace_input(&mut self) -> Option<(NativeSession, &mut Option<String>)> {
        Some((self.native.take()?, &mut self.workspace))
    }

    fn lane<'a>(&self, lanes: &'a LaneMap, host_counts: &BTreeMap<String, usize>) -> &'a str {
        let host = self.host.as_deref().unwrap_or_default();
        let thread = self.thread.as_deref();
        let workspace = self
            .workspace
            .as_deref()
            .filter(|_| host_counts.get(host) == Some(&1));
        let label = lanes.lane_for_scope(
            host,
            thread.unwrap_or_default(),
            thread,
            workspace,
            self.repo.as_deref(),
        );
        lanes.canonical_slug(label).unwrap_or("unassigned")
    }
}

pub(crate) fn scopes(query: QueryResult) -> Option<Vec<Scope>> {
    if query.truncated {
        return None;
    }
    query
        .rows
        .into_iter()
        .map(|row| {
            if row.first().and_then(Value::as_str) != Some("lane_scope") {
                return None;
            }
            serde_json::from_str(row.get(1)?.as_str()?).ok()
        })
        .collect()
}

#[derive(Default)]
struct AccumulatedCost {
    cost: Cost,
    proxy: Option<f64>,
    plan: Option<f64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Series {
    schema: String,
    manifest_generation: u64,
    lane_map_revision: String,
    as_of: String,
    evaluated_at: String,
    generated_at: String,
    window: Bounds,
    days: Vec<Day>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Bounds {
    range: String,
    tz: String,
    start: String,
    end: String,
    calendar_end: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Day {
    date: String,
    coverage: Coverage,
    lanes: Vec<Lane>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Coverage {
    Complete,
    Partial,
    Unobserved,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    lane: String,
    cost: LaneDailyCost,
}

pub(crate) fn calendar_bounds(window: &Window) -> (i64, i64) {
    let mut current = window.buckets.iter().filter(|b| b.period == "current");
    let start = current.next().expect("canonical month start").start;
    let end = current.next_back().expect("canonical month end").end;
    (start, end)
}

impl Bounds {
    fn new(window: &Window, cutoff: i64) -> Option<Self> {
        let (start, end) = calendar_bounds(window);
        Some(Self {
            range: "30d".into(),
            tz: "UTC".into(),
            start: timestamp(start)?,
            end: timestamp(cutoff.clamp(start, end))?,
            calendar_end: timestamp(end)?,
        })
    }
}

impl Series {
    pub(crate) fn new(
        window: &Window,
        watermark: (u64, i64),
        evaluated_at: i64,
        generated_at: i64,
        scopes: Vec<Scope>,
        lanes: &LaneMap,
        hosts: &Value,
    ) -> Option<Self> {
        let (manifest_generation, cutoff) = watermark;
        let mut host_counts = BTreeMap::new();
        for host in hosts.as_object()?.values().filter_map(Value::as_str) {
            *host_counts.entry(host.to_ascii_lowercase()).or_default() += 1;
        }
        let mut by_day: BTreeMap<String, BTreeMap<&str, AccumulatedCost>> = BTreeMap::new();
        for scope in scopes {
            let lane = scope.lane(lanes, &host_counts);
            for ScopeDay(day, cost, proxy, plan) in scope.days {
                let total = by_day.entry(day).or_default().entry(lane).or_default();
                total.cost.merge(&cost);
                total.proxy = sum(total.proxy, proxy);
                total.plan = sum(total.plan, plan);
            }
        }
        let mut days = Vec::new();
        for bucket in window
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "current")
        {
            let date = bucket.label.clone();
            let totals = by_day.remove(&date).unwrap_or_default();
            let coverage = if cutoff >= bucket.end {
                Coverage::Complete
            } else if cutoff > bucket.start {
                Coverage::Partial
            } else {
                if !totals.is_empty() {
                    return None;
                }
                Coverage::Unobserved
            };
            let lanes = totals
                .into_iter()
                .map(|(lane, total)| Lane {
                    lane: lane.into(),
                    cost: total.cost.lane_daily(total.proxy, total.plan),
                })
                .collect();
            days.push(Day {
                date,
                coverage,
                lanes,
            });
        }
        if !by_day.is_empty() {
            return None;
        }
        Some(Self {
            schema: SCHEMA.into(),
            manifest_generation,
            lane_map_revision: lanes.daily_spend_revision(),
            as_of: timestamp(cutoff)?,
            evaluated_at: timestamp(evaluated_at)?,
            generated_at: timestamp(generated_at)?,
            window: Bounds::new(window, cutoff)?,
            days,
        })
    }

    fn cutoff(&self) -> Option<i64> {
        let cutoff = millis(&self.as_of)?;
        let evaluated_at = millis(&self.evaluated_at)?;
        let generated_at = millis(&self.generated_at)?;
        let window = Canonical::Month.window(evaluated_at).ok()?;
        if self.schema != SCHEMA
            || (self.lane_map_revision != "unconfigured"
                && !is_lane_map_digest(&self.lane_map_revision))
            || generated_at < evaluated_at
            || self.window != Bounds::new(&window, cutoff)?
        {
            return None;
        }
        let buckets = window.buckets.iter().filter(|b| b.period == "current");
        if self.days.len() != buckets.clone().count()
            || !self.days.iter().zip(buckets).all(|(day, bucket)| {
                day.date == bucket.label
                    && match day.coverage {
                        Coverage::Complete => cutoff >= bucket.end,
                        Coverage::Partial => bucket.start < cutoff && cutoff < bucket.end,
                        Coverage::Unobserved => cutoff <= bucket.start && day.lanes.is_empty(),
                    }
                    && day.lanes.iter().all(|lane| valid_lane_slug(&lane.lane))
                    && day.lanes.windows(2).all(|pair| pair[0].lane < pair[1].lane)
            })
        {
            return None;
        }
        Some(cutoff)
    }

    pub(crate) fn publish(self, root: &Path) -> io::Result<()> {
        snapshots::publish(root, REPORT, [(FILE, self)], MAX_SNAPSHOT_BYTES)
    }
}

pub(crate) fn serve(root: &Path, now: i64) -> Result<Value, Value> {
    let missing = || {
        asi_error(
            "not_materialized",
            "Spend lane series is not published",
            "snapshot_uninitialized",
        )
    };
    let corrupt = || {
        asi_error(
            "internal_error",
            "Spend lane series unreadable",
            "snapshot_corrupt",
        )
    };
    let dir = snapshots::directory(root, REPORT);
    let path = dir.join(FILE);
    let read = || -> io::Result<Series> {
        snapshots::stamp(root, &dir, &path)?;
        snapshots::read(&path, MAX_SNAPSHOT_BYTES).map(|(_, series)| series)
    };
    let series = read().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            missing()
        } else {
            corrupt()
        }
    })?;
    let cutoff = series.cutoff().ok_or_else(corrupt)?;
    let mut payload = serde_json::to_value(series).map_err(|_| unavailable("report"))?;
    payload["served_from"] = json!("published_snapshot");
    payload["refresh_interval_seconds"] = json!(REFRESH_INTERVAL.as_secs());
    Ok(freshness(payload, now, cutoff))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn rollover_fixture_and_failed_staging_keep_the_previous_series() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("analytics")).unwrap();
        let config = root.path().join("lanes.json");
        fs::write(
            &config,
            json!({
                "projects": {"example-host:/fixture/private-workspace": "Example primary"},
                "canonical_lanes": {"Example primary": "example-primary"}
            })
            .to_string(),
        )
        .unwrap();
        let lanes = LaneMap::load(Some(&config), None).unwrap();
        let cutoff = millis("2026-12-03T12:00:00.000Z").unwrap();
        let evaluated_at = millis("2026-12-04T00:00:00.000Z").unwrap();
        let generated_at = evaluated_at + 1000;
        let window = Canonical::Month.window(evaluated_at).unwrap();
        let series = |generation, hosts: &Value| {
            let rows = serde_json::from_value(json!([
                [
                    "example-host",
                    "/fixture/private-workspace",
                    null,
                    null,
                    null,
                    [[
                        "2026-12-02",
                        [
                            1.0, 1.0, null, 1.0, 100, 0, 1, 0, 1.0, null, null, 0, 0, 1, null
                        ],
                        null,
                        null
                    ]]
                ],
                [
                    "example-host",
                    null,
                    "fixture/private-repo",
                    "private-thread",
                    null,
                    [[
                        "2026-12-03",
                        [
                            null, 2.0, 3.0, 5.0, 250, 75, 1, 1, 5.0, 0.4, 0.6, 75, 1, 3, null
                        ],
                        2.0,
                        3.0
                    ]]
                ]
            ]))
            .unwrap();
            Series::new(
                &window,
                (generation, cutoff),
                evaluated_at,
                generated_at,
                rows,
                &lanes,
                hosts,
            )
            .unwrap()
        };
        let unique = json!({"origin": "EXAMPLE-HOST"});
        series(1, &unique).publish(root.path()).unwrap();
        let served = serve(root.path(), generated_at).unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/reference/fixtures/spend-lane-daily-v1/30d-utc.json"
        ))
        .unwrap();
        assert_eq!(served, fixture);
        let schema: Value = serde_json::from_str(include_str!(
            "../../../docs/reference/schemas/analytics-spend-lane-daily-v1.schema.json"
        ))
        .unwrap();
        assert!(crate::test_json_schema::matches_schema(
            &served, &schema, &schema
        ));

        let ambiguous = json!({"first": "example-host", "second": "EXAMPLE-HOST"});
        assert_eq!(series(2, &ambiguous).days[27].lanes[0].lane, "unassigned");
        let path = snapshots::directory(root.path(), REPORT).join(FILE);
        fs::create_dir(path.with_extension("json.tmp")).unwrap();
        assert!(series(2, &unique).publish(root.path()).is_err());
        assert_eq!(serve(root.path(), generated_at).unwrap(), fixture);

        let mut invalid: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        invalid["lane_map_revision"] = json!("private-alias");
        fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert_eq!(
            serve(root.path(), generated_at).unwrap_err()["error"]["detail"],
            "snapshot_corrupt"
        );
        invalid.as_object_mut().unwrap().remove("lane_map_revision");
        fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert_eq!(
            serve(root.path(), generated_at).unwrap_err()["error"]["detail"],
            "snapshot_corrupt"
        );
    }
}
