//! Curated, body-free reports shared by the CLI and receiver.
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use semon_asi::{
    Manifest,
    query::{self, QueryResult, Request},
};
use semon_sessions::ViewerAnalytics;
use serde_json::{Value, json};

use crate::{
    ANALYTICS_NAMESPACE_FILE, AnalyticsReport, AnalyticsSettings, ReportAdmission,
    admit_report_store,
    analytics_t3_snapshots::{SnapshotCache, Snapshots},
};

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileStamp {
    pub(crate) len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64),
}

impl FileStamp {
    pub(crate) fn regular(metadata: &fs::Metadata) -> io::Result<Self> {
        if !metadata.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            // ctime also notices in-place edits that restore mtime.
            #[cfg(unix)]
            unix: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }
}

fn named_file(path: &Path) -> io::Result<Option<FileStamp>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => FileStamp::regular(&metadata).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn real_directory(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
struct AdmissionInputs {
    files: Vec<Option<FileStamp>>,
    received: Option<BTreeSet<OsString>>,
}

impl AdmissionInputs {
    fn read(index: &Path, root: &Path) -> io::Result<Self> {
        let ancestors: Vec<_> = root
            .ancestors()
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        for path in ancestors.into_iter().rev() {
            real_directory(path)?;
        }
        let analytics = root.join("analytics");
        real_directory(&analytics)?;
        let state = index.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut files = vec![
            named_file(&analytics.join("manifest.json"))?,
            named_file(&state.join(ANALYTICS_NAMESPACE_FILE))?,
            named_file(&root.join("analytics.lock"))?,
        ];
        let received = root.join("received-indexes");
        match real_directory(&received) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    files,
                    received: None,
                });
            }
            Err(error) => return Err(error),
        }
        let entries = fs::read_dir(&received)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<BTreeSet<_>>>()?;
        for name in &entries {
            if name.to_str().is_some_and(semon_sessions::machine_id::valid) {
                let dir = received.join(name);
                real_directory(&dir)?;
                files.push(named_file(&dir.join(ANALYTICS_NAMESPACE_FILE))?);
            }
        }
        Ok(Self {
            files,
            received: Some(entries),
        })
    }
}

// Shared admission validates published files, including private provenance and
// the live map. Recheck these paths even when the custody files are unchanged.
struct PublishedInputs(Vec<(PathBuf, Option<FileStamp>)>);

impl PublishedInputs {
    fn read(root: &Path, manifest: &Manifest) -> Option<Self> {
        let analytics = root.join("analytics");
        // Stamp the partition manifests before using their file lists.
        let mut inputs = Self::stamp(
            &analytics,
            manifest
                .partitions
                .values()
                .map(|reference| analytics.join(&reference.manifest_path))
                .collect(),
        )?;
        let partitions = semon_asi::store::read_partitions(root, manifest).ok()?;
        inputs.extend(Self::stamp(
            &analytics,
            manifest
                .global_files
                .iter()
                .chain(partitions.values().flat_map(|partition| &partition.files))
                .map(|file| analytics.join(&file.path))
                .chain(
                    manifest
                        .partitions
                        .values()
                        .map(|reference| analytics.join(&reference.live_map)),
                )
                .collect(),
        )?);
        Some(Self(inputs))
    }

    fn stamp(
        analytics: &Path,
        files: BTreeSet<PathBuf>,
    ) -> Option<Vec<(PathBuf, Option<FileStamp>)>> {
        let dirs: BTreeSet<_> = files
            .iter()
            .flat_map(|path| {
                path.ancestors()
                    .skip(1)
                    .take_while(|parent| *parent != analytics)
            })
            .collect();
        // Sort parents before children, so a symlinked directory is always
        // refused before considering any file beneath it.
        let mut inputs = Vec::with_capacity(files.len() + dirs.len());
        for dir in dirs {
            real_directory(dir).ok()?;
            inputs.push((dir.to_owned(), None));
        }
        for path in files {
            let stamp = named_file(&path).ok()??;
            inputs.push((path, Some(stamp)));
        }
        Some(inputs)
    }

    fn unchanged(&self) -> bool {
        self.0.iter().all(|(path, stamp)| match stamp {
            Some(_) => named_file(path).is_ok_and(|actual| actual == *stamp),
            None => real_directory(path).is_ok(),
        })
    }
}

struct AdmittedManifest {
    inputs: AdmissionInputs,
    published: PublishedInputs,
    manifest: Arc<Manifest>,
}

#[derive(Default)]
struct ManifestCache(Mutex<Option<AdmittedManifest>>);

impl ManifestCache {
    fn load(&self, index: &Path, root: &Path) -> Result<Arc<Manifest>, Value> {
        let error = || unavailable("store");
        let mut cache = self.0.lock().map_err(|_| error())?;
        let inputs = AdmissionInputs::read(index, root);
        if let Ok(inputs) = &inputs
            && let Some(cached) = &*cache
            && &cached.inputs == inputs
            && cached.published.unchanged()
        {
            return Ok(Arc::clone(&cached.manifest));
        }
        *cache = None;
        let maybe_published = inputs.as_ref().ok().and_then(|inputs| {
            if inputs.received.is_none() {
                return Some((None, PublishedInputs(Vec::new())));
            }
            let (snapshot, _) = semon_asi::store::read_manifest_with_mtime(root).ok()??;
            let published = PublishedInputs::read(root, &snapshot)?;
            Some((Some(snapshot), published))
        });
        let (manifest, _) = admit_report_store(index, root, ReportAdmission::Data)
            .map_err(|_| error())?
            .ok_or_else(error)?;
        let inputs = inputs.map_err(|_| error())?;
        let manifest = Arc::new(manifest);
        if let Some((before, published)) = maybe_published
            && before
                .as_ref()
                .is_none_or(|before| before == manifest.as_ref())
            && AdmissionInputs::read(index, root).is_ok_and(|after| after == inputs)
            && published.unchanged()
        {
            *cache = Some(AdmittedManifest {
                inputs,
                published,
                manifest: Arc::clone(&manifest),
            });
        }
        Ok(manifest)
    }
}

#[derive(PartialEq)]
struct SpendInputs {
    // A change to any active T3 slice advances the generation so lanes_today
    // is recomputed against the same snapshot as the priced usage.
    generation: u64,
    hosts: Value,
    lanes: Value,
    quota: Option<Value>,
}

struct CachedSpend {
    inputs: SpendInputs,
    evaluated_ms: i64,
    next_boundary_ms: i64,
    result: QueryResult,
}

impl CachedSpend {
    fn get(&self, inputs: &SpendInputs, now: i64) -> Option<QueryResult> {
        if &self.inputs != inputs || !(self.evaluated_ms..self.next_boundary_ms).contains(&now) {
            return None;
        }
        let mut result = self.result.clone();
        refresh_spend_clock(&mut result, now)?;
        Some(result)
    }
}

pub(crate) struct Reports {
    executable: PathBuf,
    #[cfg(unix)]
    workers: Option<query::WorkerPool>,
    index_path: PathBuf,
    store_root: PathBuf,
    machines: Option<PathBuf>,
    lane_map: Option<PathBuf>,
    pilot_events: crate::analytics_pilot_attempts::PilotEvents,
    triage_dir: Option<PathBuf>,
    manifest_cache: ManifestCache,
    spend_cache: Mutex<Option<CachedSpend>>,
    snapshots_cache: SnapshotCache,
    pub(crate) task_cache: crate::analytics_tasks::TaskCache,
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
            #[cfg(unix)]
            workers: None,
            index_path,
            store_root,
            machines,
            lane_map: settings.lane_map.or_else(|| env_path("SEMON_LANE_MAP")),
            pilot_events: crate::analytics_pilot_attempts::PilotEvents::new(
                crate::analytics_pilot_attempts::source_path(settings.pilot_events),
            ),
            triage_dir: settings
                .triage_dir
                .or_else(|| env_path("SEMON_PROMPT_TRIAGE_DIR")),
            manifest_cache: ManifestCache::default(),
            spend_cache: Mutex::default(),
            snapshots_cache: SnapshotCache::default(),
            task_cache: crate::analytics_tasks::TaskCache::default(),
        })
    }

    #[cfg(unix)]
    pub(crate) fn with_warm_workers(mut self) -> Self {
        self.workers = Some(query::WorkerPool::default());
        self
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

    pub(crate) fn manifest(&self) -> Result<Arc<Manifest>, Value> {
        self.manifest_cache.load(&self.index_path, &self.store_root)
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
        let cold = || query::run(&self.executable, &self.store_root, request);
        #[cfg(unix)]
        let result = self.workers.as_ref().map_or_else(cold, |workers| {
            workers.run(&self.executable, &self.store_root, request)
        });
        #[cfg(not(unix))]
        let result = cold();
        let result = result.map_err(|failure| unavailable(&failure.error.code))?;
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
    ) -> Result<Snapshots, Value> {
        crate::analytics_t3_snapshots::load_window(
            &self.snapshots_cache,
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

    pub(crate) fn pilot_events(&self) -> &crate::analytics_pilot_attempts::PilotEvents {
        &self.pilot_events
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
        let now = now.as_millis() as i64;
        let inputs = SpendInputs {
            generation: manifest.generation,
            hosts,
            lanes,
            quota,
        };
        if spend
            && let Ok(cache) = self.spend_cache.lock()
            && let Some(result) = cache.as_ref().and_then(|cache| cache.get(&inputs, now))
        {
            return render_report(result, true, inputs.quota).ok_or_else(|| unavailable("report"));
        }
        let request = report_request(
            now,
            spend,
            &inputs.hosts,
            &inputs.lanes,
            inputs.quota.as_ref(),
            &manifest,
        );
        let result = self.query(&manifest, &request)?;
        let report = render_report(result.clone(), spend, inputs.quota.clone())
            .ok_or_else(|| unavailable("report"))?;
        if let Some(next_boundary_ms) = spend_watermark(&result).filter(|&next| next > now)
            && let Ok(mut cache) = self.spend_cache.lock()
        {
            *cache = Some(CachedSpend {
                inputs,
                evaluated_ms: now,
                next_boundary_ms,
                result,
            });
        }
        Ok(report)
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
        crate::analytics_pilot_attempts::report(&self.pilot_events, params, |start_ms| {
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
    manifest: &Manifest,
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
    let mut sql = if spend { SPEND_SQL } else { COMPLETENESS_SQL }.to_owned();
    let current = !manifest.rollup_days.is_empty()
        && manifest.rollups_current()
        && manifest.task_usage_current();
    let (activity, pricing, lane_sql) = if current {
        (
            include_str!("analytics_report_activity.sql"),
            include_str!("analytics_report_pricing.sql"),
            include_str!("analytics_spend_lanes.sql"),
        )
    } else {
        (
            include_str!("analytics_report_activity_raw.sql"),
            include_str!("analytics_report_pricing_raw.sql"),
            include_str!("analytics_spend_lanes_raw.sql"),
        )
    };
    sql = sql
        .replace("/* report activity */", activity)
        .replace("/* report pricing */", pricing)
        .replace("/* spend lanes */", lane_sql);
    if spend {
        let columns = if current { "lane_key" } else { "id, is_turn" };
        sql = sql.replace("/* lane key columns */", columns);
    }
    sql = sql.replace(
        "/* report watermark */",
        if current && spend { include_str!("analytics_spend_watermark.sql") } else { "" },
    ).replace(
        "/* watermark result */",
        if current && spend {
            "UNION ALL SELECT 'watermark', CAST(next_boundary_ms AS VARCHAR) FROM spend_watermark"
        } else {
            ""
        },
    );
    if current && spend {
        sql = sql.replace(
            "/* pricing upper bound */",
            "epoch_ms(CAST(CAST($8 AS VARCHAR) AS TIMESTAMP)) + 86399999",
        );
        sql = sql.replace(
            "/* exact rows */",
            "WHERE ts <= epoch_ms(CAST($1 AS BIGINT))",
        );
        sql = sql.replace(
            "/* pricing lane key */",
            include_str!("analytics_spend_lane_key.sql"),
        );
        let mut exact: BTreeSet<String> = [
            today,
            today - DAY_MS,
            today - 2 * DAY_MS,
            now_ms - 7 * DAY_MS,
            now_ms - 30 * DAY_MS,
        ]
        .into_iter()
        .map(dt)
        .collect();
        // The oldest hourly bucket can start two UTC dates ago. The quota
        // cutoffs only need extra dates when the last observed turn is older.
        let today_dt = dt(today);
        let has_turn_today = manifest
            .rollup_days
            .get(&today_dt)
            .and_then(|day| day.latest_turn_ms)
            .is_some_and(|last_turn| last_turn <= now_ms);
        if !has_turn_today
            && let Some(last_turn) = manifest
                .rollup_days
                .range(..today_dt)
                .rev()
                .find_map(|(_, day)| day.latest_turn_ms)
        {
            exact.extend([dt(last_turn - 5 * 3_600_000), dt(last_turn - 7 * DAY_MS)]);
        }
        let from = dt(window_start);
        let to = dt(now_ms);
        for (date, day) in manifest.rollup_days.range(from.clone()..=to.clone()) {
            if !manifest.rollup_pricing_safe(date, day) {
                exact.insert(date.clone());
            }
        }
        let exact: Vec<_> = exact.range(from..=to).collect();
        params.push(json!(json!(exact).to_string()));
        sql = sql
            .replace(
                "/* exact pricing dates */",
                "json_extract_string(CAST($9 AS VARCHAR), '$[*]')",
            )
            .replace(
                "/* daily usage */",
                "UNION ALL SELECT dt, CAST(dt AS TIMESTAMP), is_turn, NULL, NULL, exact_usd,
                coalesce(exact_usd, proxy_usd, turn_usd), tokens, row_count, NULL
             FROM v_usage_daily_cost
             WHERE dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
               AND dt NOT IN (SELECT unnest(json_extract_string(CAST($9 AS VARCHAR), '$[*]')))",
            );
    }
    if current && !spend {
        sql = sql.replace("/* pricing upper bound */", "$1");
        sql = sql.replace(
            "/* exact pricing dates */",
            "list_value(CAST($3 AS VARCHAR), CAST($4 AS VARCHAR))",
        );
    }
    Request {
        query: sql
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n"),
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

fn spend_watermark(result: &QueryResult) -> Option<i64> {
    result.rows.iter().find_map(|row| match row.as_slice() {
        [section, value] if section == "watermark" => value.as_str()?.parse().ok(),
        _ => None,
    })
}

fn refresh_spend_clock(result: &mut QueryResult, now: i64) -> Option<()> {
    const DAY_MS: i64 = 86_400_000;
    let generated = chrono::DateTime::from_timestamp_millis(now)?
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for row in &mut result.rows {
        let [section, payload] = row.as_mut_slice() else {
            return None;
        };
        match section.as_str()? {
            "freshness" => {
                let mut freshness: Value = serde_json::from_str(payload.as_str()?).ok()?;
                let elapsed = now.rem_euclid(DAY_MS);
                freshness["generated_at_utc"] = json!(generated);
                freshness["elapsed_day_fraction"] =
                    json!((elapsed >= 600_000).then_some(elapsed as f64 / DAY_MS as f64));
                *payload = json!(freshness.to_string());
            }
            "source_freshness" => {
                let mut source: Value = serde_json::from_str(payload.as_str()?).ok()?;
                if let Some(last_ingest) = source["last_ingest_utc"].as_str() {
                    let last_ingest = chrono::DateTime::parse_from_rfc3339(last_ingest)
                        .ok()?
                        .timestamp_millis();
                    let minutes = ((now - last_ingest) as f64 / 60_000.0).max(0.0);
                    source["lag_minutes"] = json!((minutes * 100.0).round() / 100.0);
                    *payload = json!(source.to_string());
                }
            }
            _ => {}
        }
    }
    Some(())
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
            "watermark" => (),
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
            &Manifest::empty(),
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
