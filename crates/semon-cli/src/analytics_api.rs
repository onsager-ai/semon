//! Curated, body-free reports shared by the CLI and receiver.
use std::{
    collections::BTreeMap,
    env,
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use semon_asi::query::{self, QueryResult, Request};
use semon_sessions::ViewerAnalytics;
use serde_json::{Value, json};

use crate::{AnalyticsReport, AnalyticsSettings, ReportAdmission, admit_report_store};

const SPEND_SQL: &str = concat!(
    include_str!("analytics_report_common.sql"),
    include_str!("analytics_spend.sql"),
);
const COMPLETENESS_SQL: &str = concat!(
    include_str!("analytics_report_common.sql"),
    include_str!("analytics_completeness.sql"),
);
pub(crate) const CONFIG_LIMIT: u64 = 128 * 1024;
pub(crate) const FACTS_LIMIT: u64 = 16 * 1024 * 1024;

pub(crate) struct Reports {
    executable: PathBuf,
    index_path: PathBuf,
    store_root: PathBuf,
    machines: Option<PathBuf>,
    lane_map: Option<PathBuf>,
    pilot_events: Option<PathBuf>,
    triage_dir: Option<PathBuf>,
}

impl Reports {
    pub(crate) fn new(
        settings: AnalyticsSettings,
        machines: Option<PathBuf>,
    ) -> Result<Self, String> {
        let cache = settings
            .cache
            .unwrap_or_else(|| semon_sessions::Options::default().cache);
        let index_path = semon_sessions::analytics_index_path(&cache);
        let store_root = semon_sessions::analytics_store_root(&index_path)
            .ok_or("analytics requires a cache with a parent directory")?;
        Ok(Self {
            executable: env::current_exe().map_err(|error| error.to_string())?,
            index_path,
            store_root,
            machines,
            lane_map: settings.lane_map.or_else(|| env_path("SEMON_LANE_MAP")),
            pilot_events: crate::analytics_pilot_attempts::source_path(settings.pilot_events),
            triage_dir: settings
                .triage_dir
                .or_else(|| env_path("SEMON_PROMPT_TRIAGE_DIR")),
        })
    }

    pub(crate) fn hostnames<'a>(
        &self,
        manifest: &'a semon_asi::Manifest,
    ) -> BTreeMap<&'a str, String> {
        let local = semon_sessions::observed_local_hostname(&semon_sessions::Options::default());
        let staged = self.store_root.join("received-indexes");
        let incoming = self.machines.as_ref().map(|dir| dir.join("machines"));
        let mut hosts = BTreeMap::new();
        for (origin, identity) in &manifest.origin_identities {
            let hostname = match identity.enrollment_id.as_deref() {
                Some(id) => received_hostname(&staged, id)
                    .or_else(|| received_hostname(incoming.as_deref()?, id)),
                None => local.clone(),
            };
            if let Some(hostname) = hostname {
                hosts.insert(origin.as_str(), hostname);
            }
        }
        hosts
    }

    pub(crate) fn manifest(&self) -> Result<semon_asi::Manifest, Value> {
        admit_report_store(&self.index_path, &self.store_root, ReportAdmission::Data)
            .map_err(|_| unavailable("store"))?
            .map(|(manifest, _)| manifest)
            .ok_or_else(|| unavailable("store"))
    }

    pub(crate) fn query(
        &self,
        manifest: &semon_asi::Manifest,
        request: &Request,
    ) -> Result<QueryResult, Value> {
        let result = self.query_snapshot(manifest, request)?;
        if result.truncated {
            return Err(unavailable("snapshot"));
        }
        Ok(result)
    }

    pub(crate) fn query_snapshot(
        &self,
        manifest: &semon_asi::Manifest,
        request: &Request,
    ) -> Result<QueryResult, Value> {
        let result = query::run(&self.executable, &self.store_root, request)
            .map_err(|failure| unavailable(&failure.error.code))?;
        if result.snapshot != manifest.generation.to_string() {
            return Err(unavailable("snapshot"));
        }
        Ok(result)
    }

    pub(crate) fn t3_snapshots_window(
        &self,
        manifest: &semon_asi::Manifest,
        since_ms: i64,
        through_ms: i64,
    ) -> Result<BTreeMap<String, semon_asi::projection::t3::Snapshot>, Value> {
        crate::analytics_t3_snapshots::load_window(
            &self.store_root,
            &self.index_path,
            self.machines.as_deref(),
            manifest,
            since_ms,
            through_ms,
        )
    }

    pub(crate) fn lanes(&self) -> Result<crate::analytics_t3_snapshots::LaneMap, Value> {
        crate::analytics_t3_snapshots::LaneMap::load(self.lane_map.as_deref())
    }

    pub(crate) fn pilot_events(&self) -> Option<&Path> {
        self.pilot_events.as_deref()
    }

    pub(crate) fn triage_dir(&self) -> Option<&Path> {
        self.triage_dir.as_deref()
    }

    pub(crate) fn report(&self, report: AnalyticsReport) -> Result<Value, Value> {
        let manifest = self.manifest()?;
        let hosts = json!(self.hostnames(&manifest));
        let spend = report == AnalyticsReport::Spend;
        let lanes = if spend {
            self.lane_map
                .as_deref()
                .map(read_lanes)
                .transpose()
                .map_err(|_| unavailable("lane_map"))?
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let quota = if spend {
            quota_cache_path()
                .and_then(|path| read_json(&path, CONFIG_LIMIT).ok())
                .and_then(parse_quota)
        } else {
            None
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| unavailable("clock"))?;
        let request = report_request(
            now.as_millis() as i64,
            spend,
            &hosts,
            &lanes,
            quota.as_ref(),
        );
        let result = self.query(&manifest, &request)?;
        render_report(result, spend, quota).ok_or_else(|| unavailable("report"))
    }
}

impl ViewerAnalytics for Reports {
    fn spend(&self) -> Result<Value, Value> {
        self.report(AnalyticsReport::Spend)
    }

    fn completeness(&self) -> Result<Value, Value> {
        self.report(AnalyticsReport::Completeness)
    }

    fn checkpoints(&self) -> Result<Value, Value> {
        crate::analytics_checkpoints::report(
            &self.index_path,
            &self.store_root,
            self.machines.as_deref(),
        )
    }

    fn owner_interactions(&self, days: u32, host: Option<&str>) -> Result<Value, Value> {
        crate::analytics_owner_interactions::report(
            &self.executable,
            &self.index_path,
            &self.store_root,
            days,
            host,
        )
    }

    fn pilot_attempts(&self, params: &BTreeMap<String, String>) -> Result<Value, Value> {
        crate::analytics_pilot_attempts::report(self.pilot_events.as_deref(), params, |start_ms| {
            let manifest = self.manifest().ok()?;
            let result = query::run(
                &self.executable,
                &self.store_root,
                &crate::analytics_pilot_attempts::run_request(start_ms),
            )
            .ok()?;
            (result.snapshot == manifest.generation.to_string()).then_some(result)
        })
    }

    fn tasks(&self, params: &BTreeMap<String, String>) -> Result<Value, Value> {
        crate::analytics_tasks::report(
            self,
            params,
            semon_asi::Clock::now_ms(&semon_asi::SystemClock),
        )
    }

    fn communication(&self, params: &BTreeMap<String, String>) -> Result<Value, Value> {
        crate::analytics_communication::report(
            self,
            params,
            semon_asi::Clock::now_ms(&semon_asi::SystemClock),
        )
    }
}

pub(crate) fn unavailable(detail: &str) -> Value {
    crate::asi_error(
        "capability_unavailable",
        "Analytics report unavailable",
        detail,
    )
}

fn report_request(
    now_ms: i64,
    spend: bool,
    hosts: &Value,
    lanes: &Value,
    quota: Option<&Value>,
) -> Request {
    const DAY_MS: i64 = 86_400_000;
    let today = now_ms - now_ms % DAY_MS;
    let window_start = if spend {
        today - 89 * DAY_MS
    } else {
        now_ms - DAY_MS
    };
    let dt = |ms: i64| semon_asi::schema::dt_from_ms(Some(ms.max(0)));
    let mut params = vec![
        json!(now_ms),
        json!(hosts.to_string()),
        json!(dt(window_start)),
        json!(dt(now_ms)),
        json!(window_start),
    ];
    if spend {
        params.extend([
            json!(lanes.to_string()),
            quota.map_or(Value::Null, |cache| cache["fetched_at_utc"].clone()),
            json!(dt(today)),
        ]);
    }
    Request {
        query: if spend { SPEND_SQL } else { COMPLETENESS_SQL }.to_owned(),
        params,
        timeout_ms: 8_000,
        limit: 10_000,
        max_bytes: 4 * 1024 * 1024,
    }
}

pub(crate) fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn quota_cache_path() -> Option<PathBuf> {
    env_path("SEMON_AGY_USAGE_CACHE").or_else(|| {
        let state =
            env_path("XDG_STATE_HOME").or_else(|| Some(env_path("HOME")?.join(".local/state")))?;
        Some(state.join("semon/agy-usage-cache.json"))
    })
}

pub(crate) fn read_json(path: &Path, limit: u64) -> io::Result<Value> {
    serde_json::from_slice(&read_regular_file(path, limit)?).map_err(io::Error::other)
}

pub(crate) fn read_regular_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds input bounds",
        ));
    }
    let mut content = Vec::new();
    file.take(limit + 1).read_to_end(&mut content)?;
    if content.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds input bounds",
        ));
    }
    Ok(content)
}

fn received_hostname(root: &Path, id: &str) -> Option<String> {
    let facts = read_json(&received_facts_path(root, id)?, FACTS_LIMIT).ok()?;
    let host = facts["hostname"].as_str()?.trim();
    (!host.is_empty() && !host.eq_ignore_ascii_case(id)).then(|| host.to_owned())
}

pub(crate) fn received_facts_path(root: &Path, id: &str) -> Option<PathBuf> {
    if !semon_sessions::machine_id::valid(id) || !fs::symlink_metadata(root).ok()?.is_dir() {
        return None;
    }
    let dir = root.join(id);
    if !fs::symlink_metadata(&dir).ok()?.is_dir() {
        return None;
    }
    Some(dir.join("facts.json"))
}

pub(crate) fn read_lanes(path: &Path) -> io::Result<Value> {
    let lanes = read_json(path, CONFIG_LIMIT)?;
    if !lanes.is_object()
        || ["threads", "projects", "repos"].iter().any(|key| {
            lanes.get(key).is_some_and(|entries| {
                entries.as_object().is_none_or(|entries| {
                    entries
                        .values()
                        .any(|lane| lane.as_str().is_none_or(str::is_empty))
                })
            })
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid lane map",
        ));
    }
    Ok(lanes)
}

fn parse_quota(raw: Value) -> Option<Value> {
    let fetched = raw["fetched_at_utc"].as_str()?;
    let groups = raw["groups"]
        .as_array()?
        .iter()
        .map(|group| {
            let name = group["name"].as_str()?;
            let buckets = group["buckets"]
                .as_array()?
                .iter()
                .map(|bucket| {
                    let remaining = bucket["remaining_fraction"].as_f64()?.clamp(0.0, 1.0);
                    Some(json!({
                        "id": bucket["id"].as_str().unwrap_or_default(),
                        "name": bucket["name"].as_str().unwrap_or_default(),
                        "window": bucket["window"].as_str().unwrap_or_default(),
                        "remaining_fraction": remaining,
                        "remaining_pct": (remaining * 1000.0).round() / 10.0,
                        "used_pct": ((1.0 - remaining) * 1000.0).round() / 10.0,
                        "reset_time": bucket["reset_time"].as_str(),
                    }))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(json!({"name": name, "buckets": buckets}))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(json!({"fetched_at_utc": fetched, "groups": groups}))
}

fn coverage(cost: &Value) -> Value {
    let total = cost["total_tokens"].as_u64().unwrap_or_default();
    let unpriced = cost["unpriced_tokens"].as_u64().unwrap_or_default();
    json!({
        "total_tokens": total,
        "priced_tokens": total - unpriced,
        "unpriced_tokens": unpriced,
        "unpriced_pct": if total == 0 { 0.0 } else { 100.0 * unpriced as f64 / total as f64 },
        "priced_steps": cost["priced_steps"],
        "unpriced_steps": cost["unpriced_steps"],
    })
}

fn alerts(hosts: &[Value], pricing: &Value) -> Value {
    let silent = |provider| {
        hosts.iter().any(|host| {
            host["provider"] == provider && host["silent_over_24h_with_t3_runs"] == true
        })
    };
    json!({
        "claude_silent_over_24h_with_t3_runs": silent("claude"),
        "kiro_silent_over_24h_with_t3_runs": silent("kiro"),
        "unpriced_exceeds_5pct": pricing["unpriced_pct"].as_f64().unwrap_or_default() > 5.0,
    })
}

fn projection(fraction: &Value, today: &Value, previous: &Value) -> Option<Value> {
    let mut result = json!({"elapsed_day_fraction": fraction});
    for (name, field) in [
        ("exact", "exact_usd"),
        ("exact_plus_proxy", "exact_plus_proxy_usd"),
    ] {
        let baseline = previous[field].as_f64()? / 7.0;
        let projected = fraction
            .as_f64()
            .zip(today[field].as_f64())
            .map(|(f, usd)| usd / f);
        result[format!("{name}_projected_eod_usd")] = json!(projected);
        result[format!("{name}_prev_7d_daily_usd")] = json!(baseline);
        result[format!("{name}_projected_vs_7d_ratio")] = json!(
            projected
                .filter(|_| baseline > 0.0)
                .map(|usd| usd / baseline)
        );
    }
    Some(result)
}

fn quota_report(mut burn: Value, cached: Option<Value>) -> Option<Value> {
    let fields = burn.as_object_mut()?;
    let valid = fields.remove("cache_valid")?.as_bool()?;
    let cached = cached.filter(|_| valid);
    let source = if cached.is_some() {
        "cache"
    } else {
        "unavailable"
    };
    let cached = cached.unwrap_or_else(|| json!({"fetched_at_utc": null, "groups": []}));
    fields.extend(cached.as_object()?.clone());
    fields.insert("source".into(), json!(source));
    Some(burn)
}

fn render_report(result: QueryResult, spend: bool, cached: Option<Value>) -> Option<Value> {
    let mut hosts = Vec::new();
    let mut t3_sources = Vec::new();
    let mut sources = BTreeMap::new();
    let mut freshness = Value::Null;
    let mut quota = Value::Null;
    let mut pricing_24h = None;
    let mut periods = BTreeMap::new();
    let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in result.rows {
        let [section, payload]: [Value; 2] = row.try_into().ok()?;
        let mut value: Value = serde_json::from_str(payload.as_str()?).ok()?;
        match section.as_str()? {
            "freshness" => freshness = value,
            "quota" => quota = quota_report(value, cached.clone())?,
            "pricing_24h" => pricing_24h = Some(value),
            "host_provider" => hosts.push(value),
            "t3_source" => t3_sources.push(value),
            "source_freshness" => {
                let source = value.as_object_mut()?.remove("source")?;
                sources.insert(source.as_str()?.to_owned(), value);
            }
            "cost" => {
                let fields = value.as_object_mut()?;
                let section = fields.remove("section")?.as_str()?.to_owned();
                let label = fields.remove("label")?.as_str()?.to_owned();
                let model = fields.remove("model")?;
                let exact = fields.get("exact_usd")?.clone();
                fields.insert("metered_exact_usd".into(), exact);
                let key = match section.as_str() {
                    "period" => {
                        periods.insert(label, value);
                        continue;
                    }
                    "by_lane" => "lane",
                    "by_harness_model" => {
                        fields.insert("model".into(), model);
                        "harness"
                    }
                    "hourly_48h" | "daily_90d" => "bucket",
                    _ => return None,
                };
                fields.insert(key.into(), json!(label));
                groups.entry(section).or_default().push(value);
            }
            _ => return None,
        }
    }
    hosts.sort_by(|a, b| {
        (a["host"].as_str(), a["provider"].as_str())
            .cmp(&(b["host"].as_str(), b["provider"].as_str()))
    });
    t3_sources.sort_by(|a, b| a["host"].as_str().cmp(&b["host"].as_str()));
    let pricing = coverage(if spend {
        periods.get("24h")?
    } else {
        pricing_24h.as_ref()?
    });
    let completeness = json!({
        "schema": "semon-analytics-completeness/v1",
        "generated_at_utc": freshness["generated_at_utc"],
        "snapshot": result.snapshot,
        "asi_schema_version": result.asi_schema_version,
        "sources": sources,
        "t3_sources": t3_sources,
        "alerts": alerts(&hosts, &pricing),
        "by_host_provider": hosts,
        "pricing_24h": pricing,
    });
    if !spend {
        return Some(completeness);
    }

    let today = periods.get("today")?;
    let previous = periods.get("prev_7d")?;
    let pricing_coverage = json!({"today": coverage(today), "prev_7d": coverage(previous)});
    let eod = projection(&freshness["elapsed_day_fraction"], today, previous)?;
    periods.remove("prev_7d");
    periods.insert("eod_projection".into(), eod);
    let mut rows = |group: &str, key: &str| {
        let mut entries = groups.remove(group).unwrap_or_default();
        entries.sort_by(|a, b| {
            (a[key].as_str(), a["model"].as_str()).cmp(&(b[key].as_str(), b["model"].as_str()))
        });
        entries
    };
    Some(json!({
        "schema": "semon-analytics-spend/v1",
        "date_utc": freshness["date_utc"],
        "generated_at_utc": freshness["generated_at_utc"],
        "snapshot": result.snapshot,
        "asi_schema_version": result.asi_schema_version,
        "totals": periods,
        "by_lane": rows("by_lane", "lane"),
        "by_harness_model": rows("by_harness_model", "harness"),
        "buckets": {
            "hourly_48h": rows("hourly_48h", "bucket"),
            "daily_90d": rows("daily_90d", "bucket"),
        },
        "pricing_coverage": pricing_coverage,
        "freshness": freshness,
        "antigravity_quota": quota,
        "completeness": completeness,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completeness_alerts_distinguish_providers_and_use_a_strict_threshold() {
        let source = |provider, silent| {
            json!({
                "provider": provider, "silent_over_24h_with_t3_runs": silent,
            })
        };
        let hosts = [
            source("claude", true),
            source("kiro", false),
            source("codex", true),
        ];
        let boundary = coverage(&json!({"total_tokens": 10000, "unpriced_tokens": 500}));
        assert_eq!(boundary["unpriced_pct"], 5.0);
        assert_eq!(
            alerts(&hosts, &boundary),
            json!({
                "claude_silent_over_24h_with_t3_runs": true,
                "kiro_silent_over_24h_with_t3_runs": false,
                "unpriced_exceeds_5pct": false,
            })
        );
        let above = coverage(&json!({"total_tokens": 10000, "unpriced_tokens": 501}));
        assert_eq!(above["unpriced_pct"], 5.01);
        assert_eq!(
            alerts(&[source("kiro", true)], &above),
            json!({
                "claude_silent_over_24h_with_t3_runs": false,
                "kiro_silent_over_24h_with_t3_runs": true,
                "unpriced_exceeds_5pct": true,
            })
        );
    }

    #[test]
    fn projection_uses_the_separate_exact_and_combined_baselines() {
        let today = json!({"exact_usd": 2, "exact_plus_proxy_usd": 10});
        let prior = json!({"exact_usd": 14, "exact_plus_proxy_usd": 28});
        let early = projection(&Value::Null, &today, &prior).unwrap();
        assert!(early["elapsed_day_fraction"].is_null());
        assert!(early["exact_projected_eod_usd"].is_null());
        assert!(early["exact_plus_proxy_projected_vs_7d_ratio"].is_null());
        let noon = projection(&json!(0.5), &today, &prior).unwrap();
        assert_eq!(noon["exact_projected_eod_usd"], 4.0);
        assert_eq!(noon["exact_plus_proxy_projected_eod_usd"], 20.0);
        assert_eq!(noon["exact_projected_vs_7d_ratio"], 2.0);
        assert_eq!(noon["exact_plus_proxy_projected_vs_7d_ratio"], 5.0);
    }

    #[test]
    fn quota_cache_recovers_only_usage_fields_and_keeps_the_sql_burn() {
        assert!(parse_quota(json!({"groups": []})).is_none());
        let cache = parse_quota(json!({
            "fetched_at_utc": "2026-12-02T10:00:00Z",
            "groups": [{"name":"Gemini", "buckets": [{
                "id":"gemini-5h", "remaining_fraction": 0.25, "used_pct": 0,
                "reset_time":"2026-12-02T15:00:00Z", "private": "discard"
            }]}],
            "burn_proxy_5h_tokens": 100,
        }))
        .unwrap();
        let report = quota_report(
            json!({"cache_valid": true, "stale": true, "burn_proxy_5h_tokens": 42}),
            Some(cache.clone()),
        )
        .unwrap();
        assert_eq!(report["source"], "cache");
        assert_eq!(report["groups"][0]["buckets"][0]["used_pct"], 75.0);
        assert_eq!(report["burn_proxy_5h_tokens"], 42);
        assert_eq!(report["stale"], true);
        assert!(report["groups"][0]["buckets"][0].get("private").is_none());
        let invalid =
            quota_report(json!({"cache_valid": false, "stale":false}), Some(cache)).unwrap();
        assert_eq!(invalid["source"], "unavailable");
        assert_eq!(invalid["groups"], json!([]));
    }

    #[test]
    fn report_request_keeps_configuration_in_bounded_parameters() {
        let request = report_request(
            1_796_212_800_000,
            true,
            &json!({}),
            &json!({"projects":{"host:/path":"lane"}}),
            None,
        );
        assert!(request.query.len() <= query::MAX_SQL_BYTES);
        assert_eq!(request.max_bytes, query::MAX_RESPONSE_BYTES);
        assert_eq!(request.limit, 10_000);
        assert_eq!(request.timeout_ms, 8_000);
        assert!(!request.query.contains("host:/path"));
        assert!(request.params[5].as_str().unwrap().contains("host:/path"));
    }
}

#[cfg(test)]
#[path = "analytics_api_tests.rs"]
mod report_tests;
