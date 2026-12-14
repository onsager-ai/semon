//! Curated, body-free reports shared by the CLI and receiver.
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    env,
    ffi::OsString,
    fmt::Write as _,
    fs::{self, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Write as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use semon_asi::{
    Manifest,
    query::{self, QueryResult, Request},
    store::MaterializeWatermark,
};
use semon_sessions::{SqliteAnalyticsInput, ViewerAnalytics, ViewerSpend};
use serde_json::{Value, json};

use crate::{
    ANALYTICS_NAMESPACE_FILE, AnalyticsSettings, ReportAdmission, admit_report_store,
    analytics_context_alerts::{self as context_alerts, Params as ContextParams},
    analytics_magpie, analytics_spend,
    analytics_spend_snapshots::{Canonical, Envelope, PublishedSpend},
    analytics_spend_window::{DAY_MS, HOUR_MS, Window, timestamp},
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
// Stopgap until published analytics snapshots land. Cold spend queries need
// headroom on CPU-throttled receivers within the existing CPU quota.
const SPEND_TIMEOUT_MS: u64 = 20_000;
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
    fn load(
        &self,
        index: &Path,
        root: &Path,
        stale: Option<&Arc<Manifest>>,
    ) -> Result<Arc<Manifest>, Value> {
        let error = || unavailable("store");
        let mut cache = self.0.lock().map_err(|_| error())?;
        let inputs = AdmissionInputs::read(index, root);
        if let Ok(inputs) = &inputs
            && let Some(cached) = &*cache
            && !stale.is_some_and(|stale| Arc::ptr_eq(stale, &cached.manifest))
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

fn hash_global_files(
    manifest: &Manifest,
    hash: &mut DefaultHasher,
    include: impl Fn(&str) -> bool,
) {
    let mut files: Vec<_> = manifest
        .global_files
        .iter()
        .filter(|file| include(&file.table))
        .map(|file| (&file.table, &file.path, file.generation))
        .collect();
    files.sort_unstable();
    files.hash(hash);
}

fn price_fingerprint(manifest: &Manifest) -> u64 {
    let mut hash = DefaultHasher::new();
    manifest.active_price_version.hash(&mut hash);
    hash_global_files(manifest, &mut hash, |table| {
        matches!(table, "dim_price" | "dim_price_override")
    });
    hash.finish()
}

fn spend_fingerprint(manifest: &Manifest) -> u64 {
    let mut hash = DefaultHasher::new();
    hash_global_files(manifest, &mut hash, |table| {
        matches!(
            table,
            "dim_t3_source"
                | "dim_t3_thread"
                | "fact_t3_run"
                | "dim_machine"
                | "agg_task_usage"
                | "agg_usage_daily"
                | "agg_activity_daily"
                | "agg_session_activity"
        )
    });
    manifest.partitions.len().hash(&mut hash);
    for (date, partition) in &manifest.partitions {
        (date, partition.partition_version).hash(&mut hash);
    }
    has_usage_rollups(manifest).hash(&mut hash);
    manifest.rollup_days.len().hash(&mut hash);
    for (date, day) in &manifest.rollup_days {
        (
            date,
            day.latest_turn_ms,
            manifest.rollup_pricing_safe(date, day),
        )
            .hash(&mut hash);
    }
    hash.finish()
}

#[derive(Clone, PartialEq)]
struct SpendInputs {
    price_fingerprint: u64,
    spend_fingerprint: u64,
    hosts: Value,
    quota: Option<Value>,
}

impl SpendInputs {
    fn same_config(&self, other: &Self) -> bool {
        self.price_fingerprint == other.price_fingerprint
            && self.hosts == other.hosts
            && self.quota == other.quota
    }
}

struct CachedSpend {
    inputs: SpendInputs,
    started: Instant,
    evaluated_ms: i64,
    expiry_ms: i64,
    boundary_ms: i64,
    result: SpendResult,
    rendered: Mutex<Option<(Arc<analytics_magpie::Billing>, Value)>>,
}

impl CachedSpend {
    fn valid(&self, inputs: &SpendInputs, now: i64) -> bool {
        &self.inputs == inputs && (self.evaluated_ms..self.expiry_ms).contains(&now)
    }

    fn stale_response(&self) -> SpendResponse {
        let rendered = self.rendered.lock().map_err(|_| unavailable("report"))?;
        let (_, report) = rendered.as_ref().ok_or_else(|| unavailable("report"))?;
        Ok(report.clone())
    }

    fn render(
        &self,
        window: &Window,
        billing: Arc<analytics_magpie::Billing>,
        overlay: analytics_magpie::Overlay,
    ) -> Result<Value, Value> {
        let mut rendered = self.rendered.lock().map_err(|_| unavailable("report"))?;
        if rendered
            .as_ref()
            .is_none_or(|(cached, _)| !Arc::ptr_eq(cached, &billing))
        {
            let mut report = render_spend(
                &self.result,
                window,
                self.evaluated_ms,
                self.inputs.quota.clone(),
                &billing,
            )
            .ok_or_else(|| unavailable("report"))?;
            let generated_at = timestamp(Reports::clock()?).ok_or_else(|| unavailable("clock"))?;
            report["generated_at"] = json!(generated_at);
            *rendered = Some((billing, report));
        }
        let (_, report) = rendered.as_mut().expect("rendered spend");
        overlay.apply(report);
        Ok(report.clone())
    }
}

const SPEND_REUSE_MS: i64 = 60_000;
const SPEND_STALE_MAX_MS: i64 = 120_000;

fn next_utc_hour(now: i64) -> i64 {
    (now.div_euclid(HOUR_MS) + 1) * HOUR_MS
}

fn spend_calendar_boundary(window: &Window, now: i64) -> i64 {
    window.watermark(now).min(next_utc_hour(now))
}

fn spend_quota_boundary(inputs: &SpendInputs, now: i64) -> Option<i64> {
    let observed = inputs.quota.as_ref()?["fetched_at_utc"].as_str()?;
    let stale_at = chrono::DateTime::parse_from_rfc3339(observed)
        .ok()?
        .timestamp_millis()
        + HOUR_MS
        + 1;
    (stale_at > now).then_some(stale_at)
}

type SpendResponse = Result<Value, ReportError>;

struct SpendFlight {
    window: Window,
    inputs: SpendInputs,
    boundary_ms: i64,
    response: Mutex<Option<Arc<SpendResponse>>>,
    ready: Condvar,
    waiters: AtomicUsize,
}

#[derive(Clone, Copy)]
struct SpendLookup<'a> {
    window: &'a Window,
    inputs: &'a SpendInputs,
    now: i64,
    default: bool,
}

impl SpendLookup<'_> {
    fn boundary_ms(&self) -> i64 {
        spend_calendar_boundary(self.window, self.now)
            .min(spend_quota_boundary(self.inputs, self.now).unwrap_or(i64::MAX))
    }

    fn matches_flight(&self, flight: &SpendFlight, boundary_ms: i64) -> bool {
        self.window == &flight.window
            && self.inputs == &flight.inputs
            && boundary_ms == flight.boundary_ms
    }
}

struct SpendTiming {
    started: Instant,
    admit_ms: u128,
    phases: Vec<(&'static str, u128)>,
    magpie_source: Option<&'static str>,
    mode: &'static str,
}

impl SpendTiming {
    fn new(started: Instant, admit_ms: u128) -> Self {
        Self {
            started,
            admit_ms,
            phases: Vec::new(),
            magpie_source: None,
            mode: "fg",
        }
    }

    fn measure<T>(&mut self, phase: &'static str, run: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let result = run();
        self.phases.push((phase, started.elapsed().as_millis()));
        result
    }

    fn log(&self, response: &SpendResponse, coalesced_waiters: usize) {
        let mut phases = String::new();
        for (phase, ms) in &self.phases {
            let _ = write!(phases, " {phase}={ms}");
        }
        if let Some(source) = self.magpie_source {
            let _ = write!(phases, " magpie_source={source}");
        }
        // Spend errors expose fixed codes and details. Messages may include
        // query diagnostics, so leave them out of the timing line.
        let (outcome, detail) = match response {
            Ok(_) => ("ok", "-"),
            Err(ReportError::SnapshotDrift) => ("capability_unavailable", "snapshot"),
            Err(ReportError::Unavailable(value)) => (
                value["error"]["code"].as_str().unwrap_or("error"),
                value["error"]["detail"].as_str().unwrap_or("-"),
            ),
        };
        let total_ms = self.started.elapsed().as_millis();
        let _ = writeln!(
            io::stderr().lock(),
            "semon receive: spend_timing admit_ms={}{phases} total_ms={total_ms} coalesced_waiters={coalesced_waiters} outcome={outcome} detail={detail} mode={}",
            self.admit_ms,
            self.mode
        );
    }
}

#[derive(Clone)]
struct RouteKey {
    date: String,
    price_fingerprint: u64,
    spend_fingerprint: u64,
    hosts: Value,
}

impl RouteKey {
    fn matches(&self, date: &str, inputs: &SpendInputs) -> bool {
        self.date == date
            && self.price_fingerprint == inputs.price_fingerprint
            && self.spend_fingerprint == inputs.spend_fingerprint
            && self.hosts == inputs.hosts
    }
}

struct RouteFlight {
    key: RouteKey,
    boundary_ms: i64,
    entry: OnceLock<Result<Arc<analytics_spend::RoutePayload>, ReportError>>,
}

struct CachedRoutes {
    key: RouteKey,
    evaluated_ms: i64,
    expiry_ms: i64,
    payload: Arc<analytics_spend::RoutePayload>,
}

#[derive(Default)]
struct SpendCache {
    default: Option<(Window, Arc<CachedSpend>)>,
    windows: VecDeque<(Window, Arc<CachedSpend>)>,
    flights: Vec<Arc<SpendFlight>>,
    routes: Option<CachedRoutes>,
    route_flights: Vec<Arc<RouteFlight>>,
    bg_refresh_in_flight: bool,
}

enum SpendHit {
    Fresh(Arc<CachedSpend>),
    Stale(Arc<CachedSpend>, Option<SpendRefresh>),
}

struct SpendRefresh(Arc<Mutex<SpendCache>>);

impl SpendRefresh {
    fn spawn(
        self,
        refresh: impl FnOnce() + Send + 'static,
    ) -> io::Result<std::thread::JoinHandle<()>> {
        // The closure owns the reservation even when spawning fails.
        std::thread::Builder::new()
            .name("semon-spend-swr".into())
            .spawn(move || {
                let _refresh = self;
                refresh();
            })
    }
}

impl Drop for SpendRefresh {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bg_refresh_in_flight = false;
    }
}

struct SpendLeader<'a> {
    cache: &'a Mutex<SpendCache>,
    flight: Arc<SpendFlight>,
    timing: SpendTiming,
    response: Option<Arc<SpendResponse>>,
}

impl Drop for SpendLeader<'_> {
    fn drop(&mut self) {
        let response = self
            .response
            .take()
            .unwrap_or_else(|| Arc::new(Err(unavailable("report").into())));
        let waiters = {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            let mut ready = self
                .flight
                .response
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *ready = Some(Arc::clone(&response));
            cache
                .flights
                .retain(|running| !Arc::ptr_eq(running, &self.flight));
            // A caller can only register as a waiter while the cache lock is held.
            self.flight.waiters.load(Ordering::Relaxed)
        };
        self.flight.ready.notify_all();
        self.timing.log(&response, waiters);
    }
}

struct RemoveRouteFlight<'a> {
    cache: &'a Mutex<SpendCache>,
    flight: &'a Arc<RouteFlight>,
}

impl Drop for RemoveRouteFlight<'_> {
    fn drop(&mut self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache
                .route_flights
                .retain(|running| !Arc::ptr_eq(running, self.flight));
        }
    }
}

impl SpendCache {
    fn load_routes(
        cache: &Mutex<Self>,
        inputs: &SpendInputs,
        now: i64,
        clock: impl FnOnce() -> Result<i64, Value>,
        query: impl FnOnce() -> Result<analytics_spend::RoutePayload, ReportError>,
    ) -> Result<Arc<analytics_spend::RoutePayload>, ReportError> {
        let lock_error = || unavailable("report_cache");
        let date = date_key(now);
        let boundary_ms = next_utc_hour(now);
        let flight = {
            let mut cache = cache.lock().map_err(|_| lock_error())?;
            if let Some(entry) = cache.routes.as_ref().filter(|entry| {
                entry.key.matches(&date, inputs)
                    && (entry.evaluated_ms..entry.expiry_ms).contains(&now)
            }) {
                return Ok(Arc::clone(&entry.payload));
            }
            if let Some(flight) = cache.route_flights.iter().find(|flight| {
                flight.key.matches(&date, inputs) && flight.boundary_ms == boundary_ms
            }) {
                Arc::clone(flight)
            } else {
                let flight = Arc::new(RouteFlight {
                    key: RouteKey {
                        date,
                        price_fingerprint: inputs.price_fingerprint,
                        spend_fingerprint: inputs.spend_fingerprint,
                        hosts: inputs.hosts.clone(),
                    },
                    boundary_ms,
                    entry: OnceLock::new(),
                });
                cache.route_flights.push(Arc::clone(&flight));
                flight
            }
        };
        let entry = flight.entry.get_or_init(|| {
            let _remove = RemoveRouteFlight {
                cache,
                flight: &flight,
            };
            let payload = Arc::new(query()?);
            let completed_ms = clock()?;
            let expiry_ms = (completed_ms + SPEND_REUSE_MS).min(boundary_ms);
            if (now..expiry_ms).contains(&completed_ms) {
                let mut cache = cache.lock().map_err(|_| lock_error())?;
                // A waiter can retry after a panic, but only a registered flight can publish.
                if cache
                    .route_flights
                    .iter()
                    .any(|running| Arc::ptr_eq(running, &flight))
                {
                    cache.routes = Some(CachedRoutes {
                        key: flight.key.clone(),
                        evaluated_ms: now,
                        expiry_ms,
                        payload: Arc::clone(&payload),
                    });
                }
            }
            Ok(payload)
        });
        entry.clone()
    }

    fn hit(
        &mut self,
        window: &Window,
        inputs: &SpendInputs,
        now: i64,
        default: bool,
    ) -> Option<Arc<CachedSpend>> {
        if default {
            return self
                .default
                .as_ref()
                .filter(|(key, entry)| key == window && entry.valid(inputs, now))
                .map(|(_, entry)| Arc::clone(entry));
        }
        let position = self
            .windows
            .iter()
            .position(|(key, entry)| key == window && entry.valid(inputs, now))?;
        let entry = self.windows.remove(position)?;
        let hit = Arc::clone(&entry.1);
        self.windows.push_back(entry);
        Some(hit)
    }

    fn lookup(
        shared: &Arc<Mutex<Self>>,
        lookup: SpendLookup<'_>,
    ) -> Result<Option<SpendHit>, ReportError> {
        let mut cache = shared.lock().map_err(|_| unavailable("report_cache"))?;
        if let Some(hit) = cache.hit(lookup.window, lookup.inputs, lookup.now, lookup.default) {
            return Ok(Some(SpendHit::Fresh(hit)));
        }
        let boundary_ms = lookup.boundary_ms();
        let stale = cache
            .default
            .iter()
            .chain(&cache.windows)
            .filter(|(window, entry)| {
                window == lookup.window
                    && entry.boundary_ms == boundary_ms
                    && entry.inputs.spend_fingerprint != lookup.inputs.spend_fingerprint
                    && entry.inputs.same_config(lookup.inputs)
                    && (0..=SPEND_STALE_MAX_MS).contains(&(lookup.now - entry.evaluated_ms))
            })
            .max_by_key(|(_, entry)| entry.started)
            .map(|(_, entry)| Arc::clone(entry));
        let Some(stale) = stale else {
            return Ok(None);
        };
        let refresh = if cache.bg_refresh_in_flight
            || cache
                .flights
                .iter()
                .any(|flight| lookup.matches_flight(flight, boundary_ms))
        {
            None
        } else {
            cache.bg_refresh_in_flight = true;
            Some(SpendRefresh(Arc::clone(shared)))
        };
        Ok(Some(SpendHit::Stale(stale, refresh)))
    }

    fn save(&mut self, window: Window, entry: Arc<CachedSpend>, default: bool) {
        if default {
            // A foreground request can publish while an older refresh runs.
            if self
                .default
                .as_ref()
                .is_none_or(|(_, cached)| cached.started <= entry.started)
            {
                self.default = Some((window, entry));
            }
        } else {
            if self.windows.iter().any(|(old, cached)| {
                old == &window
                    && cached.inputs.same_config(&entry.inputs)
                    && cached.started > entry.started
            }) {
                return;
            }
            self.windows.retain(|(old, cached)| {
                old != &window || !cached.inputs.same_config(&entry.inputs)
            });
            self.windows.push_back((window, entry));
            if self.windows.len() > 16 {
                self.windows.pop_front();
            }
        }
    }

    fn load(
        cache: &Mutex<Self>,
        lookup: SpendLookup<'_>,
        mut timing: SpendTiming,
        clock: impl FnOnce() -> Result<i64, Value>,
        query: impl FnOnce(&mut SpendTiming) -> Result<SpendResult, ReportError>,
        render: impl FnOnce(Arc<CachedSpend>, &mut SpendTiming) -> SpendResponse,
    ) -> SpendResponse {
        let SpendLookup {
            window,
            inputs,
            now,
            default,
        } = lookup;
        let lock_error = || unavailable("report_cache");
        let boundary_ms = lookup.boundary_ms();
        let flight = {
            let mut cache = cache.lock().map_err(|_| lock_error())?;
            if let Some(hit) = cache.hit(window, inputs, now, default) {
                drop(cache);
                return render(hit, &mut timing);
            }
            if let Some(flight) = cache
                .flights
                .iter()
                .find(|flight| lookup.matches_flight(flight, boundary_ms))
            {
                let flight = Arc::clone(flight);
                flight.waiters.fetch_add(1, Ordering::Relaxed);
                drop(cache);
                let ready = flight.response.lock().map_err(|_| lock_error())?;
                let ready = flight
                    .ready
                    .wait_while(ready, |response| response.is_none())
                    .map_err(|_| lock_error())?;
                let response = Arc::clone(ready.as_ref().expect("finished spend flight"));
                drop(ready);
                return Arc::unwrap_or_clone(response);
            }
            let flight = Arc::new(SpendFlight {
                window: window.clone(),
                inputs: inputs.clone(),
                boundary_ms,
                response: Mutex::default(),
                ready: Condvar::new(),
                waiters: AtomicUsize::new(0),
            });
            cache.flights.push(Arc::clone(&flight));
            flight
        };
        let mut leader = SpendLeader {
            cache,
            flight,
            timing,
            response: None,
        };
        let response = Arc::new((|| {
            let result = query(&mut leader.timing)?;
            let completed_ms = clock()?;
            // SQL describes the evaluation time. If the query crossed a
            // calendar or quota edge, its result is already past that edge.
            let expiry_ms = (completed_ms + SPEND_REUSE_MS)
                .min(spend_calendar_boundary(window, completed_ms))
                .min(boundary_ms);
            let entry = Arc::new(CachedSpend {
                inputs: inputs.clone(),
                started: leader.timing.started,
                evaluated_ms: now,
                expiry_ms,
                boundary_ms,
                result,
                rendered: Mutex::default(),
            });
            let response = render(Arc::clone(&entry), &mut leader.timing);
            if response.is_ok() && entry.valid(inputs, completed_ms) {
                cache
                    .lock()
                    .map_err(|_| lock_error())?
                    .save(window.clone(), entry, default);
            }
            response
        })());
        leader.response = Some(Arc::clone(&response));
        drop(leader);
        Arc::unwrap_or_clone(response)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ReportError {
    SnapshotDrift,
    Unavailable(Value),
}

impl From<Value> for ReportError {
    fn from(value: Value) -> Self {
        Self::Unavailable(value)
    }
}

impl From<ReportError> for Value {
    fn from(error: ReportError) -> Self {
        match error {
            ReportError::SnapshotDrift => unavailable("snapshot"),
            ReportError::Unavailable(value) => value,
        }
    }
}

fn with_snapshot_retry<T>(
    mut load: impl FnMut(Option<&Arc<Manifest>>) -> Result<Arc<Manifest>, Value>,
    mut report: impl FnMut(&Arc<Manifest>) -> Result<T, ReportError>,
) -> Result<T, Value> {
    let manifest = load(None)?;
    match report(&manifest) {
        Err(ReportError::SnapshotDrift) => report(&load(Some(&manifest))?).map_err(Value::from),
        result => result.map_err(Value::from),
    }
}

fn validate_snapshot(manifest: &Manifest, result: QueryResult) -> Result<QueryResult, ReportError> {
    if result.truncated {
        return Err(unavailable("snapshot").into());
    }
    if result.snapshot != manifest.generation.to_string() {
        return Err(ReportError::SnapshotDrift);
    }
    Ok(result)
}

#[derive(Clone)]
pub(crate) struct Reports {
    executable: PathBuf,
    #[cfg(unix)]
    workers: Option<Arc<query::WorkerPool>>,
    index_path: PathBuf,
    store_root: PathBuf,
    machines: Option<PathBuf>,
    lane_map: Option<PathBuf>,
    peers_file: Option<PathBuf>,
    triage_dir: Option<PathBuf>,
    manifest_cache: Arc<ManifestCache>,
    spend_cache: Arc<Mutex<SpendCache>>,
    magpie_cache: Arc<analytics_magpie::Cache>,
    snapshots_cache: Arc<SnapshotCache>,
    published_spend: Option<Arc<PublishedSpend>>,
    published_context_alerts: Arc<context_alerts::Published>,
    min_query_timeout_ms: u64,
    pub(crate) task_cache: Arc<crate::analytics_tasks::TaskCache>,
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
            peers_file: env_path("SEMON_PEERS_FILE"),
            triage_dir: settings
                .triage_dir
                .or_else(|| env_path("SEMON_PROMPT_TRIAGE_DIR")),
            manifest_cache: Arc::default(),
            spend_cache: Arc::default(),
            magpie_cache: Arc::default(),
            snapshots_cache: Arc::default(),
            published_spend: None,
            published_context_alerts: Arc::default(),
            min_query_timeout_ms: 0,
            task_cache: Arc::default(),
        })
    }

    pub(crate) fn with_published_spend(mut self) -> Self {
        self.published_spend = Some(Arc::default());
        self
    }

    pub(crate) fn with_min_query_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.min_query_timeout_ms = timeout_ms;
        self
    }

    #[cfg(unix)]
    pub(crate) fn with_warm_workers(mut self, workers: usize) -> Self {
        self.workers = Some(Arc::new(query::WorkerPool::with_capacity(workers)));
        self
    }

    pub(crate) fn retire_workers(&self) {
        #[cfg(unix)]
        if let Some(workers) = &self.workers {
            workers.retire_idle();
        }
    }

    #[cfg(unix)]
    pub(crate) fn prewarm_query_worker(&self) {
        let reports = self.clone();
        let result = std::thread::Builder::new()
            .name("semon-worker-prewarm".into())
            .spawn(move || {
                if let Err(reason) = reports.prepare_query_worker() {
                    eprintln!("semon receive: query worker pre-warm failed ({reason})");
                }
            });
        if result.is_err() {
            eprintln!("semon receive: could not start query worker pre-warm thread");
        }
    }

    #[cfg(unix)]
    fn prepare_query_worker(&self) -> Result<(), String> {
        let Some(workers) = &self.workers else {
            return Ok(());
        };
        let published = admit_report_store(
            &self.index_path,
            &self.store_root,
            ReportAdmission::Metadata,
        )
        .map_err(|_| "store_unavailable")?
        .is_some();
        let store = if published {
            let manifest = self
                .manifest_cache
                .load(&self.index_path, &self.store_root, None)
                .map_err(|_| "store_unavailable")?;
            let now = Self::clock().map_err(|_| "clock_unavailable")?;
            let window =
                Window::parse(&BTreeMap::new(), now).map_err(|_| "invalid_spend_window")?;
            // Prepare the same views as spend without reading report inputs or executing its SQL.
            let inputs = SpendInputs {
                price_fingerprint: 0,
                spend_fingerprint: 0,
                hosts: Value::Null,
                quota: None,
            };
            Some((
                self.store_root.as_path(),
                vec![
                    spend_request(now, &inputs, &manifest, &window).query,
                    spend_routes_request(now, &inputs, &manifest).query,
                ],
            ))
        } else {
            None
        };
        workers
            .prewarm(&self.executable, store)
            .map_err(|failure| failure.error.code)
    }

    fn query_worker_ready(&self) -> bool {
        #[cfg(unix)]
        if let Some(workers) = &self.workers {
            return workers.is_ready();
        }
        true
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

    pub(crate) fn with_snapshot<T>(
        &self,
        mut report: impl FnMut(&Manifest) -> Result<T, ReportError>,
    ) -> Result<T, Value> {
        with_snapshot_retry(
            |stale| {
                self.manifest_cache
                    .load(&self.index_path, &self.store_root, stale)
            },
            |manifest| report(manifest),
        )
    }

    pub(crate) fn query(
        &self,
        manifest: &Manifest,
        request: &Request,
    ) -> Result<QueryResult, ReportError> {
        let request = self.apply_min_query_timeout(request);
        let cold = || query::run(&self.executable, &self.store_root, &request);
        #[cfg(unix)]
        let result = self.workers.as_ref().map_or_else(cold, |workers| {
            workers.run(&self.executable, &self.store_root, &request)
        });
        #[cfg(not(unix))]
        let result = cold();
        let result = result.map_err(|failure| unavailable(&failure.error.code))?;
        validate_snapshot(manifest, result)
    }

    fn apply_min_query_timeout(&self, request: &Request) -> Request {
        let mut request = request.clone();
        request.timeout_ms = request.timeout_ms.max(self.min_query_timeout_ms);
        request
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

    pub(crate) fn task_config_stamps(&self) -> Result<Vec<Option<FileStamp>>, Value> {
        [&self.lane_map, &self.peers_file]
            .into_iter()
            .map(|path| {
                path.as_deref()
                    .map(named_file)
                    .transpose()
                    .map(Option::flatten)
                    .map_err(|_| unavailable("lane_map"))
            })
            .collect()
    }

    pub(crate) fn lanes(&self) -> Result<crate::analytics_t3_snapshots::LaneMap, Value> {
        crate::analytics_t3_snapshots::LaneMap::load(
            self.lane_map.as_deref(),
            self.peers_file.as_deref(),
        )
    }

    pub(crate) fn triage_dir(&self) -> Option<&Path> {
        self.triage_dir.as_deref()
    }

    fn clock() -> Result<i64, Value> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|now| now.as_millis() as i64)
            .map_err(|_| unavailable("clock"))
    }

    fn spend_origin(&self, manifest: &Manifest, origin: &str) -> Option<SqliteAnalyticsInput> {
        let identity = manifest.origin_identities.get(origin)?;
        let index = if let Some(id) = &identity.enrollment_id {
            if !semon_sessions::machine_id::valid(id) {
                return None;
            }
            let root = self.store_root.join("received-indexes");
            let directory = root.join(id);
            real_directory(&root).ok()?;
            real_directory(&directory).ok()?;
            semon_sessions::analytics_index_path(&directory.join("sessions-index.json"))
        } else {
            self.index_path.clone()
        };
        if semon_sessions::read_analytics_namespace(index.parent()?).ok()?? != origin {
            return None;
        }
        SqliteAnalyticsInput::open(&index, origin).ok()
    }

    fn resolve_spend_workspaces(&self, manifest: &Manifest, result: &mut SpendResult) {
        let mut origins = BTreeMap::new();
        let mut workspaces = BTreeMap::new();
        for row in &mut result.scopes {
            let Some(key) = row.native.take() else {
                continue;
            };
            let workspace =
                workspaces
                    .entry(key)
                    .or_insert_with_key(|(machine, harness, session)| {
                        let origin = origins
                            .entry(machine.clone())
                            .or_insert_with(|| self.spend_origin(manifest, machine))
                            .as_ref()?;
                        origin.session_workspace(harness, session).ok()?
                    });
            if let Some(workspace) = workspace {
                row.set_workspace(workspace.clone());
            }
        }
        if let Ok(lanes) = self.lanes() {
            for row in &mut result.scopes {
                row.resolve_lane(&lanes);
            }
        }
    }

    pub(crate) fn spending(&self, params: &BTreeMap<String, String>) -> Result<Value, Value> {
        let now = Self::clock()?;
        let window = Window::parse(params, now)?;
        self.with_spend_snapshot(|manifest, timing| {
            self.spending_at(params.is_empty(), now, &window, manifest, timing)
        })
    }

    fn receiver_spending(
        &self,
        published: &PublishedSpend,
        params: &BTreeMap<String, String>,
    ) -> Result<ViewerSpend, Value> {
        let now = Self::clock()?;
        let window = Window::parse(params, now)?;
        if let Some(key) = Canonical::of(&window) {
            let body = published.serve(&self.store_root, key, now, &self.magpie_cache)?;
            return Ok(ViewerSpend {
                body,
                published: true,
            });
        }

        let _live_query = published.live()?;
        let evaluated_at = Self::clock()?;
        let window = Window::parse(params, evaluated_at)?;
        let report = self.with_spend_snapshot(|manifest, _| {
            let watermark = match MaterializeWatermark::matched(&self.store_root, manifest) {
                Ok(watermark) => watermark,
                Err(error) => {
                    eprintln!("semon receive: reading materialization watermark: {error}");
                    None
                }
            };
            let clock = SpendClock {
                evaluated_at,
                as_of: watermark.map_or(evaluated_at, |stamp| stamp.as_of_ms),
            };
            let inputs = self.spend_inputs(manifest);
            let result = self.query_spend(manifest, &inputs, &window, clock)?;
            let route_steps = self.query_route_steps(manifest, &inputs, clock)?;
            let (billing, _, overlay) = self.magpie_cache.get_nonblocking(clock.date()?);
            let mut report = render_spend_at(
                &result,
                &window,
                clock,
                inputs.quota,
                Some(&route_steps),
                &billing,
            )
            .ok_or_else(|| unavailable("report"))?;
            let served_at = Self::clock()?;
            let generated_at = timestamp(served_at).ok_or_else(|| unavailable("clock"))?;
            report["generated_at"] = json!(generated_at);
            let mut report = crate::analytics_snapshots::freshness(report, served_at, clock.as_of);
            overlay.apply(&mut report);
            Ok(report)
        })?;
        live_spend_response(&report)
    }

    fn receiver_context_alerts(&self, params: &BTreeMap<String, String>) -> Result<Value, Value> {
        let params = ContextParams::parse(params)?;
        if params.is_canonical() {
            return self.published_context_alerts.serve(
                &self.store_root,
                params.range,
                Self::clock()?,
            );
        }

        let _live = self.published_context_alerts.live()?;
        let evaluated_at = Self::clock()?;
        let path = self.store_root.join("analytics/manifest.json");
        if named_file(&path)
            .map_err(|_| unavailable("store"))?
            .is_none()
        {
            return Err(crate::asi_error(
                "not_materialized",
                "Analytics report unavailable",
                "manifest_uninitialized",
            ));
        }
        self.with_snapshot(|manifest| {
            let as_of = MaterializeWatermark::matched(&self.store_root, manifest)
                .ok()
                .flatten()
                .map_or(evaluated_at, |watermark| watermark.as_of_ms);
            let rows = self.query_context_alerts(manifest, &params, as_of)?;
            context_alerts::response(
                rows,
                params.range,
                as_of,
                evaluated_at,
                Self::clock()?,
                "live_query",
            )
            .map_err(ReportError::from)
        })
    }

    fn query_context_alerts(
        &self,
        manifest: &Manifest,
        params: &ContextParams,
        as_of: i64,
    ) -> Result<Value, ReportError> {
        let request = params.request(as_of, self.hostnames(manifest));
        context_alerts::rows(self.query(manifest, &request)?)
    }

    pub(crate) fn publish_context_alerts(
        &self,
        mut before_query: impl FnMut() -> bool,
    ) -> Result<bool, Value> {
        let Some(watermark) =
            MaterializeWatermark::read(&self.store_root).map_err(|_| unavailable("watermark"))?
        else {
            return Ok(false);
        };
        let manifest = self
            .manifest_cache
            .load(&self.index_path, &self.store_root, None)?;
        if watermark.manifest_generation != manifest.generation {
            return Ok(false);
        }
        let started = Instant::now();
        let evaluated_at = Self::clock()?;
        let mut reports = Vec::new();
        for range in context_alerts::Range::ALL {
            if !before_query() {
                return Ok(false);
            }
            let rows = self
                .query_context_alerts(
                    &manifest,
                    &ContextParams::canonical(range),
                    watermark.as_of_ms,
                )
                .map_err(Value::from)?;
            reports.push((range, rows));
        }
        if !before_query() {
            return Ok(false);
        }
        let generated_at = Self::clock()?;
        context_alerts::publish(
            &self.store_root,
            &watermark,
            evaluated_at,
            generated_at,
            reports,
        )?;
        eprintln!(
            "context_alerts_snapshot_published as_of={} evaluated_at={} generated_at={} manifest_generation={} duration_ms={}",
            watermark.as_of,
            timestamp(evaluated_at).ok_or_else(|| unavailable("clock"))?,
            timestamp(generated_at).ok_or_else(|| unavailable("clock"))?,
            watermark.manifest_generation,
            started.elapsed().as_millis()
        );
        Ok(true)
    }

    fn query_spend(
        &self,
        manifest: &Manifest,
        inputs: &SpendInputs,
        window: &Window,
        clock: SpendClock,
    ) -> Result<SpendResult, ReportError> {
        let query = self.query(manifest, &spend_request_at(clock, inputs, manifest, window))?;
        let mut result = SpendResult::from_query(query).ok_or_else(|| unavailable("report"))?;
        self.resolve_spend_workspaces(manifest, &mut result);
        Ok(result)
    }

    fn query_route_steps(
        &self,
        manifest: &Manifest,
        inputs: &SpendInputs,
        clock: SpendClock,
    ) -> Result<analytics_spend::RoutePayload, ReportError> {
        let request = spend_routes_request_at(clock, inputs, manifest);
        let routes = self.query(manifest, &request)?;
        spend_routes(&routes).ok_or_else(|| unavailable("report").into())
    }

    /// Render all files while the materializer holds the store's writer lock.
    pub(crate) fn publish_spend(
        &self,
        mut before_query: impl FnMut() -> bool,
    ) -> Result<bool, Value> {
        let Some(watermark) = MaterializeWatermark::read(&self.store_root).map_err(|error| {
            eprintln!("semon analytics materialize: reading materialization watermark: {error}");
            unavailable("watermark")
        })?
        else {
            return Ok(false);
        };
        let manifest = self
            .manifest_cache
            .load(&self.index_path, &self.store_root, None)?;
        if watermark.manifest_generation != manifest.generation {
            return Ok(false);
        }
        let started = Instant::now();
        let clock = SpendClock {
            evaluated_at: Self::clock()?,
            as_of: watermark.as_of_ms,
        };
        let inputs = self.spend_inputs(&manifest);
        if !before_query() {
            return Ok(false);
        }
        let route_steps = self
            .query_route_steps(&manifest, &inputs, clock)
            .map_err(Value::from)?;
        let mut reports = Vec::new();
        let mut route_inputs = analytics_spend::RouteInputs::new(route_steps);
        for key in Canonical::ALL {
            if !before_query() {
                return Ok(false);
            }
            let window = key.window(clock.evaluated_at)?;
            let result = self
                .query_spend(&manifest, &inputs, &window, clock)
                .map_err(Value::from)?;
            if matches!(key, Canonical::Today) {
                route_inputs.summarize(&result.detail);
            }
            let report = render_spend_at(
                &result,
                &window,
                clock,
                inputs.quota.clone(),
                Some(route_inputs.steps()),
                &analytics_magpie::Billing::default(),
            )
            .ok_or_else(|| unavailable("report"))?;
            reports.push((key, report));
        }
        if !before_query() {
            return Ok(false);
        }
        let evaluated_at = timestamp(clock.evaluated_at).ok_or_else(|| unavailable("clock"))?;
        let generated_at = timestamp(Self::clock()?).ok_or_else(|| unavailable("clock"))?;
        let envelopes = reports.into_iter().map(|(key, report)| {
            (
                key,
                Envelope::new(
                    &watermark,
                    &evaluated_at,
                    &generated_at,
                    report,
                    &route_inputs,
                ),
            )
        });
        crate::analytics_spend_snapshots::publish(&self.store_root, envelopes).map_err(
            |error| {
                crate::asi_error(
                    "internal_error",
                    "Spend publication failed",
                    &error.to_string(),
                )
            },
        )?;
        eprintln!(
            "spend_snapshot_published as_of={} evaluated_at={} generated_at={} manifest_generation={} duration_ms={}",
            watermark.as_of,
            evaluated_at,
            generated_at,
            watermark.manifest_generation,
            started.elapsed().as_millis()
        );
        Ok(true)
    }

    fn with_spend_snapshot(
        &self,
        mut report: impl FnMut(&Manifest, SpendTiming) -> SpendResponse,
    ) -> Result<Value, Value> {
        let admission = Cell::new((Instant::now(), 0));
        with_snapshot_retry(
            |stale| {
                let started = Instant::now();
                let result = self
                    .manifest_cache
                    .load(&self.index_path, &self.store_root, stale);
                admission.set((started, started.elapsed().as_millis()));
                result
            },
            |manifest| {
                let (started, admit_ms) = admission.get();
                report(manifest, SpendTiming::new(started, admit_ms))
            },
        )
    }

    fn spend_inputs(&self, manifest: &Manifest) -> SpendInputs {
        SpendInputs {
            price_fingerprint: price_fingerprint(manifest),
            spend_fingerprint: spend_fingerprint(manifest),
            hosts: json!(self.hostnames(manifest)),
            quota: quota_cache_path()
                .and_then(|path| read_json(&path, CONFIG_LIMIT).ok())
                .and_then(parse_quota),
        }
    }

    fn spending_at(
        &self,
        default: bool,
        now: i64,
        window: &Window,
        manifest: &Manifest,
        mut timing: SpendTiming,
    ) -> SpendResponse {
        let inputs = self.spend_inputs(manifest);
        let lookup = SpendLookup {
            window,
            inputs: &inputs,
            now,
            default,
        };
        match SpendCache::lookup(&self.spend_cache, lookup)? {
            Some(SpendHit::Fresh(entry)) => self.render_spending(&entry, lookup, &mut timing),
            Some(SpendHit::Stale(entry, refresh)) => {
                if let Some(refresh) = refresh {
                    let reports = self.clone();
                    let window = window.clone();
                    let _ = refresh.spawn(move || {
                        let _ = reports.with_spend_snapshot(|manifest, mut timing| {
                            timing.mode = "bg";
                            let inputs = reports.spend_inputs(manifest);
                            let lookup = SpendLookup {
                                window: &window,
                                inputs: &inputs,
                                now,
                                default,
                            };
                            reports.load_spending(lookup, manifest, timing)
                        });
                    });
                }
                entry.stale_response()
            }
            None => self.load_spending(lookup, manifest, timing),
        }
    }

    fn load_spending(
        &self,
        lookup: SpendLookup<'_>,
        manifest: &Manifest,
        timing: SpendTiming,
    ) -> SpendResponse {
        let SpendLookup {
            window,
            inputs,
            now,
            ..
        } = lookup;
        SpendCache::load(
            &self.spend_cache,
            lookup,
            timing,
            Self::clock,
            |timing| {
                let query = timing.measure("detail_ms", || {
                    self.query(manifest, &spend_request(now, inputs, manifest, window))
                })?;
                let mut result =
                    SpendResult::from_query(query).ok_or_else(|| unavailable("report"))?;
                // Route evidence can fill its own response budget on busy UTC days.
                result.routes = Some(SpendCache::load_routes(
                    &self.spend_cache,
                    inputs,
                    now,
                    Self::clock,
                    || {
                        let routes = timing.measure("routes_ms", || {
                            self.query(manifest, &spend_routes_request(now, inputs, manifest))
                        })?;
                        Ok(spend_routes(&routes).ok_or_else(|| unavailable("report"))?)
                    },
                )?);
                timing.measure("workspaces_ms", || {
                    self.resolve_spend_workspaces(manifest, &mut result);
                });
                Ok(result)
            },
            |entry, timing| self.render_spending(&entry, lookup, timing),
        )
    }

    fn render_spending(
        &self,
        entry: &CachedSpend,
        lookup: SpendLookup<'_>,
        timing: &mut SpendTiming,
    ) -> SpendResponse {
        let date = chrono::DateTime::from_timestamp_millis(lookup.now)
            .ok_or_else(|| unavailable("clock"))?
            .date_naive();
        let (billing, source, overlay) =
            timing.measure("magpie_ms", || self.magpie_cache.get(date));
        timing.magpie_source = Some(source);
        timing
            .measure("render_ms", || {
                entry.render(lookup.window, billing, overlay)
            })
            .map_err(ReportError::from)
    }
}

fn live_spend_response(report: &Value) -> Result<ViewerSpend, Value> {
    let body = serde_json::to_vec(report).map_err(|error| {
        eprintln!("semon: encoding spend response: {error}");
        crate::asi_error("internal_error", "Spend response unreadable", "report")
    })?;
    Ok(ViewerSpend {
        body,
        published: false,
    })
}

impl ViewerAnalytics for Reports {
    fn spend(&self, params: &BTreeMap<String, String>) -> Result<ViewerSpend, Value> {
        match &self.published_spend {
            Some(published) => self.receiver_spending(published, params),
            None => live_spend_response(&self.spending(params)?),
        }
    }

    fn subscriptions(&self) -> Result<Value, Value> {
        self.published_spend
            .as_ref()
            .ok_or_else(|| unavailable("published_spend"))?
            .subscriptions(&self.store_root, Self::clock()?, &self.magpie_cache)
    }

    fn context_alerts(&self, params: &BTreeMap<String, String>) -> Result<Value, Value> {
        self.receiver_context_alerts(params)
    }

    fn completeness(&self) -> Result<Value, Value> {
        let now = Self::clock()?;
        self.with_snapshot(|manifest| {
            let hosts = json!(self.hostnames(manifest));
            let request = completeness_request(now, &hosts, manifest);
            Ok(render_report(self.query(manifest, &request)?, false, None)
                .ok_or_else(|| unavailable("report"))?)
        })
    }

    fn checkpoints(&self) -> Result<Value, Value> {
        crate::analytics_checkpoints::report(
            &self.index_path,
            &self.store_root,
            self.machines.as_deref(),
            self.query_worker_ready(),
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

    fn tasks(&self, params: &BTreeMap<String, String>) -> Result<Vec<u8>, Value> {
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

    fn codex_quota(&self, source_key: &str) -> Result<Value, Value> {
        let Some(receiver_dir) = &self.machines else {
            return Err(crate::asi_error(
                "not_found",
                "Configured source not found",
                "source_key",
            ));
        };
        let options = semon_sessions::Options {
            cache: self.index_path.clone(),
            ..semon_sessions::Options::default()
        };
        let index_path = semon_sessions::ReceivedMachines::new(receiver_dir, &options)
            .analytics_index_for_source(source_key)
            .map_err(|_| unavailable("source"))?;
        let Some(index_path) = index_path else {
            return Err(crate::asi_error(
                "not_found",
                "Configured source not found",
                "source_key",
            ));
        };
        let snapshot = semon_sessions::read_codex_quota_snapshot(&index_path, source_key)
            .map_err(|_| unavailable("index"))?;
        Ok(codex_quota_reply(
            source_key,
            snapshot,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(i64::MAX as u128) as i64,
        ))
    }
}

fn codex_quota_reply(source_key: &str, snapshot: Option<Value>, now_ms: i64) -> Value {
    const FRESH_MS: i64 = 60 * 60 * 1000;
    let observed_at = snapshot
        .as_ref()
        .and_then(|value| value.get("recorded_at"))
        .and_then(Value::as_i64);
    let global_reason = match (&snapshot, observed_at) {
        (None, _) => Some("no_snapshot"),
        (Some(_), None) => Some("malformed"),
        (Some(_), Some(observed)) if observed > now_ms => Some("malformed"),
        (Some(_), Some(observed)) if now_ms.saturating_sub(observed) > FRESH_MS => Some("stale"),
        _ => None,
    };
    let window = |name: &str| {
        if let Some(reason) = global_reason {
            return json!({"state":"unknown","reason":reason});
        }
        let value = snapshot.as_ref().expect("checked snapshot");
        let found = value
            .get("windows")
            .and_then(Value::as_array)
            .and_then(|windows| {
                windows
                    .iter()
                    .find(|item| item.get("name").and_then(Value::as_str) == Some(name))
            });
        let Some(found) = found else {
            return json!({"state":"unknown","reason":"window_missing"});
        };
        let minutes = found.get("minutes").and_then(Value::as_u64);
        let used = found.get("used_percent").and_then(Value::as_f64);
        let resets = found.get("resets_at").and_then(Value::as_i64);
        let observed = observed_at.expect("checked observation");
        let malformed = found.get("malformed").and_then(Value::as_bool) == Some(true)
            || minutes.is_none_or(|value| value == 0)
            || used.is_none_or(|value| !value.is_finite() || !(0.0..=100.0).contains(&value))
            || resets.is_none_or(|value| value <= observed);
        if malformed {
            return json!({"state":"unknown","reason":"malformed"});
        }
        let resets_at = resets.expect("validated reset");
        if resets_at <= now_ms {
            return json!({"state":"unknown","reason":"reset_elapsed"});
        }
        json!({
            "state":"available",
            "window_minutes":minutes,
            "used_percent":used,
            "resets_at":resets_at
        })
    };
    json!({
        "schema":"semon.codex_quota/v1",
        "provider":"codex",
        "source_key":source_key,
        "account":"unknown",
        "observed_at_ms":observed_at,
        "primary":window("primary"),
        "secondary":window("secondary")
    })
}

pub(crate) fn unavailable(detail: &str) -> Value {
    crate::asi_error(
        "capability_unavailable",
        "Analytics report unavailable",
        detail,
    )
}

fn has_usage_rollups(manifest: &Manifest) -> bool {
    !manifest.rollup_days.is_empty() && manifest.rollups_current() && manifest.task_usage_current()
}

fn date_key(ms: i64) -> String {
    semon_asi::schema::dt_from_ms(Some(ms.max(0)))
}

fn exact_spend_dates(now: i64, manifest: &Manifest) -> BTreeSet<String> {
    let today = now - now.rem_euclid(DAY_MS);
    let mut exact: BTreeSet<_> = [
        today,
        today - DAY_MS,
        today - 2 * DAY_MS,
        now - 7 * DAY_MS,
        now - 30 * DAY_MS,
    ]
    .into_iter()
    .map(date_key)
    .collect();
    // Non-daily boundaries need the original timestamps. An older last turn
    // can move the quota boundaries to dates outside the rolling UTC week.
    let today_dt = date_key(today);
    let has_turn_today = manifest
        .rollup_days
        .get(&today_dt)
        .and_then(|day| day.latest_turn_ms)
        .is_some_and(|last_turn| last_turn <= now);
    if !has_turn_today
        && let Some(last_turn) = manifest
            .rollup_days
            .range(..today_dt)
            .rev()
            .find_map(|(_, day)| day.latest_turn_ms)
    {
        exact.extend([
            date_key(last_turn - 5 * 3_600_000),
            date_key(last_turn - 7 * DAY_MS),
        ]);
    }
    let from = date_key(today - 89 * DAY_MS);
    let to = date_key(now);
    for (date, day) in manifest.rollup_days.range(from.clone()..=to.clone()) {
        if !manifest.rollup_pricing_safe(date, day) {
            exact.insert(date.clone());
        }
    }
    exact.range(from..=to).cloned().collect()
}

fn curated_request(sql: &str, params: Vec<Value>) -> Request {
    Request {
        query: sql
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n"),
        params,
        timeout_ms: 8_000,
        limit: 10_000,
        max_bytes: 4 * 1024 * 1024,
    }
}

// Keep the composed spend statement within the query protocol's SQL budget.
fn compact_spend_sql(sql: &str) -> String {
    let punctuation = |character| {
        matches!(
            character,
            ',' | '(' | ')' | '[' | ']' | '=' | '.' | ':' | '%' | '+' | '*' | '<' | '>'
        )
    };
    let mut compact = String::with_capacity(sql.len());
    let mut quoted = None;
    let mut space = false;
    let mut previous = None;
    let mut characters = sql.chars().peekable();
    while let Some(character) = characters.next() {
        if let Some(quote) = quoted {
            if character == quote {
                quoted = None;
            }
        } else if character == '-' && characters.peek() == Some(&'-') {
            characters.by_ref().find(|&next| next == '\n');
            space = true;
            continue;
        } else if character == '/' && characters.next_if_eq(&'*').is_some() {
            let mut depth = 1;
            while let Some(next) = characters.next() {
                if next == '/' && characters.next_if_eq(&'*').is_some() {
                    depth += 1;
                } else if next == '*' && characters.next_if_eq(&'/').is_some() {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            space = true;
            continue;
        } else if character.is_ascii_whitespace() {
            space = true;
            continue;
        } else {
            if space
                && previous.is_some_and(|previous| !punctuation(previous))
                && !punctuation(character)
            {
                compact.push(' ');
            }
            if matches!(character, '\'' | '"') {
                quoted = Some(character);
            }
        }
        compact.push(character);
        space = false;
        previous = Some(character);
    }
    compact
}

#[derive(Clone, Copy)]
struct SpendClock {
    evaluated_at: i64,
    as_of: i64,
}

impl SpendClock {
    fn today(self) -> i64 {
        self.evaluated_at.div_euclid(DAY_MS) * DAY_MS
    }

    fn date(self) -> Result<chrono::NaiveDate, Value> {
        Ok(chrono::DateTime::from_timestamp_millis(self.evaluated_at)
            .ok_or_else(|| unavailable("clock"))?
            .date_naive())
    }
}

fn spend_request(now: i64, inputs: &SpendInputs, manifest: &Manifest, window: &Window) -> Request {
    spend_request_at(
        SpendClock {
            evaluated_at: now,
            as_of: now,
        },
        inputs,
        manifest,
        window,
    )
}

fn spend_request_at(
    clock: SpendClock,
    inputs: &SpendInputs,
    manifest: &Manifest,
    window: &Window,
) -> Request {
    let now = clock.as_of;
    let mut window = window.clone();
    let (phase, grain) = window.compaction_grid();
    window.clamp_today_prior(clock.as_of);
    let projected = has_usage_rollups(manifest);
    let today = clock.today();
    let legacy_start = now.div_euclid(DAY_MS) * DAY_MS - 89 * DAY_MS;
    let detail: BTreeSet<_> = window
        .scan_dates(now)
        .chain((0..=7).map(|n| date_key(today - n * DAY_MS)))
        .collect();
    let mut from = date_key(legacy_start);
    // Point estimates need original model and prompt detail for rolling
    // periods. The legacy daily history still uses pricing-safe rollups.
    let rolling_start = now - 30 * DAY_MS;
    let valuation: BTreeSet<_> = detail
        .iter()
        .cloned()
        .chain((0..=30).map(|n| date_key(rolling_start + n * DAY_MS)))
        .collect();
    if let Some(first) = valuation.first()
        && (projected || first < &from)
    {
        from = first.clone();
    }
    let mut pricing_dates = Value::Null;
    let mut pricing = include_str!("analytics_spend_detail.sql").to_owned();
    let activity = if projected {
        let exact = exact_spend_dates(now, manifest);
        let outside_detail: Vec<_> = exact.difference(&valuation).collect();
        // The detail scan already supplies exact dates within its range. Use
        // timestamped task usage for the remaining exact dates, and daily
        // buckets for dates that do not need original timestamps.
        let historical = include_str!("analytics_spend_history.sql");
        let historical = if outside_detail.is_empty() {
            historical.to_owned()
        } else {
            historical.replace(
                "/* older exact usage */",
                "UNION ALL SELECT dt, epoch_ms(epoch_ms(attributed_at)), is_turn,
                exact, usd, tokens, 1, cache_unknown, cache_low, cache_high
                FROM task_usage_cost(epoch_ms($5::BIGINT)::DATE::VARCHAR, $4::VARCHAR,
                $5, $1, json_extract_string($7::VARCHAR, '$.outside_detail[*]'))",
            )
        };
        pricing = pricing
            .replace("FROM spend_usage_cost(", "FROM spend_projected_usage_cost(")
            .replace(
                "/* detail date list */",
                "json_extract_string($8::VARCHAR, '$.valuation[*]')",
            )
            .replace(
                "/* exact detail usage */",
                "WHERE dt IN (SELECT unnest(exact_dates) FROM spend_settings)",
            )
            .replace("/* historical pricing */", &historical)
            .replace(
                "/* historical usage */",
                "UNION ALL SELECT * FROM historical_usage",
            );
        pricing_dates =
            json!(json!({"exact": exact, "outside_detail": outside_detail}).to_string());
        include_str!("analytics_report_activity.sql")
    } else {
        // The unprojected snapshot prices the same facts for both the requested
        // dates and the rolling totals.
        pricing = pricing.replace("/* detail date list */", "NULL");
        include_str!("analytics_report_activity_raw.sql")
    };
    let mut sql = SPEND_SQL
        .replace("/* report activity */", activity)
        .replace("/* report pricing */", &pricing)
        .replace(
            "/* spend breakdowns */",
            include_str!("analytics_spend_breakdowns.sql"),
        )
        .replace(
            "/* spend breakdowns result */",
            "UNION ALL SELECT 'detail', payload FROM detail_payloads
             UNION ALL SELECT 'scope', payload FROM scope_payloads
             UNION ALL SELECT 'period_estimate', json_array(period, proxy, subscription)::VARCHAR FROM period_estimates
             UNION ALL SELECT 'hourly',
                json_array(epoch_ms(utc_hour), rank,
                    scope_key,
                    json_array(verified, proxy, subscription, low, high, tokens, unpriced, priced, missing)
                )::VARCHAR FROM hourly_ranked",
        );
    let mut params = vec![
        json!(now),
        json!(inputs.hosts.to_string()),
        json!(from),
        json!(date_key(now)),
        json!(legacy_start),
        inputs
            .quota
            .as_ref()
            .map_or(Value::Null, |cache| cache["fetched_at_utc"].clone()),
        pricing_dates,
        json!(
            json!({
                "dates": detail, "valuation": valuation, "buckets": window.buckets,
            })
            .to_string()
        ),
        json!(phase),
        json!(grain),
    ];
    if today != now.div_euclid(DAY_MS) * DAY_MS {
        sql = sql.replace("date_trunc('day', now_utc)", "epoch_ms($11::BIGINT)");
        params.push(json!(today));
    }
    let mut request = curated_request(&sql, params);
    request.query = compact_spend_sql(&request.query);
    request.timeout_ms = SPEND_TIMEOUT_MS;
    request
}

fn spend_routes_request(now: i64, inputs: &SpendInputs, manifest: &Manifest) -> Request {
    spend_routes_request_at(
        SpendClock {
            evaluated_at: now,
            as_of: now,
        },
        inputs,
        manifest,
    )
}

fn spend_routes_request_at(
    clock: SpendClock,
    inputs: &SpendInputs,
    manifest: &Manifest,
) -> Request {
    let sql = include_str!("analytics_spend_routes.sql");
    let params = vec![
        json!(clock.as_of),
        json!(date_key(clock.today())),
        json!(inputs.hosts.to_string()),
    ];
    let mut request = if has_usage_rollups(manifest) {
        curated_request(
            &sql.replace("FROM spend_usage_cost(", "FROM spend_projected_usage_cost("),
            params,
        )
    } else {
        curated_request(sql, params)
    };
    request.timeout_ms = SPEND_TIMEOUT_MS;
    request
}

fn spend_routes(query: &QueryResult) -> Option<analytics_spend::RoutePayload> {
    let [row] = query.rows.as_slice() else {
        return None;
    };
    serde_json::from_str(row.get(1)?.as_str()?).ok()
}

fn completeness_request(now_ms: i64, hosts: &Value, manifest: &Manifest) -> Request {
    let window_start = now_ms - DAY_MS;
    let dt = |ms: i64| semon_asi::schema::dt_from_ms(Some(ms.max(0)));
    let params = vec![
        json!(now_ms),
        json!(hosts.to_string()),
        json!(dt(window_start)),
        json!(dt(now_ms)),
        json!(window_start),
    ];
    let (activity, pricing) = if has_usage_rollups(manifest) {
        (
            include_str!("analytics_report_activity.sql"),
            include_str!("analytics_report_pricing.sql"),
        )
    } else {
        (
            include_str!("analytics_report_activity_raw.sql"),
            include_str!("analytics_report_pricing_raw.sql"),
        )
    };
    let sql = COMPLETENESS_SQL
        .replace("/* report activity */", activity)
        .replace("/* report pricing */", pricing);
    curated_request(&sql, params)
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

struct SpendResult {
    query: QueryResult,
    detail: Vec<analytics_spend::Detail>,
    scopes: Vec<analytics_spend::ScopeDetail>,
    routes: Option<Arc<analytics_spend::RoutePayload>>,
    period_estimates: BTreeMap<String, (f64, f64)>,
    hourly: analytics_spend::Hours,
}

impl SpendResult {
    fn from_query(mut query: QueryResult) -> Option<Self> {
        let mut detail = Vec::new();
        let mut scopes = Vec::new();
        let mut period_estimates = Vec::new();
        let mut hourly = Vec::new();
        query.rows.retain(|row| {
            let payload = row.get(1).and_then(Value::as_str);
            match row.first().and_then(Value::as_str) {
                Some("detail") => detail.push(payload.and_then(|s| serde_json::from_str(s).ok())),
                Some("scope") => scopes.push(
                    payload
                        .and_then(|s| serde_json::from_str::<analytics_spend::ScopeBatch>(s).ok()),
                ),
                Some("period_estimate") => period_estimates.push(payload.and_then(|s| {
                    let (period, proxy, subscription) = serde_json::from_str(s).ok()?;
                    Some((period, (proxy, subscription)))
                })),
                Some("hourly") => hourly.push(
                    payload
                        .and_then(|s| serde_json::from_str::<analytics_spend::HourRecord>(s).ok()),
                ),
                _ => return true,
            }
            false
        });
        Some(Self {
            query,
            detail: detail
                .into_iter()
                .collect::<Option<Vec<Vec<_>>>>()?
                .into_iter()
                .flatten()
                .collect(),
            scopes: scopes
                .into_iter()
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .flat_map(analytics_spend::ScopeBatch::into_rows)
                .collect(),
            routes: None,
            period_estimates: period_estimates.into_iter().collect::<Option<_>>()?,
            hourly: hourly
                .into_iter()
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .collect(),
        })
    }
}

fn render_spend(
    result: &SpendResult,
    window: &Window,
    now: i64,
    quota: Option<Value>,
    magpie: &analytics_magpie::Billing,
) -> Option<Value> {
    render_spend_at(
        result,
        window,
        SpendClock {
            evaluated_at: now,
            as_of: now,
        },
        quota,
        result.routes.as_deref(),
        magpie,
    )
}

fn render_spend_at(
    result: &SpendResult,
    window: &Window,
    clock: SpendClock,
    quota: Option<Value>,
    route_steps: Option<&analytics_spend::RoutePayload>,
    magpie: &analytics_magpie::Billing,
) -> Option<Value> {
    let mut window = window.clone();
    window.clamp_today_prior(clock.as_of);
    let mut report = render_report(result.query.clone(), true, quota)?;
    analytics_spend::enrich(
        &mut report,
        &window,
        clock.as_of,
        &result.detail,
        &result.scopes,
        route_steps,
        magpie,
    )?;
    analytics_spend::declare_totals(
        &mut report,
        clock.as_of,
        clock.evaluated_at,
        &result.period_estimates,
    )?;
    report["hourly_attribution"] = result.hourly.render(clock.as_of, clock.evaluated_at)?;
    report["evaluated_at"] = json!(timestamp(clock.evaluated_at)?);
    report["served_from"] = json!("live_query");
    Some(report)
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
                let exact = fields.get("exact_usd")?.clone();
                fields.insert("metered_exact_usd".into(), exact);
                let key = match section.as_str() {
                    "period" => {
                        periods.insert(label, value);
                        continue;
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
    periods.insert("eod_projection".into(), eod);
    let mut buckets = |group: &str| {
        let mut entries = groups.remove(group).unwrap_or_default();
        entries.sort_by(|a, b| a["bucket"].as_str().cmp(&b["bucket"].as_str()));
        entries
    };
    Some(json!({
        "schema": "semon-analytics-spend/v2",
        "date_utc": freshness["date_utc"],
        "generated_at_utc": freshness["generated_at_utc"],
        "snapshot": result.snapshot,
        "asi_schema_version": result.asi_schema_version,
        "totals": periods,
        "buckets": {
            "hourly_48h": buckets("hourly_48h"),
            "daily_90d": buckets("daily_90d"),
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
    fn codex_quota_reports_each_window_and_distinguishes_freshness_from_reset() {
        let observed = 1_000_000;
        let snapshot = json!({"recorded_at":observed,"windows":[
            {"name":"primary","minutes":300,"used_percent":42.0,"resets_at":observed+600_000,"malformed":false}
        ]});
        let fresh = codex_quota_reply("source-a", Some(snapshot.clone()), observed + 1);
        assert_eq!(fresh["schema"], "semon.codex_quota/v1");
        assert_eq!(fresh["account"], "unknown");
        assert_eq!(fresh["primary"]["state"], "available");
        assert_eq!(fresh["primary"]["used_percent"], 42.0);
        assert_eq!(fresh["secondary"]["reason"], "window_missing");

        let reset = codex_quota_reply("source-a", Some(snapshot.clone()), observed + 700_000);
        assert_eq!(reset["primary"]["reason"], "reset_elapsed");

        let stale = codex_quota_reply("source-a", Some(snapshot), observed + 60 * 60 * 1000 + 1);
        assert_eq!(stale["primary"]["reason"], "stale");
        let malformed = codex_quota_reply(
            "source-a",
            Some(json!({"recorded_at":observed,"windows":[
                {"name":"primary","minutes":300,"used_percent":101.0,"resets_at":observed+600_000,"malformed":false}
            ]})),
            observed + 1,
        );
        assert_eq!(malformed["primary"]["reason"], "malformed");
        assert_eq!(
            codex_quota_reply("source-a", None, observed)["primary"]["reason"],
            "no_snapshot"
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
    fn spend_request_keeps_host_configuration_in_bounded_parameters() {
        let now = 1_796_212_800_000;
        let inputs = SpendInputs {
            price_fingerprint: 0,
            spend_fingerprint: 0,
            hosts: json!({"origin": "fixture-host"}),
            quota: None,
        };
        let window = Window::parse(&BTreeMap::new(), now).unwrap();
        let request = spend_request(now, &inputs, &Manifest::empty(), &window);
        assert!(request.query.len() <= query::MAX_SQL_BYTES);
        assert_eq!(request.max_bytes, query::MAX_RESPONSE_BYTES);
        assert_eq!(request.limit, 10_000);
        assert_eq!(request.timeout_ms, SPEND_TIMEOUT_MS);
        assert!(!request.query.contains("fixture-host"));
        assert_eq!(request.params[1], json!(inputs.hosts.to_string()));
    }
}

#[cfg(test)]
#[path = "analytics_api_tests.rs"]
mod report_tests;
