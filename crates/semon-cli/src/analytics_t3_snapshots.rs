//! Body-free T3 inputs and shared attribution for curated analytics reports.
use std::{collections::BTreeMap, path::Path};

use chrono::{DateTime, SecondsFormat, Utc};
use semon_asi::{
    Manifest,
    projection::t3::{Snapshot, WbMessage, valid_token},
    query::{self, QueryResult, Request},
};
use serde_json::{Value, json};

use crate::analytics_api::{read_lanes, unavailable};

pub(crate) const DAY_MS: i64 = 86_400_000;

pub(crate) fn timestamp(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

pub(crate) fn minutes(ms: i64) -> f64 {
    ms as f64 / 60_000.0
}

pub(crate) fn normalize(host: &str) -> String {
    host.trim().to_lowercase()
}

pub(crate) fn load_window(
    root: &Path,
    cache: &Path,
    machines: Option<&Path>,
    manifest: &Manifest,
    since_ms: i64,
    through_ms: i64,
) -> Result<BTreeMap<String, Snapshot>, Value> {
    let mut snapshots = BTreeMap::new();
    let local =
        semon_sessions::t3_sidecar::load_local_t3_sidecar_window(root, since_ms, through_ms)
            .map_err(|_| unavailable("t3_telemetry"))?;
    if let Some(local) = local {
        snapshots.insert(local_host(), local);
    }
    if let Some(machines) = machines {
        snapshots.extend(
            crate::materialize::received_report_snapshots(machines, cache, manifest)
                .map_err(|_| unavailable("t3_telemetry"))?,
        );
    }
    Ok(snapshots)
}

pub(crate) fn local_host() -> String {
    semon_sessions::observed_local_hostname(&semon_sessions::Options::default())
        .as_deref()
        .map(normalize)
        .unwrap_or_else(|| "localhost".to_owned())
}

pub(crate) struct LaneMap(Value);

impl LaneMap {
    pub(crate) fn load(path: Option<&Path>) -> Result<Self, Value> {
        Ok(Self(
            path.map(read_lanes)
                .transpose()
                .map_err(|_| unavailable("lane_map"))?
                .unwrap_or_default(),
        ))
    }

    pub(crate) fn lane(&self, host: &str, thread: &str, metadata: &Threads) -> &str {
        let entry = metadata.get(host, thread);
        let root = entry.and_then(|t| metadata.get(host, &t.family));
        let workspace = root
            .and_then(|t| t.workspace.as_deref())
            .or_else(|| entry.and_then(|t| t.workspace.as_deref()));
        let repository = entry
            .and_then(|t| t.repository.as_deref())
            .filter(|repo| *repo != "unknown")
            .or_else(|| root.and_then(|t| t.repository.as_deref()));
        self.0["threads"][format!("{host}:{thread}")]
            .as_str()
            .or_else(|| self.0["threads"][thread].as_str())
            .or_else(|| {
                workspace.and_then(|path| self.0["projects"][format!("{host}:{path}")].as_str())
            })
            .or_else(|| {
                repository.and_then(|repo| {
                    self.0["repos"][repo].as_str().or_else(|| {
                        self.0["repos"][repo.rsplit('/').next().unwrap_or(repo)].as_str()
                    })
                })
            })
            .unwrap_or("unattributed")
    }

    pub(crate) fn chief(&self, threads: &Threads) -> Option<String> {
        valid_id(&self.0["chief_pm"]["thread"])
            .or_else(|| {
                std::env::var("SEMON_CHIEF_PM_THREAD")
                    .ok()
                    .filter(|id| valid_token(id))
            })
            .or_else(configured_chief)
            .or_else(|| {
                threads.0.iter().find_map(|(host, entries)| {
                    entries
                        .keys()
                        .find(|id| self.lane(host, id, threads) == "coase")
                        .cloned()
                })
            })
            .or_else(|| {
                self.0["threads"]
                    .as_object()?
                    .iter()
                    .find_map(|(id, lane)| {
                        (lane == "coase").then(|| {
                            id.split_once(':')
                                .filter(|(host, _)| threads.0.contains_key(*host))
                                .map_or(id.as_str(), |(_, tail)| tail)
                                .to_owned()
                        })
                    })
            })
    }
}

fn valid_id(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|id| valid_token(id))
        .map(str::to_owned)
}

fn configured_chief() -> Option<String> {
    use crate::analytics_api::{CONFIG_LIMIT, env_path, read_json};

    let state = env_path("AGENT_WORKBENCH_STATE_HOME")
        .or_else(|| env_path("XDG_STATE_HOME"))
        .or_else(|| Some(env_path("HOME")?.join(".local/state")))?;
    let workers = read_json(&state.join("agent-workbench/workers.json"), CONFIG_LIMIT).ok()?;
    valid_id(&workers["base"]["policy"]["chief_pm"]["thread"])
}

#[derive(Default)]
pub(crate) struct Threads(BTreeMap<String, BTreeMap<String, Thread>>);

struct Thread {
    family: String,
    workspace: Option<String>,
    repository: Option<String>,
    subagent: bool,
}

impl Threads {
    pub(crate) fn from_snapshots(snapshots: &BTreeMap<String, Snapshot>) -> Self {
        let mut threads = Self::default();
        for (host, snapshot) in snapshots {
            for thread in &snapshot.threads {
                threads.0.entry(host.clone()).or_default().insert(
                    thread.thread_id.clone(),
                    Thread {
                        family: thread
                            .root_thread_id
                            .clone()
                            .unwrap_or_else(|| thread.thread_id.clone()),
                        workspace: thread.workspace_root.clone(),
                        repository: Some(thread.repo_key.clone()),
                        subagent: thread.is_subagent(),
                    },
                );
            }
        }
        threads
    }

    fn get(&self, host: &str, thread: &str) -> Option<&Thread> {
        self.0.get(host)?.get(thread)
    }

    pub(crate) fn family<'a>(&'a self, host: &str, thread: &'a str) -> &'a str {
        self.get(host, thread)
            .map_or(thread, |entry| entry.family.as_str())
    }

    pub(crate) fn is_subagent(&self, host: &str, thread: &str) -> bool {
        self.get(host, thread).is_some_and(|entry| entry.subagent)
    }

    pub(crate) fn sender_host<'a>(&'a self, host: &'a str, sender: &str) -> &'a str {
        if self.get(host, sender).is_some() {
            return host;
        }
        let mut known = self
            .0
            .iter()
            .filter(|(_, entries)| entries.contains_key(sender));
        match (known.next(), known.next()) {
            (Some((origin, _)), None) => origin,
            _ => host,
        }
    }

    pub(crate) fn apply(&mut self, row: Evidence<'_>) {
        self.0.entry(row.host.to_owned()).or_default().insert(
            row.thread.to_owned(),
            Thread {
                family: row.item.unwrap_or(row.thread).to_owned(),
                workspace: row.text.map(str::to_owned),
                repository: row.extra.map(str::to_owned),
                subagent: row.flag.unwrap_or(false),
            },
        );
    }
}

pub(crate) fn messages(snapshots: &BTreeMap<String, Snapshot>) -> Vec<(&str, &WbMessage)> {
    let mut rows: Vec<_> = snapshots
        .iter()
        .flat_map(|(host, snapshot)| {
            snapshot
                .wb_messages
                .iter()
                .filter(|row| row.is_valid())
                .map(|row| (host.as_str(), row))
        })
        .collect();
    rows.sort_by_key(|(host, row)| (row.observed_at, *host, row.message_id.as_str()));
    rows
}

pub(crate) struct Filters<'a> {
    pub days: i64,
    pub lane: Option<&'a str>,
    pub host: Option<String>,
}

pub(crate) fn invalid(key: &str) -> Value {
    crate::asi_error("invalid_argument", "Invalid analytics parameter", key)
}

impl<'a> Filters<'a> {
    pub(crate) fn parse(
        params: &'a BTreeMap<String, String>,
        default_days: i64,
        extra: &[&str],
    ) -> Result<Self, Value> {
        let mut filters = Self {
            days: default_days,
            lane: None,
            host: None,
        };
        for (name, value) in params {
            if value.trim().is_empty() || value.len() > 160 || value.chars().any(char::is_control) {
                return Err(invalid(name));
            }
            match name.as_str() {
                "days" => {
                    filters.days = value
                        .parse::<i64>()
                        .ok()
                        .filter(|days| {
                            (1..=90).contains(days) && value.bytes().all(|b| b.is_ascii_digit())
                        })
                        .ok_or_else(|| invalid(name))?
                }
                "lane" => filters.lane = Some(value),
                "host" => filters.host = Some(normalize(value)),
                name if extra.contains(&name) => (),
                _ => return Err(invalid("request")),
            }
        }
        Ok(filters)
    }

    pub(crate) fn matches(&self, host: &str, lane: &str) -> bool {
        self.host.as_deref().is_none_or(|filter| filter == host)
            && self.lane.is_none_or(|filter| filter == lane)
    }
}

pub(crate) fn evidence_request(
    since: i64,
    pivot: i64,
    now: i64,
    tasks: bool,
    chief: Option<&str>,
    pilot_keys: &[String],
) -> Request {
    Request {
        query: include_str!("analytics_communication.sql").to_owned(),
        params: vec![
            json!(since),
            json!(pivot),
            json!(now),
            json!(u8::from(tasks)),
            json!(chief),
            json!(serde_json::to_string(pilot_keys).expect("pilot keys serialize")),
        ],
        timeout_ms: 8_000,
        limit: 10_000,
        max_bytes: query::MAX_RESPONSE_BYTES,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Evidence<'a> {
    pub kind: &'a str,
    pub host: &'a str,
    pub thread: &'a str,
    pub item: Option<&'a str>,
    pub text: Option<&'a str>,
    pub extra: Option<&'a str>,
    pub flag: Option<bool>,
    pub first: Option<i64>,
    pub second: Option<i64>,
    pub count: Option<u64>,
}

pub(crate) fn evidence(result: &QueryResult) -> Result<Vec<Evidence<'_>>, Value> {
    let invalid = || unavailable("t3_evidence");
    let mut rows = Vec::new();
    for row in &result.rows {
        let [kind, host, arrays @ ..] = row.as_slice() else {
            return Err(invalid());
        };
        let (kind, host) = (
            kind.as_str().ok_or_else(invalid)?,
            host.as_str().ok_or_else(invalid)?,
        );
        let columns: Vec<_> = arrays
            .iter()
            .map(Value::as_array)
            .collect::<Option<_>>()
            .ok_or_else(invalid)?;
        let [thread, item, text, extra, flag, first, second, count] = columns.as_slice() else {
            return Err(invalid());
        };
        if columns.iter().any(|column| column.len() != thread.len()) {
            return Err(invalid());
        }
        for index in 0..thread.len() {
            rows.push(Evidence {
                kind,
                host,
                thread: thread[index].as_str().ok_or_else(invalid)?,
                item: item[index].as_str(),
                text: text[index].as_str(),
                extra: extra[index].as_str(),
                flag: flag[index].as_bool(),
                first: first[index].as_i64(),
                second: second[index].as_i64(),
                count: count[index].as_u64(),
            });
        }
    }
    Ok(rows)
}
