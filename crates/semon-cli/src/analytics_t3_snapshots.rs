//! Body-free T3 inputs and shared attribution for curated analytics reports.
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use chrono::{DateTime, SecondsFormat, Utc};
use semon_asi::{
    Manifest,
    projection::t3::{Snapshot, WbMessage, valid_token},
    query::{self, QueryResult, Request},
};
use semon_sessions::{received_generation::sha256_hex, t3_sidecar};
use serde_json::{Value, json};

use crate::{
    analytics_api::{FileStamp, read_lanes, unavailable},
    analytics_spend,
};

pub(crate) const DAY_MS: i64 = 86_400_000;

pub(crate) fn timestamp(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

pub(crate) fn minutes(ms: i64) -> f64 {
    ms as f64 / 60_000.0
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

pub(crate) fn normalize(host: &str) -> String {
    host.trim().to_lowercase()
}

pub(crate) type Snapshots = BTreeMap<String, Arc<Snapshot>>;

#[derive(Default)]
pub(crate) struct SnapshotCache(Mutex<VecDeque<CachedSnapshot>>);

type ShardStamps = Vec<(PathBuf, FileStamp)>;

#[derive(PartialEq)]
enum SnapshotStamps {
    File(FileStamp),
    Window(ShardStamps),
}

impl SnapshotStamps {
    fn bytes(&self) -> u64 {
        match self {
            Self::File(stamp) => stamp.len,
            Self::Window(stamps) => stamps.iter().map(|(_, stamp)| stamp.len).sum(),
        }
    }

    fn same_files(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File(_), Self::File(_)) => true,
            (Self::Window(a), Self::Window(b)) => a
                .iter()
                .map(|(path, _)| path)
                .eq(b.iter().map(|(path, _)| path)),
            _ => false,
        }
    }
}

struct CachedSnapshot {
    path: PathBuf,
    stamps: SnapshotStamps,
    snapshot: Arc<Snapshot>,
}

const MAX_INPUT_BYTES: u64 = 48 * 1024 * 1024;

fn open_stamped(path: &Path) -> io::Result<(File, FileStamp)> {
    // The descriptor-bound open also refuses links in parent directories.
    let file = semon_sessions::open_read_only_input(path)?;
    let stamp = FileStamp::regular(&fs::symlink_metadata(path)?)?;
    if stamp != FileStamp::regular(&file.metadata()?)? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((file, stamp))
}

// Match the local sidecar reader's UTC shard selection and context days.
fn local_shard_stamps(root: &Path, since: i64, through: i64) -> io::Result<Option<ShardStamps>> {
    let dir = root.join("t3-telemetry");
    match fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let day = |ms| DateTime::<Utc>::from_timestamp_millis(ms).map(|time| time.date_naive());
    let from = day(since.saturating_sub(DAY_MS));
    let through = day(through.saturating_add(DAY_MS));
    let mut paths = vec![dir.join("open-tasks.json.zst")];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let date = name
            .to_str()
            .and_then(|name| name.strip_prefix("dt=")?.strip_suffix(".json.zst"))
            .filter(|date| date.len() == 10)
            .and_then(|date| date.parse::<chrono::NaiveDate>().ok());
        if date.is_some_and(|date| {
            from.is_none_or(|from| date >= from) && through.is_none_or(|through| date <= through)
        }) {
            paths.push(entry.path());
        }
    }
    paths.sort_unstable();
    let mut stamps = Vec::new();
    for path in paths {
        match open_stamped(&path) {
            Ok((_, stamp)) => stamps.push((path, stamp)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Some(stamps))
}

impl SnapshotCache {
    fn load_stamped(
        &self,
        path: &Path,
        stamps: SnapshotStamps,
        decode: impl FnOnce(&SnapshotStamps) -> io::Result<Snapshot>,
    ) -> io::Result<Arc<Snapshot>> {
        const MAX_ENTRIES: usize = 32;
        let mut entries = self
            .0
            .lock()
            .map_err(|_| io::Error::other("snapshot cache"))?;
        let previous = entries
            .iter()
            .position(|entry| entry.path == path && entry.stamps.same_files(&stamps))
            .and_then(|index| entries.remove(index));
        if let Some(entry) = previous.filter(|entry| entry.stamps == stamps) {
            let snapshot = Arc::clone(&entry.snapshot);
            entries.push_back(entry);
            return Ok(snapshot);
        }
        let snapshot = Arc::new(decode(&stamps)?);
        let bytes = stamps.bytes();
        if bytes <= MAX_INPUT_BYTES {
            let mut retained: u64 = entries.iter().map(|entry| entry.stamps.bytes()).sum();
            while entries.len() >= MAX_ENTRIES || retained + bytes > MAX_INPUT_BYTES {
                retained -= entries
                    .pop_front()
                    .expect("cache has entries to evict")
                    .stamps
                    .bytes();
            }
            entries.push_back(CachedSnapshot {
                path: path.to_owned(),
                stamps,
                snapshot: Arc::clone(&snapshot),
            });
        }
        Ok(snapshot)
    }

    pub(crate) fn load(
        &self,
        path: &Path,
        decode: impl FnOnce(&File) -> io::Result<Snapshot>,
    ) -> io::Result<Option<Arc<Snapshot>>> {
        let (file, stamp) = match open_stamped(path) {
            Ok(input) => input,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        self.load_stamped(path, SnapshotStamps::File(stamp), |_| {
            let snapshot = decode(&file)?;
            if stamp != FileStamp::regular(&file.metadata()?)? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(snapshot)
        })
        .map(Some)
    }

    fn load_local(
        &self,
        root: &Path,
        since: i64,
        through: i64,
    ) -> io::Result<Option<Arc<Snapshot>>> {
        let Some(stamps) = local_shard_stamps(root, since, through)? else {
            return self.load(&root.join(t3_sidecar::HOT_FILE), t3_sidecar::decode_hot);
        };
        self.load_stamped(root, SnapshotStamps::Window(stamps), |stamps| {
            let snapshot = t3_sidecar::load_local_t3_sidecar_shards(root, since, through)?
                .ok_or(io::ErrorKind::InvalidData)?;
            // An update during decoding must never be associated with an old stamp.
            if local_shard_stamps(root, since, through)?
                .map(SnapshotStamps::Window)
                .as_ref()
                != Some(stamps)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(snapshot)
        })
        .map(Some)
    }
}

pub(crate) fn load_window(
    snapshots_cache: &SnapshotCache,
    root: &Path,
    cache: &Path,
    machines: Option<&Path>,
    manifest: &Manifest,
    since_ms: i64,
    through_ms: i64,
) -> Result<Snapshots, Value> {
    let mut snapshots = BTreeMap::new();
    let local = snapshots_cache
        .load_local(root, since_ms, through_ms)
        .map_err(|_| unavailable("t3_telemetry"))?;
    if let Some(local) = local {
        snapshots.insert(local_host(), local);
    }
    if let Some(machines) = machines {
        snapshots.extend(
            crate::materialize::received_report_snapshots(
                machines,
                cache,
                manifest,
                snapshots_cache,
            )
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
    pub(crate) fn load(path: Option<&Path>, peers_file: Option<&Path>) -> Result<Self, Value> {
        let lanes = match path {
            Some(path) => read_lanes(path),
            None => analytics_spend::peer_lanes(peers_file),
        };
        lanes.map(Self).map_err(|_| unavailable("lane_map"))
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
        self.lane_for_scope(
            host,
            thread,
            Some(metadata.family(host, thread)),
            workspace,
            repository,
        )
    }

    pub(crate) fn lane_for_scope(
        &self,
        host: &str,
        thread: &str,
        root: Option<&str>,
        workspace: Option<&str>,
        repository: Option<&str>,
    ) -> &str {
        self.0["threads"][format!("{host}:{thread}")]
            .as_str()
            .or_else(|| self.0["threads"][thread].as_str())
            .or_else(|| {
                root.and_then(|root| {
                    self.0["threads"][format!("{host}:{root}")]
                        .as_str()
                        .or_else(|| self.0["threads"][root].as_str())
                })
            })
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

    pub(crate) fn canonical_slug(&self, lane: &str) -> Option<&str> {
        if matches!(lane, "unattributed" | "unassigned") {
            return None;
        }
        self.0
            .get("canonical_lanes")?
            .get(lane)?
            .as_str()
            .filter(|slug| valid_lane_slug(slug) && *slug != "unassigned")
    }

    pub(crate) fn daily_spend_revision(&self) -> String {
        let canonical: BTreeMap<_, _> = self.0["canonical_lanes"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(label, _)| Some((label.as_str(), self.canonical_slug(label)?)))
            .collect();
        if canonical.is_empty() {
            return "unconfigured".into();
        }

        let mut attribution = BTreeMap::from([("canonical_lanes", canonical)]);
        for section in ["threads", "projects", "repos"] {
            let entries = self.0[section]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.as_str(), value.as_str()?)))
                .collect();
            attribution.insert(section, entries);
        }
        // Sort keys and normalize missing sections to empty maps before hashing.
        // Keep aliases without a canonical target: they can shadow other matches.
        sha256_hex(&serde_json::to_vec(&attribution).expect("string maps serialize"))
    }

    pub(crate) fn explicit_chief(&self) -> Option<String> {
        valid_id(&self.0["chief_pm"]["thread"])
            .or_else(|| {
                std::env::var("SEMON_CHIEF_PM_THREAD")
                    .ok()
                    .filter(|id| valid_token(id))
            })
            .or_else(|| valid_id(&self.0["peer_chief_thread"]))
    }

    pub(crate) fn chief(&self, threads: &Threads) -> Option<String> {
        self.explicit_chief()
            .or_else(|| self.inferred_chief(threads))
    }

    fn inferred_chief(&self, threads: &Threads) -> Option<String> {
        threads
            .0
            .iter()
            .find_map(|(host, entries)| {
                entries
                    .iter()
                    .find(|(id, entry)| !entry.subagent && self.lane(host, id, threads) == "coase")
                    .map(|(id, _)| id.clone())
            })
            .or_else(|| {
                self.configured_chiefs().find_map(|id| {
                    let known = id
                        .split_once(':')
                        .filter(|(host, _)| threads.0.contains_key(*host));
                    let thread = known.map_or(id, |(_, thread)| thread);
                    let subagent = match known {
                        Some((host, _)) => threads.is_subagent(host, thread),
                        None => threads
                            .0
                            .keys()
                            .any(|host| threads.is_subagent(host, thread)),
                    };
                    (!subagent).then(|| thread.to_owned())
                })
            })
    }

    pub(crate) fn configured_chiefs(&self) -> impl Iterator<Item = &str> {
        self.0["threads"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, lane)| (lane == "coase").then_some(id.as_str()))
    }
}

pub(crate) fn valid_lane_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn valid_id(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|id| valid_token(id))
        .map(str::to_owned)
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
    pub(crate) fn from_snapshots(snapshots: &Snapshots) -> Self {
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

pub(crate) fn messages(snapshots: &Snapshots) -> Vec<(&str, &WbMessage)> {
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
) -> Request {
    Request {
        query: include_str!("analytics_communication.sql").to_owned(),
        params: vec![
            json!(since),
            json!(pivot),
            json!(now),
            json!(u8::from(tasks)),
            json!(chief),
            Value::Null,
            json!(0),
            Value::Null,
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
    pub requested: Option<i64>,
}

pub(crate) fn evidence(result: &QueryResult) -> Result<Vec<Evidence<'_>>, Value> {
    let invalid = || unavailable("t3_evidence");
    let mut rows = Vec::new();
    let mut thread_ids = BTreeMap::new();
    for row in &result.rows {
        let [kind, host, thread, columns @ ..] = row.as_slice() else {
            return Err(invalid());
        };
        let (kind, host, thread) = (
            kind.as_str().ok_or_else(invalid)?,
            host.as_str().ok_or_else(invalid)?,
            thread.as_array().ok_or_else(invalid)?,
        );
        let columns: Vec<_> = columns
            .iter()
            .map(|column| {
                if column.is_null() {
                    Some(&[][..])
                } else {
                    column
                        .as_array()
                        .filter(|values| values.len() == thread.len())
                        .map(Vec::as_slice)
                }
            })
            .collect::<Option<_>>()
            .ok_or_else(invalid)?;
        let [
            item,
            text,
            extra,
            flag,
            first,
            second,
            count,
            requested,
            refs,
        ] = columns.as_slice()
        else {
            return Err(invalid());
        };
        for (index, id) in thread.iter().enumerate() {
            let reference = refs.get(index).and_then(Value::as_u64);
            let id = id.as_str();
            if let (Some(reference), Some(id)) = (reference, id) {
                thread_ids.insert((host, reference), id);
            }
            rows.push((
                Evidence {
                    kind,
                    host,
                    thread: id.unwrap_or_default(),
                    item: item.get(index).and_then(Value::as_str),
                    text: text.get(index).and_then(Value::as_str),
                    extra: extra.get(index).and_then(Value::as_str),
                    flag: flag.get(index).and_then(Value::as_bool),
                    first: first.get(index).and_then(Value::as_i64),
                    second: second.get(index).and_then(Value::as_i64),
                    count: count.get(index).and_then(Value::as_u64),
                    requested: requested.get(index).and_then(Value::as_i64),
                },
                id,
                reference,
            ));
        }
    }
    rows.into_iter()
        .map(|(mut row, id, reference)| {
            row.thread = id
                .or_else(|| thread_ids.get(&(row.host, reference?)).copied())
                .ok_or_else(invalid)?;
            Ok(row)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_peer_registry_leaves_spend_lane_unattributed() {
        let temp = tempfile::tempdir().unwrap();
        let peers_file = temp.path().join("missing-peers.md");
        let lanes = LaneMap::load(None, Some(&peers_file)).unwrap();

        assert_eq!(
            lanes.lane_for_scope("host-a", "thread-a", None, None, None),
            "unattributed"
        );
        assert_eq!(lanes.daily_spend_revision(), "unconfigured");
    }

    #[test]
    fn daily_spend_revision_tracks_only_attribution_config() {
        let config = json!({
            "canonical_lanes": {"Sample": "sample"},
            "threads": {"z": "Other", "a": "Sample"},
            "projects": {"host:/work": "Sample"},
            "repos": {"org/repo": "Sample"}
        });
        let revision = LaneMap(config.clone()).daily_spend_revision();
        let equivalent = LaneMap(json!({
            "chief_pm": {"thread": "chief"},
            "repos": {"org/repo": "Sample"},
            "projects": {"host:/work": "Sample"},
            "threads": {"a": "Sample", "z": "Other"},
            "canonical_lanes": {"Invalid slug": "INVALID", "Sample": "sample"}
        }));
        assert_eq!(equivalent.daily_spend_revision(), revision);

        for (section, key, value) in [
            ("canonical_lanes", "Sample", "new-slug"),
            ("threads", "z", "Sample"),
            ("projects", "host:/work", "Other"),
            ("repos", "org/repo", "Other"),
        ] {
            let mut changed = config.clone();
            changed[section][key] = json!(value);
            assert_ne!(
                LaneMap(changed).daily_spend_revision(),
                revision,
                "{section}"
            );
        }
    }

    #[test]
    fn explicit_lane_map_takes_precedence_over_peer_registry() {
        let temp = tempfile::tempdir().unwrap();
        let lane_map = temp.path().join("lane-map.json");
        let peers_file = temp.path().join("peers.md");
        fs::write(
            &lane_map,
            br#"{"repos":{"example-org/telemetry":"explicit"}}"#,
        )
        .unwrap();
        fs::write(
            &peers_file,
            "| Fixture lane | host-a | env | thread | active | /work/telemetry | example-org/telemetry |\n",
        )
        .unwrap();

        let lanes = LaneMap::load(Some(&lane_map), Some(&peers_file)).unwrap();
        assert_eq!(lanes.0["repos"]["example-org/telemetry"], "explicit");
    }

    #[test]
    fn delegated_threads_inherit_an_explicit_root_lane() {
        let lanes = LaneMap(json!({"threads": {"host:root": "sample", "host:special": "other"}}));
        assert_eq!(
            lanes.lane_for_scope("host", "child", Some("root"), None, None),
            "sample"
        );
        assert_eq!(
            lanes.lane_for_scope("host", "special", Some("root"), None, None),
            "other"
        );
        assert_eq!(
            lanes.lane_for_scope("other-host", "child", Some("root"), None, None),
            "unattributed"
        );
    }

    #[test]
    fn inferred_chief_ignores_subagents_in_metadata_and_configured_threads() {
        let mut threads = Threads::default();
        let entries = threads.0.entry("host".into()).or_default();
        for (id, subagent) in [("a-child", true), ("z-chief", false)] {
            entries.insert(
                id.into(),
                Thread {
                    family: "z-chief".into(),
                    workspace: None,
                    repository: Some("office".into()),
                    subagent,
                },
            );
        }
        let lanes = LaneMap(json!({"repos": {"office": "coase"}}));
        assert_eq!(lanes.inferred_chief(&threads).as_deref(), Some("z-chief"));

        let lanes = LaneMap(json!({"threads": {"host:a-child": "coase"}}));
        assert_eq!(lanes.inferred_chief(&threads), None);
    }

    #[test]
    fn local_shard_cache_hits_and_invalidates_on_mtime_and_size() {
        // An uncompressed zstd block containing the same sidecar JSON as the writer.
        let json = br#"{"wb_messages":[],"eta_extracts":[],"prompt_triage":[]}"#;
        let frame = |padding: usize| {
            let len = (json.len() + padding) as u8;
            let mut bytes = vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, len];
            bytes.extend_from_slice(&((u32::from(len) << 3) | 1).to_le_bytes()[..3]);
            bytes.extend_from_slice(json);
            bytes.extend(std::iter::repeat_n(b' ', padding));
            bytes
        };
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("t3-telemetry");
        fs::create_dir(&dir).unwrap();
        let shard = dir.join("dt=1970-01-01.json.zst");
        fs::write(&shard, frame(0)).unwrap();
        let cache = SnapshotCache::default();
        let load = || cache.load_local(temp.path(), 0, DAY_MS).unwrap().unwrap();

        let first = load();
        assert!(Arc::ptr_eq(&first, &load()));
        File::open(&shard)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let next = load();
        assert!(!Arc::ptr_eq(&first, &next));
        fs::write(&shard, frame(1)).unwrap();
        File::open(&shard)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(!Arc::ptr_eq(&next, &load()));
    }

    #[test]
    fn snapshot_cache_invalidates_replaced_removed_and_symlinked_files() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("t3-telemetry.json");
        let cache = SnapshotCache::default();
        fs::write(&path, serde_json::to_vec(&Snapshot::default()).unwrap()).unwrap();
        let first = cache.load(&path, t3_sidecar::decode_hot).unwrap().unwrap();
        let hit = cache
            .load(&path, |_| panic!("unchanged snapshot was decoded twice"))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&first, &hit));

        let stage = temp.path().join("stage.json");
        fs::write(&stage, b"{}").unwrap();
        fs::rename(&stage, &path).unwrap();
        assert!(cache.load(&path, t3_sidecar::decode_hot).is_err());
        fs::write(&path, serde_json::to_vec(&Snapshot::default()).unwrap()).unwrap();
        let next = cache.load(&path, t3_sidecar::decode_hot).unwrap().unwrap();
        assert!(!Arc::ptr_eq(&first, &next));

        fs::rename(&path, &stage).unwrap();
        symlink(&stage, &path).unwrap();
        assert!(cache.load(&path, t3_sidecar::decode_hot).is_err());
        fs::remove_file(&path).unwrap();
        assert!(cache.load(&path, t3_sidecar::decode_hot).unwrap().is_none());
    }
}
