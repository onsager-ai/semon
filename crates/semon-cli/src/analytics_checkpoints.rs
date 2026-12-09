//! Freshness observations from the published manifest and receiver heartbeats.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, SecondsFormat};
use semon_asi::{
    Manifest,
    store::{SourceCheckpoint, SourceState},
};
use semon_push::receiver::{FACTS_FILE, T3_TELEMETRY_FILE};
use semon_sessions::{origin_projection::checkpoint_status, received_registry};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    ReportAdmission, admit_report_store,
    analytics_api::{FACTS_LIMIT, read_regular_file, received_facts_path, unavailable},
};

const PENDING_STALE_MS: i64 = 120_000;
const HEARTBEAT_STALE_MS: i64 = 900_000;
const QUIET_MS: i64 = 3_600_000;

type Sources = BTreeMap<(String, String), SourceCheckpoint>;

pub(crate) fn report(
    index_path: &Path,
    store_root: &Path,
    receiver: Option<&Path>,
    query_worker_ready: bool,
) -> Result<Value, Value> {
    let (manifest, updated) = admit_report_store(index_path, store_root, ReportAdmission::Metadata)
        .map_err(|_| unavailable("store"))?
        .unwrap_or_else(|| (Manifest::empty(), None));
    let now = epoch_ms(SystemTime::now()).ok_or_else(|| unavailable("clock"))?;
    let mut remotes =
        read_remotes(&manifest, store_root, receiver).map_err(|_| unavailable("enrollment"))?;
    let local = semon_sessions::observed_local_hostname(&semon_sessions::Options::default())
        .and_then(|hostname| canonical(&hostname))
        .unwrap_or_else(|| "localhost".to_owned());
    let mut sources = Sources::new();
    let mut inventory_walks = Vec::new();
    let mut pending_stale = false;
    let mut add = |host: &str, source: &str, checkpoint: &SourceCheckpoint| {
        pending_stale |= pending_is_stale(checkpoint, now);
        merge_source(&mut sources, host, source, checkpoint);
    };

    let origins: BTreeSet<_> = manifest
        .checkpoints
        .keys()
        .chain(manifest.origin_identities.keys())
        .chain(manifest.source_checkpoints.keys().filter(|key| {
            manifest.source_checkpoints[*key]
                .keys()
                .any(|source| source != "t3")
        }))
        .collect();
    let mut missing_sources = BTreeMap::<&str, BTreeSet<&str>>::new();
    for uid in manifest.source_missing.keys() {
        if let Some((origin, remaining)) = uid.split_once('/')
            && let Some((source, _)) = remaining.split_once('/')
        {
            missing_sources.entry(origin).or_default().insert(source);
        }
    }
    for origin in origins {
        let enrollment = manifest
            .origin_identities
            .get(origin)
            .and_then(|identity| identity.enrollment_id.as_deref());
        let remote = enrollment.and_then(|id| remotes.get_mut(id));
        let recorded: Vec<_> = manifest
            .source_checkpoints
            .get(origin)
            .into_iter()
            .flatten()
            .filter(|(source, _)| source.as_str() != "t3")
            .collect();
        let host = remote
            .as_ref()
            .map_or(local.as_str(), |remote| remote.host.as_str());
        let status = manifest
            .checkpoints
            .get(origin)
            .and_then(|cursor| checkpoint_status(cursor));
        if let Some(walks) = status.as_ref().and_then(|status| status.inventory_walks) {
            inventory_walks.push(json!({
                "origin": origin,
                "host": host,
                "started": walks.started,
                "fallbacks": walks.fallbacks,
                "lastStartedAt": timestamp(walks.last_started_at_ms),
                "lastFallbackAt": timestamp(walks.last_fallback_at_ms),
            }));
        }
        if recorded.is_empty() {
            // An identity alone may belong to a T3-only publication.
            if !manifest.checkpoints.contains_key(origin) {
                continue;
            }
            let mut inferred = remote
                .as_ref()
                .map_or_else(BTreeSet::new, |remote| remote.inferred_sources.clone());
            if let Some(missing) = missing_sources.get(origin.as_str()) {
                inferred.extend(missing.iter().filter_map(|source| canonical(source)));
            }
            if inferred.is_empty() {
                inferred.insert("unknown".into());
            }
            let baseline = SourceCheckpoint {
                pending_backlog: u64::from(status.is_some_and(|status| status.pending_work)),
                ..SourceCheckpoint::default()
            };
            for source in &inferred {
                add(host, source, &baseline);
            }
            if let Some(remote) = remote {
                remote.published_sources.extend(inferred);
            }
        } else {
            for (source, checkpoint) in &recorded {
                add(host, source, checkpoint);
            }
            if let Some(remote) = remote {
                remote.published_sources.extend(
                    recorded
                        .into_iter()
                        .filter_map(|(source, _)| canonical(source)),
                );
            }
        }
    }
    for (machine, snapshot) in &manifest.t3_snapshots {
        let remote = snapshot
            .enrollment_id
            .as_deref()
            .and_then(|id| remotes.get_mut(id));
        let host = match remote.as_ref() {
            Some(remote) => remote.host.clone(),
            None => canonical(machine).unwrap_or_else(|| local.clone()),
        };
        let checkpoint = manifest
            .source_checkpoints
            .get(machine)
            .and_then(|sources| sources.get("t3"))
            .cloned()
            .unwrap_or_default();
        add(&host, "t3", &checkpoint);
        if let Some(remote) = remote {
            remote.published_sources.insert("t3".into());
        }
    }
    let missing = missing_heartbeats(remotes.into_values(), now);
    let rows: Vec<_> = sources
        .into_iter()
        .map(|((host, source), checkpoint)| row(&host, &source, &checkpoint, now))
        .collect();
    Ok(json!({
        "schema": "semon-analytics-checkpoints/v1",
        "observedAt": timestamp(Some(now)),
        "asiSnapshot": manifest.generation.to_string(),
        "storeUpdatedAt": timestamp(updated.and_then(epoch_ms)),
        "queryWorkerReady": query_worker_ready,
        "sources": rows,
        "inventoryWalks": inventory_walks,
        "alerts": {
            "anyPendingOlderThan120s": pending_stale,
            "missingHeartbeatSources": missing,
        },
    }))
}

struct Remote {
    host: String,
    enrolled: bool,
    heartbeat: Option<i64>,
    inferred_sources: BTreeSet<String>,
    published_sources: BTreeSet<String>,
}

fn read_remotes(
    manifest: &Manifest,
    store_root: &Path,
    receiver: Option<&Path>,
) -> io::Result<BTreeMap<String, Remote>> {
    let registered = match receiver.map(received_registry::read_machines).transpose() {
        Ok(records) => records.unwrap_or_default(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let mut ids: BTreeMap<_, _> = registered
        .into_iter()
        .map(|entry| (entry.id, (entry.active, entry.owner_name)))
        .collect();
    for id in manifest
        .origin_identities
        .values()
        .filter_map(|identity| identity.enrollment_id.as_ref())
        .chain(
            manifest
                .t3_snapshots
                .values()
                .filter_map(|entry| entry.enrollment_id.as_ref()),
        )
    {
        ids.entry(id.clone()).or_default();
    }
    let staged = store_root.join("received-indexes");
    let incoming = receiver.map(|root| root.join("machines"));
    let mut remotes = BTreeMap::new();
    let recorded: BTreeSet<_> = manifest
        .origin_identities
        .iter()
        .filter(|(origin, _)| {
            manifest
                .source_checkpoints
                .get(*origin)
                .is_some_and(|sources| sources.keys().any(|source| source != "t3"))
        })
        .filter_map(|(_, identity)| identity.enrollment_id.as_deref())
        .collect();
    for (id, (enrolled, owner_name)) in ids {
        let staged = received_facts_path(&staged, &id);
        let incoming = incoming
            .as_deref()
            .and_then(|root| received_facts_path(root, &id));
        let heartbeat = match receiver {
            Some(_) => incoming.as_deref().and_then(|facts| {
                [FACTS_FILE, "status.json", T3_TELEMETRY_FILE]
                    .into_iter()
                    .filter_map(|name| modified_ms(&facts.with_file_name(name)))
                    .max()
            }),
            None => staged.as_deref().and_then(modified_ms),
        };
        let owner = owner_name.as_deref().and_then(canonical);
        let (observed_host, inferred_sources) = if owner.is_some() && recorded.contains(id.as_str())
        {
            (None, BTreeSet::new())
        } else {
            let (hostname, mut sources) = staged
                .as_deref()
                .and_then(|path| read_facts(path, &id))
                .unwrap_or_default();
            let hostname = hostname.or_else(|| {
                let (hostname, incoming_sources) = read_facts(incoming.as_deref()?, &id)?;
                sources.extend(incoming_sources);
                hostname
            });
            (hostname, sources)
        };
        let host = owner
            .or(observed_host)
            .unwrap_or_else(|| canonical(&id).unwrap_or_else(|| id.to_lowercase()));
        remotes.insert(
            id,
            Remote {
                host,
                enrolled,
                heartbeat,
                inferred_sources,
                published_sources: BTreeSet::new(),
            },
        );
    }
    Ok(remotes)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Facts {
    hostname: String,
    native_names: Vec<NativeName>,
    codex_rollouts: Option<Vec<serde::de::IgnoredAny>>,
    reported_runs: Vec<serde::de::IgnoredAny>,
    proc_starts: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct NativeName {
    harness: String,
}

fn read_facts(path: &Path, id: &str) -> Option<(Option<String>, BTreeSet<String>)> {
    let facts: Facts = serde_json::from_slice(&read_regular_file(path, FACTS_LIMIT).ok()?).ok()?;
    let host = canonical(&facts.hostname).filter(|host| !host.eq_ignore_ascii_case(id));
    let mut sources: BTreeSet<_> = facts
        .native_names
        .iter()
        .filter_map(|name| canonical(&name.harness))
        .collect();
    if facts
        .codex_rollouts
        .is_some_and(|rollouts| !rollouts.is_empty())
    {
        sources.insert("codex".into());
    }
    if !facts.reported_runs.is_empty() || !facts.proc_starts.is_empty() {
        sources.insert("claude".into());
    }
    Some((host, sources))
}

fn canonical(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_lowercase())
}

fn missing_heartbeats(remotes: impl IntoIterator<Item = Remote>, now: i64) -> BTreeSet<String> {
    let mut missing = BTreeSet::new();
    for remote in remotes {
        if !remote.enrolled
            || remote
                .heartbeat
                .is_some_and(|stamp| now.saturating_sub(stamp) <= HEARTBEAT_STALE_MS)
        {
            continue;
        }
        let mut sources = remote.published_sources;
        sources.extend(remote.inferred_sources);
        if sources.is_empty() {
            sources.insert("unknown".into());
        }
        missing.extend(
            sources
                .into_iter()
                .map(|source| format!("{}/{source}", remote.host)),
        );
    }
    missing
}

fn merge_source(sources: &mut Sources, host: &str, source: &str, checkpoint: &SourceCheckpoint) {
    let Some(source) = canonical(source) else {
        return;
    };
    let entry = sources.entry((host.to_owned(), source)).or_default();
    entry.last_event_at_ms = entry.last_event_at_ms.max(checkpoint.last_event_at_ms);
    entry.last_ingested_at_ms = entry
        .last_ingested_at_ms
        .max(checkpoint.last_ingested_at_ms);
    entry.pending_backlog = entry
        .pending_backlog
        .saturating_add(checkpoint.pending_backlog);
    if checkpoint.state == SourceState::Error || entry.state == SourceState::Healthy {
        entry.state = checkpoint.state;
    }
}

fn pending_is_stale(checkpoint: &SourceCheckpoint, now: i64) -> bool {
    checkpoint.pending_backlog > 0
        && checkpoint
            .last_ingested_at_ms
            .or(checkpoint.last_event_at_ms)
            .is_some_and(|stamp| now.saturating_sub(stamp) > PENDING_STALE_MS)
}

fn row(host: &str, source: &str, checkpoint: &SourceCheckpoint, now: i64) -> Value {
    let event_age = checkpoint
        .last_event_at_ms
        .map(|event| now.saturating_sub(event).max(0));
    let (status, cause) = match checkpoint.state {
        SourceState::ThermalPaused => (
            "thermal_paused",
            Some("The writer paused for host temperature."),
        ),
        SourceState::Error => (
            "error",
            Some("The analytics writer could not finish publishing."),
        ),
        SourceState::Healthy if checkpoint.pending_backlog > 0 => (
            "lagging",
            Some("The analytics writer has more input to process."),
        ),
        SourceState::Healthy if event_age.is_none_or(|age| age > QUIET_MS) => ("quiet", None),
        SourceState::Healthy => ("ok", None),
    };
    json!({
        "host": host,
        "source": source,
        "kind": if source == "t3" { "t3" } else { "harness" },
        "lastEventAt": timestamp(checkpoint.last_event_at_ms),
        "lastIngestedAt": timestamp(checkpoint.last_ingested_at_ms),
        "lagSeconds": event_age.map(|ms| ms / 1000),
        "pendingBacklog": checkpoint.pending_backlog,
        "status": status,
        "cause": cause,
    })
}

fn timestamp(ms: Option<i64>) -> Option<String> {
    Some(DateTime::from_timestamp_millis(ms?)?.to_rfc3339_opts(SecondsFormat::Secs, true))
}

fn modified_ms(path: &Path) -> Option<i64> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    epoch_ms(metadata.modified().ok()?)
}

fn epoch_ms(time: SystemTime) -> Option<i64> {
    let elapsed = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(elapsed.as_millis()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_and_source_status_follow_the_wire_contract() {
        let now = 1_766_000_000_123;
        assert_eq!(
            timestamp(Some(1_765_000_000_999)).as_deref(),
            Some("2025-12-06T05:46:40Z")
        );
        assert_eq!(timestamp(None), None);
        for (state, pending, age, expected) in [
            (SourceState::Healthy, 0, Some(-1000), "ok"),
            (SourceState::Healthy, 0, Some(QUIET_MS), "ok"),
            (SourceState::Healthy, 0, Some(QUIET_MS + 1), "quiet"),
            (SourceState::Healthy, 0, None, "quiet"),
            (SourceState::Healthy, 1, None, "lagging"),
            (SourceState::Error, 1, Some(1000), "error"),
            (SourceState::ThermalPaused, 1, Some(1000), "thermal_paused"),
        ] {
            let checkpoint = SourceCheckpoint {
                last_event_at_ms: age.map(|age| now - age),
                pending_backlog: pending,
                state,
                ..SourceCheckpoint::default()
            };
            let source = row("alpha", "codex", &checkpoint, now);
            assert_eq!(source["status"], expected);
            assert_eq!(
                source["cause"].is_null(),
                matches!(expected, "ok" | "quiet")
            );
            assert_eq!(
                source["lagSeconds"],
                json!(age.map(|age| age.max(0) / 1000))
            );
        }
    }

    #[test]
    fn pending_uses_ingest_time_and_falls_back_to_event_time() {
        let mut source = SourceCheckpoint {
            last_event_at_ms: Some(1000),
            last_ingested_at_ms: Some(2000),
            pending_backlog: 1,
            ..SourceCheckpoint::default()
        };
        assert!(!pending_is_stale(&source, 122_000));
        assert!(pending_is_stale(&source, 122_001));
        source.last_ingested_at_ms = None;
        assert!(pending_is_stale(&source, 122_000));
        source.pending_backlog = 0;
        assert!(!pending_is_stale(&source, 122_000));
    }

    #[test]
    fn receiver_status_and_t3_pushes_clear_missing_heartbeat_alerts() {
        use std::{io::Write, time::Duration};

        const ID: &str = "machine-123456789abcdeff";
        let receiver = tempfile::tempdir().unwrap();
        let root = receiver.path();
        let machine = root.join("machines").join(ID);
        fs::create_dir_all(&machine).unwrap();
        fs::create_dir(root.join("enrollment")).unwrap();
        fs::write(
            root.join("enrollment/registry.json"),
            json!({
                "format": received_registry::RECEIVER_FORMAT,
                "machines": [{"id": ID, "directory": ID, "owner_name": "alpha"}],
            })
            .to_string(),
        )
        .unwrap();

        let now = UNIX_EPOCH + Duration::from_secs(1_766_000_000);
        let write = |name: &str, bytes: &[u8], modified| {
            let mut file = fs::File::create(machine.join(name)).unwrap();
            file.write_all(bytes).unwrap();
            file.set_modified(modified).unwrap();
        };
        let missing = || {
            let remotes = read_remotes(&Manifest::empty(), root, Some(root)).unwrap();
            missing_heartbeats(remotes.into_values(), epoch_ms(now).unwrap())
        };
        write(
            FACTS_FILE,
            br#"{"native_names":[{"harness":"codex"}]}"#,
            now - Duration::from_secs(1200),
        );
        assert_eq!(missing(), BTreeSet::from(["alpha/codex".into()]));
        write("status.json", b"{}", now);
        assert!(missing().is_empty());

        fs::remove_file(machine.join(FACTS_FILE)).unwrap();
        fs::remove_file(machine.join("status.json")).unwrap();
        assert_eq!(missing(), BTreeSet::from(["alpha/unknown".into()]));
        write(T3_TELEMETRY_FILE, b"{}", now);
        assert!(missing().is_empty());
    }

    #[test]
    fn unpaired_machines_are_not_monitored_but_active_pairings_are() {
        const ACTIVE: &str = "machine-123456789abcdeff";
        const UNPAIRED: &str = "machine-223456789abcdeff";
        const REPAIRED: &str = "machine-323456789abcdeff";
        let receiver = tempfile::tempdir().unwrap();
        fs::create_dir(receiver.path().join("enrollment")).unwrap();
        fs::write(
            receiver.path().join("enrollment/registry.json"),
            json!({
                "format": received_registry::RECEIVER_FORMAT,
                "machines": [
                    {"id": ACTIVE, "directory": ACTIVE, "owner_name": "active"},
                    {"id": UNPAIRED, "directory": UNPAIRED, "owner_name": "unpaired"},
                    {"id": REPAIRED, "directory": REPAIRED, "owner_name": "repaired"}
                ],
                "simple_pair": {"tokens": [
                    {"enrollment_id": ACTIVE, "revoked_at": null},
                    {"enrollment_id": UNPAIRED, "revoked_at": 1},
                    {"enrollment_id": REPAIRED, "revoked_at": 1},
                    {"enrollment_id": REPAIRED, "revoked_at": null}
                ]}
            })
            .to_string(),
        )
        .unwrap();
        let remotes =
            read_remotes(&Manifest::empty(), receiver.path(), Some(receiver.path())).unwrap();
        let missing = missing_heartbeats(remotes.into_values(), 1_000_000_000);
        assert_eq!(
            missing,
            BTreeSet::from(["active/unknown".into(), "repaired/unknown".into(),])
        );
    }

    #[test]
    fn only_missing_or_overdue_enrolled_heartbeats_alert() {
        let remote = |host: &str, enrolled, heartbeat| Remote {
            host: host.into(),
            enrolled,
            heartbeat,
            inferred_sources: BTreeSet::from(["codex".into()]),
            published_sources: BTreeSet::from(["t3".into()]),
        };
        let missing = missing_heartbeats(
            [
                remote("new", true, Some(1000)),
                remote("expired", true, Some(999)),
                remote("missing", true, None),
                remote("unenrolled", false, None),
            ],
            1000 + HEARTBEAT_STALE_MS,
        );
        assert_eq!(
            missing,
            BTreeSet::from([
                "expired/codex".into(),
                "expired/t3".into(),
                "missing/codex".into(),
                "missing/t3".into(),
            ])
        );
    }
}
