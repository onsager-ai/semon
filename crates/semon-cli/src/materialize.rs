//! Native analytics publication over local and enrolled receiver sources.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, Read},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::{Duration, Instant, UNIX_EPOCH},
};

use semon_asi::store::{
    MachineIdentity, MaterializeWatermark, OriginIdentity, RollupWork, SessionPublishWork,
    WriterLock,
};
use semon_asi::{Clock, SystemClock};
use semon_push::{
    Stop,
    receiver::{MAX_BODY_BYTES, WAKE_FILE, WakeSignal},
    wire::T3TelemetryPush,
};
use semon_sessions::analytics_writer::{RetirementDeadline, RetirementSchedule};
use semon_sessions::{
    AnalyticsWriterConfig, InputRoot, Options, ProgressControl, ReceivedAnalyticsSource,
    ReceivedMachines, WarehouseAdmissionWork,
};

use crate::{MaterializeArgs, drain_warehouse, interrupt, sd_notify::Notifier, thermal::Thermal};

const WATCH_COMPACTION_DEFER_MAX: Duration = Duration::from_secs(15 * 60);

struct WatchCompactionGate {
    last_compaction: Instant,
}

impl WatchCompactionGate {
    fn deferred_for(&self, now: Instant, more_work: bool) -> Option<Duration> {
        let elapsed = now.duration_since(self.last_compaction);
        (more_work && elapsed < WATCH_COMPACTION_DEFER_MAX).then_some(elapsed)
    }

    fn record(&mut self, now: Instant, result: &semon_asi::Result<Option<u64>>) {
        if result.is_ok() {
            self.last_compaction = now;
        }
    }
}

pub(crate) struct WatchOptions {
    pub debounce: Duration,
    pub poll: Duration,
    pub local_scan: Duration,
    pub t3_interval: Duration,
    pub antigravity_interval: Duration,
    pub thermal_sensor: Option<PathBuf>,
    pub thermal_pause_c: i32,
    pub thermal_resume_c: i32,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            debounce: Duration::from_secs(60),
            poll: Duration::from_secs(300),
            local_scan: Duration::from_secs(5),
            t3_interval: Duration::from_secs(900),
            antigravity_interval: Duration::from_secs(1800),
            thermal_sensor: None,
            thermal_pause_c: 75,
            thermal_resume_c: 65,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct ReceivedArgs {
    pub dir: PathBuf,
    pub no_local: bool,
    pub exclude: Vec<String>,
}

fn matches_name(source: &ReceivedAnalyticsSource, name: &str) -> bool {
    source.id == name
        || [source.owner_name.as_deref(), source.hostname.as_deref()]
            .into_iter()
            .flatten()
            .any(|alias| alias.trim().eq_ignore_ascii_case(name))
}

pub(crate) fn record_watermark(
    root: &Path,
    lock_wait: Duration,
    cancelled: impl Fn() -> bool,
    complete_at: Option<i64>,
) -> semon_asi::Result<()> {
    if let Some(as_of_ms) = complete_at.filter(|_| !cancelled()) {
        let lock = WriterLock::acquire_with_wait_until(root, lock_wait, &cancelled)?;
        if !cancelled() {
            lock.write_materialize_watermark(as_of_ms)?;
        }
    }
    Ok(())
}

pub(crate) fn partial_drain_baseline(root: &Path) -> Option<MaterializeWatermark> {
    MaterializeWatermark::read(root)
        .ok()
        .flatten()
        .filter(|watermark| !watermark.partial_drain_deferred)
}

pub(crate) fn record_partial_drain(
    root: &Path,
    baseline: Option<MaterializeWatermark>,
    stop: &Stop,
) {
    if let Some(baseline) = baseline.filter(|_| !stop.is_stopped()) {
        match WriterLock::acquire(root).and_then(|lock| lock.mark_partial_drain(baseline)) {
            Ok(()) | Err(semon_asi::Error::WriterBusy) => {}
            Err(error) => {
                eprintln!("semon analytics materialize: recording partial drain: {error}")
            }
        }
    }
}

#[cfg(feature = "asi-query")]
fn report_publisher(
    cache: PathBuf,
    machines: Option<PathBuf>,
) -> Result<crate::analytics_api::Reports, String> {
    const PUBLISHER_QUERY_TIMEOUT_MS: u64 = 60_000;
    let settings = crate::AnalyticsSettings {
        cache: Some(cache),
        ..Default::default()
    };
    let reports = crate::analytics_api::Reports::new(settings, machines)?;
    let reports = reports.with_min_query_timeout_ms(PUBLISHER_QUERY_TIMEOUT_MS);
    #[cfg(unix)]
    let reports = reports.with_warm_workers(1);
    Ok(reports)
}

#[cfg(feature = "asi-query")]
#[derive(Clone, Copy)]
enum Publication {
    Spend,
    ContextAlerts,
    SpendLaneDaily,
}

#[cfg(feature = "asi-query")]
impl Publication {
    const ALL: [Self; 3] = [Self::Spend, Self::ContextAlerts, Self::SpendLaneDaily];

    fn label(self) -> &'static str {
        match self {
            Self::Spend => "spend",
            Self::ContextAlerts => "context alert",
            Self::SpendLaneDaily => "spend lane daily",
        }
    }

    fn hour(self, now_ms: i64) -> Option<i64> {
        match self {
            Self::Spend | Self::SpendLaneDaily => {
                Some(now_ms.div_euclid(crate::analytics_spend_window::HOUR_MS))
            }
            Self::ContextAlerts => None,
        }
    }

    fn publish(
        self,
        publisher: &crate::analytics_api::Reports,
        root: &Path,
        lock_wait: Duration,
        stop: &Stop,
        mut before_query: impl FnMut() -> bool,
    ) -> Result<bool, String> {
        if !before_query() {
            return Ok(false);
        }
        let _lock = WriterLock::acquire_with_wait_until(root, lock_wait, || stop.is_stopped())
            .map_err(|error| error.to_string())?;
        let result = match self {
            Self::Spend => publisher.publish_spend(before_query),
            Self::ContextAlerts => publisher.publish_context_alerts(before_query),
            Self::SpendLaneDaily => publisher.publish_spend_lane_daily(before_query),
        };
        result.map_err(|error| error.to_string())
    }
}

#[cfg(feature = "asi-query")]
pub(crate) fn publish_requested(
    requested: [bool; 2],
    root: &Path,
    cache: PathBuf,
    machines: Option<PathBuf>,
    lock_wait: Duration,
    stop: &Stop,
    complete_at: Option<i64>,
) -> Result<(), String> {
    if !requested.contains(&true) {
        return Ok(());
    }
    let publisher = report_publisher(cache, machines)?;
    let [spend, context_alerts] = requested;
    for (report, requested) in Publication::ALL
        .into_iter()
        .zip([spend, context_alerts, spend])
    {
        if !requested {
            continue;
        }
        let label = report.label();
        if complete_at.is_none() {
            return Err(format!(
                "{label} publication needs a complete materialization"
            ));
        }
        let result = report.publish(&publisher, root, lock_wait, stop, || !stop.is_stopped());
        if matches!(report, Publication::SpendLaneDaily) {
            if let Err(error) = result {
                eprintln!("semon analytics materialize: {label} publication failed: {error}");
            }
        } else if !result? {
            return Err(format!(
                "{label} publication needs a matched materialization watermark"
            ));
        }
    }
    Ok(())
}

pub(crate) fn run_received(
    args: MaterializeArgs,
    received: Option<ReceivedArgs>,
) -> Result<(), String> {
    let mut options = Options {
        since: args.home.window.unwrap_or(semon_sessions::DEFAULT_WINDOW),
        ..args.home.options.clone()
    };
    options.cache = std::path::absolute(&options.cache).map_err(|error| error.to_string())?;
    let local_state = options
        .cache
        .parent()
        .ok_or("--cache requires a file path")?;
    let root = local_state.join("analytics-store");
    let machines = received
        .as_ref()
        .map(|received| open_machines(received, &options, &root, &args))
        .transpose()?;
    let run = Materialization {
        args: &args,
        selection: received.unwrap_or_default(),
        local: options,
        root,
        machines,
        antigravity_stamps: RefCell::new(BTreeMap::new()),
    };
    let stop = Stop::new();
    if let Some(options) = &args.watch {
        interrupt::stop_on_signal(&stop);
        let mut progress = WatchProgress {
            notifier: Notifier::new(),
            thermal: Thermal::new(
                options.thermal_sensor.as_deref(),
                options.thermal_pause_c,
                options.thermal_resume_c,
            ),
        };
        progress.notifier.ready("ready");
        let result = run.supervise(options, &stop, &mut progress);
        if stop.is_stopped() || interrupt::received() {
            progress.notifier.stopping();
            eprintln!("semon analytics materialize: stopped");
            return Ok(());
        }
        result
    } else if let Some(path) = &args.t3_db {
        run.materialize_received_t3(path, false, &stop, None)
            .map(drop)
    } else {
        let as_of_ms = SystemClock.now_ms();
        let baseline = partial_drain_baseline(&run.root);
        let mut status = None;
        if run.sessions(&stop, None, None, None, &mut BTreeSet::new(), &mut status)? {
            record_partial_drain(&run.root, baseline, &stop);
        }
        let complete_at = status
            .filter(|(_, more, skipped)| !more && skipped.is_empty())
            .map(|_| as_of_ms);
        record_watermark(&run.root, args.lock_wait, || stop.is_stopped(), complete_at)
            .map_err(|error| format!("recording materialization watermark: {error}"))?;
        #[cfg(feature = "asi-query")]
        publish_requested(
            [args.publish_spend, args.publish_context_alerts],
            &run.root,
            run.local.cache.clone(),
            run.machines
                .as_ref()
                .map(|machines| machines.dir().to_owned()),
            args.lock_wait,
            &stop,
            complete_at,
        )?;
        Ok(())
    }
}

pub(crate) fn publish_prices(
    root: &Path,
    lock_wait: Duration,
    custody: Option<&Path>,
) -> semon_asi::Result<u64> {
    let lock = WriterLock::acquire_with_wait(root, lock_wait)?;
    let (version, rates) = semon_sessions::pricing::current_normalized_rates();
    let rates = semon_sessions::pricing::to_asi_prices(rates)?;
    semon_asi::Store::publish_prices_with_lock(lock, &version, &rates, custody)
}

fn open_machines(
    received: &ReceivedArgs,
    options: &Options,
    root: &Path,
    args: &MaterializeArgs,
) -> Result<ReceivedMachines, String> {
    let receiver = fs::canonicalize(&received.dir)
        .map_err(|error| format!("--machines {}: {error}", received.dir.display()))?;
    outside_receiver(root, &receiver)?;
    if !received.no_local {
        // Local admission can compact or archive its source logs.
        for home in [
            &options.claude_home,
            &options.codex_home,
            &options.copilot_home,
        ] {
            outside_receiver(home, &receiver)?;
            if fs::canonicalize(home).is_ok_and(|path| receiver.starts_with(path)) {
                return Err(format!(
                    "local analytics home {} contains --machines DIR",
                    home.display()
                ));
            }
        }
        if let Some(facts) = &options.facts {
            outside_receiver(facts, &receiver)?;
        }
    }
    if args.watch.is_some() && !received.no_local {
        // Read-only SQLite can still create shared-memory sidecars.
        if let Some(path) = &args.t3_db {
            outside_receiver(path, &receiver)?;
        }
        if let Some(sources) = &args.managed_antigravity {
            outside_receiver(&sources.conversations, &receiver)?;
            if let Some(transcript) = &sources.transcript {
                outside_receiver(&transcript.account_root, &receiver)?;
            }
        }
    }
    Ok(ReceivedMachines::new(receiver, options))
}

#[cfg(feature = "asi-query")]
#[derive(Default)]
struct PublicationSchedule {
    last_hour: Option<i64>,
    next: Duration,
}

#[cfg(feature = "asi-query")]
impl PublicationSchedule {
    fn due(&self, elapsed: Duration, hour: Option<i64>) -> bool {
        elapsed >= self.next || self.last_hour.is_some_and(|last| Some(last) != hour)
    }

    fn record(&mut self, after_publish: Duration, hour: Option<i64>, published: bool) {
        self.last_hour = hour;
        let delay = if published {
            crate::analytics_snapshots::REFRESH_INTERVAL
        } else {
            Duration::from_secs(5)
        };
        self.next = after_publish + delay;
    }
}

struct WatchProgress {
    notifier: Notifier,
    thermal: Thermal,
}

impl WatchProgress {
    fn before_work(&mut self, stop: &Stop, status: &str) {
        if !stop.is_stopped() {
            self.notifier.watchdog_force(status);
            self.thermal.wait_if_hot(stop, &self.notifier);
        }
    }
}

fn work_control(
    stop: &Stop,
    progress: Option<&mut WatchProgress>,
    status: String,
) -> ProgressControl {
    let on_progress = progress.map(|progress| {
        progress.before_work(stop, &status);
        progress.notifier.ticker(status)
    });
    ProgressControl {
        stop: Some(stop.flag()),
        on_progress,
    }
}

struct Debounce {
    last: Option<(u64, u64)>,
    due: Option<Duration>,
}

impl Debounce {
    fn observe(&mut self, stamp: (u64, u64), now: Duration, delay: Duration) {
        let previous = self.last.replace(stamp);
        if stamp.1 > 0 && previous != Some(stamp) {
            self.arm(now, delay);
        }
    }

    fn arm(&mut self, now: Duration, delay: Duration) {
        self.due.get_or_insert(now.saturating_add(delay));
    }

    fn is_due(&self, now: Duration) -> bool {
        self.due.is_some_and(|due| now >= due)
    }

    fn poll_due(&self, now: Duration, next_poll: Duration) -> bool {
        now >= next_poll || self.is_due(now)
    }
}

fn requalify_after_telemetry(
    next_sessions: &mut Duration,
    complete_at: Option<i64>,
    more_work: bool,
) {
    if complete_at.is_none() && !more_work {
        // A standalone telemetry pass can advance the generation outside a session sweep.
        *next_sessions = Duration::ZERO;
    }
}

const LOCAL_SCAN_MAX_ENTRIES: usize = 65_536;
const LOCAL_SCAN_MAX_DEPTH: usize = 12;

#[derive(PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified_ns: u128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    changed_ns: i128,
}

impl FileStamp {
    fn read(entry: &fs::DirEntry) -> io::Result<Option<Self>> {
        Self::from_metadata(entry.metadata()?)
    }

    fn from_metadata(metadata: fs::Metadata) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        if !metadata.is_file() {
            return Ok(None);
        }
        let modified_ns = metadata.modified()?.duration_since(UNIX_EPOCH).map_or_else(
            |error| 0_u128.wrapping_sub(error.duration().as_nanos()),
            |duration| duration.as_nanos(),
        );
        Ok(Some(Self {
            size: metadata.len(),
            modified_ns,
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
            #[cfg(unix)]
            changed_ns: i128::from(metadata.ctime()) * 1_000_000_000
                + i128::from(metadata.ctime_nsec()),
        }))
    }
}

type LocalSnapshot = BTreeMap<(u8, String), FileStamp>;

struct LocalWatch<'a> {
    options: &'a Options,
    snapshot: LocalSnapshot,
}

impl<'a> LocalWatch<'a> {
    fn new(options: &'a Options) -> Self {
        Self {
            options,
            snapshot: LocalSnapshot::new(),
        }
    }

    fn refresh_baseline(&mut self, warned: &mut BTreeSet<String>) {
        self.snapshot = scan_local_inputs(self.options, warned);
    }

    fn observe(
        &mut self,
        debounce: &mut Debounce,
        now: Duration,
        delay: Duration,
        warned: &mut BTreeSet<String>,
    ) {
        let snapshot = scan_local_inputs(self.options, warned);
        if self.snapshot != snapshot {
            debounce.arm(now, delay);
        }
        self.snapshot = snapshot;
    }
}

fn is_watched_local_path(root: InputRoot, rel: &str) -> bool {
    let name = root.as_str();
    semon_sessions::is_input_path(name, rel)
        || rel.strip_suffix(".zst").is_some_and(|plain| {
            plain.ends_with(".jsonl") && semon_sessions::is_input_path(name, plain)
        })
}

fn scan_local_inputs(options: &Options, warned: &mut BTreeSet<String>) -> LocalSnapshot {
    let mut scan = LocalScan {
        snapshot: LocalSnapshot::new(),
        remaining: LOCAL_SCAN_MAX_ENTRIES,
        warned,
    };
    let roots: [(InputRoot, &[&str]); 3] = [
        (InputRoot::Claude, &["projects"]),
        (InputRoot::Codex, &["sessions", "archived_sessions"]),
        (InputRoot::Copilot, &["session-state"]),
    ];
    'roots: for (root, subdirs) in roots {
        let home = root.home(options).components().as_path();
        if !scan.check_dir(home) {
            continue;
        }
        for &subdir in subdirs {
            let path = home.join(subdir);
            if scan.check_dir(&path) {
                // The top subdirectory is the first path component.
                scan.walk(root, &path, subdir, 2);
            }
            if scan.remaining == 0 {
                if scan.warned.insert("local-watch:entry-limit".to_owned()) {
                    eprintln!("local input watch reached its {LOCAL_SCAN_MAX_ENTRIES} entry limit");
                }
                break 'roots;
            }
        }
    }
    scan.snapshot
}

struct LocalScan<'a> {
    snapshot: LocalSnapshot,
    remaining: usize,
    warned: &'a mut BTreeSet<String>,
}

impl LocalScan<'_> {
    fn warn(&mut self, path: &Path, reason: impl std::fmt::Display) {
        if self
            .warned
            .insert(format!("local-watch:{}", path.display()))
        {
            eprintln!("local input watch skipped {}: {reason}", path.display());
        }
    }

    fn io_error(&mut self, path: &Path, error: io::Error) {
        if error.kind() != io::ErrorKind::NotFound {
            self.warn(path, error);
        }
    }

    fn check_dir(&mut self, path: &Path) -> bool {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => return true,
            Ok(metadata) if metadata.file_type().is_symlink() => self.warn(path, "symlink"),
            Ok(_) => self.warn(path, "expected a directory"),
            Err(error) => self.io_error(path, error),
        }
        false
    }

    fn walk(&mut self, root: InputRoot, dir: &Path, prefix: &str, depth: usize) {
        let mut entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => return self.io_error(dir, error),
        };
        while self.remaining > 0 {
            let Some(entry) = entries.next() else {
                break;
            };
            self.remaining -= 1;
            let (kind, entry) = match entry.and_then(|entry| Ok((entry.file_type()?, entry))) {
                Ok(found) => found,
                Err(error) => {
                    self.io_error(dir, error);
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if kind.is_dir() && depth < LOCAL_SCAN_MAX_DEPTH && !name.ends_with(".seal") {
                let rel = format!("{prefix}/{name}");
                if self.remaining > 0 {
                    self.walk(root, &entry.path(), &rel, depth + 1);
                }
            } else if kind.is_file() {
                let rel = format!("{prefix}/{name}");
                if is_watched_local_path(root, &rel) {
                    match FileStamp::read(&entry) {
                        Ok(Some(stamp)) => {
                            self.snapshot.insert((root as u8, rel), stamp);
                        }
                        Ok(None) => {}
                        Err(error) => self.io_error(&entry.path(), error),
                    }
                }
            }
        }
    }
}

fn read_wake(path: &Path) -> Option<WakeSignal> {
    let file = semon_sessions::open_read_only_input(path).ok()?;
    let mut bytes = Vec::new();
    file.take(129).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 128 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

struct Materialization<'a> {
    args: &'a MaterializeArgs,
    selection: ReceivedArgs,
    local: Options,
    root: PathBuf,
    machines: Option<ReceivedMachines>,
    antigravity_stamps: RefCell<BTreeMap<(String, String), FileStamp>>,
}

type PassStatus = (usize, bool, SkippedReceived);

impl Materialization<'_> {
    fn sources(&self) -> Result<Vec<ReceivedAnalyticsSource>, String> {
        match &self.machines {
            Some(machines) => machines
                .analytics_sources()
                .map_err(|error| format!("--machines {}: {error}", machines.dir().display())),
            None => Ok(Vec::new()),
        }
    }

    fn supervise(
        &self,
        options: &WatchOptions,
        stop: &Stop,
        progress: &mut WatchProgress,
    ) -> Result<(), String> {
        let started = Instant::now();
        let mut compaction = WatchCompactionGate {
            last_compaction: started,
        };
        let wake_path = self
            .machines
            .as_ref()
            .map(|machines| machines.dir().join(WAKE_FILE));
        let baseline = wake_path.as_deref().and_then(read_wake);
        let mut sessions = Debounce {
            last: baseline.map(|signal| (signal.epoch, signal.sessions)),
            due: None,
        };
        let mut t3 = Debounce {
            last: baseline.map(|signal| (signal.epoch, signal.t3)),
            due: None,
        };
        let observe_wake = |sessions: &mut Debounce, t3: &mut Debounce| {
            if let Some(signal) = wake_path.as_deref().and_then(read_wake) {
                let now = started.elapsed();
                sessions.observe((signal.epoch, signal.sessions), now, options.debounce);
                t3.observe((signal.epoch, signal.t3), now, options.debounce);
            }
        };
        let (mut next_sessions, mut next_t3, mut next_antigravity) =
            (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        let mut more_work = false;
        let mut local_watch = (!self.selection.no_local).then(|| LocalWatch::new(&self.local));
        let mut next_local_scan = Duration::ZERO;
        let retirement = RetirementDeadline::new(SystemClock.now_ms());
        let mut warned = BTreeSet::new();
        let mut last_status = None;
        let price_path = semon_sessions::pricing::cache_path();
        let manifest_path = self.root.join("analytics/manifest.json");
        let mut price_stamp = None;
        let mut sweep_started = 0;
        let mut sweep_clean = true;
        #[cfg(feature = "asi-query")]
        let publisher = report_publisher(
            self.local.cache.clone(),
            self.machines
                .as_ref()
                .map(|machines| machines.dir().to_owned()),
        )?;
        #[cfg(feature = "asi-query")]
        let mut schedules = Publication::ALL.map(|_| PublicationSchedule::default());

        while !stop.is_stopped() {
            progress.notifier.watchdog("checking inputs");
            let price_file = fs::metadata(&price_path).and_then(FileStamp::from_metadata);
            match price_file {
                Ok(Some(stamp)) if price_stamp.as_ref() != Some(&stamp) => {
                    let published = semon_sessions::pricing::reload_cache(&price_path)
                        .map_err(semon_asi::Error::from)
                        .and_then(|()| {
                            // On a cold start, the first materialization binds the store
                            // to its native producer and publishes the loaded rates.
                            if manifest_path.try_exists()? {
                                publish_prices(&self.root, self.args.lock_wait, None).map(drop)
                            } else {
                                Ok(())
                            }
                        });
                    match published {
                        Ok(()) => {
                            price_stamp = Some(stamp);
                            // The catalog can advance the manifest independently
                            // of ingest. Qualify the new generation with a fresh sweep.
                            next_sessions = Duration::ZERO;
                        }
                        Err(semon_asi::Error::WriterBusy) => {}
                        Err(error) => {
                            eprintln!("semon analytics materialize: price update failed: {error}");
                            price_stamp = Some(stamp);
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => price_stamp = None,
                Ok(_) => {}
                Err(error) => {
                    if warned.insert(format!("pricing-cache:{error}")) {
                        eprintln!(
                            "semon analytics materialize: cannot inspect pricing cache: {error}"
                        );
                    }
                }
            }
            observe_wake(&mut sessions, &mut t3);
            let now = started.elapsed();
            if !more_work
                && now < next_sessions
                && now >= next_local_scan
                && let Some(watch) = &mut local_watch
            {
                watch.observe(&mut sessions, now, options.debounce, &mut warned);
                next_local_scan = started.elapsed().saturating_add(options.local_scan);
            }
            let now = started.elapsed();
            let sessions_due = sessions.poll_due(now, next_sessions);
            let mut complete_at = None;
            let ran_sessions = sessions_due || more_work;
            if ran_sessions {
                if sessions_due {
                    sessions.due = None;
                }
                progress.before_work(stop, "materializing sessions");
                if stop.is_stopped() {
                    break;
                }
                // Keep this baseline until all batches in the sweep finish.
                if !more_work {
                    sweep_started = SystemClock.now_ms();
                    sweep_clean = true;
                    if let Some(watch) = &mut local_watch {
                        watch.refresh_baseline(&mut warned);
                    }
                }
                let baseline = partial_drain_baseline(&self.root);
                more_work = self.sessions(
                    stop,
                    Some(&retirement),
                    Some(progress),
                    Some(&mut compaction),
                    &mut warned,
                    &mut last_status,
                )?;
                if more_work {
                    record_partial_drain(&self.root, baseline, stop);
                }
                sweep_clean &= last_status
                    .as_ref()
                    .is_some_and(|(_, _, skipped)| skipped.is_empty());
                if !more_work && sweep_clean {
                    complete_at = Some(sweep_started);
                }
                if !more_work
                    && !stop.is_stopped()
                    && let Some(watch) = &mut local_watch
                {
                    watch.observe(
                        &mut sessions,
                        started.elapsed(),
                        options.debounce,
                        &mut warned,
                    );
                    next_local_scan = started.elapsed().saturating_add(options.local_scan);
                }
                // Poll all origins even without a wake, including receipt-only
                // changes that leave the native Index revision unchanged.
                next_sessions = started.elapsed().saturating_add(options.poll);
                // The pass only covers inputs discovered before or during it.
                // A newer notification gets its own window.
                observe_wake(&mut sessions, &mut t3);
            }

            let now = started.elapsed();
            if let Some(path) = &self.args.t3_db
                && (now >= next_t3 || t3.is_due(now))
            {
                let received_only = now < next_t3;
                t3.due = None;
                progress.before_work(stop, "materializing T3 telemetry");
                if stop.is_stopped() {
                    break;
                }
                if !self.materialize_received_t3(path, received_only, stop, Some(progress))? {
                    sweep_clean = false;
                    complete_at = None;
                } else {
                    requalify_after_telemetry(&mut next_sessions, complete_at, more_work);
                }
                if !received_only {
                    next_t3 = started.elapsed().saturating_add(options.t3_interval);
                }
                observe_wake(&mut sessions, &mut t3);
            }

            if let Some(sources) = &self.args.managed_antigravity
                && !self.selection.no_local
                && started.elapsed() >= next_antigravity
            {
                let control = work_control(
                    stop,
                    Some(progress),
                    "materializing managed Antigravity".into(),
                );
                if stop.is_stopped() {
                    break;
                }
                self.materialize_antigravity(sources, stop, control)?;
                requalify_after_telemetry(&mut next_sessions, complete_at, more_work);
                progress
                    .notifier
                    .watchdog_force("managed Antigravity finished");
                next_antigravity = started
                    .elapsed()
                    .saturating_add(options.antigravity_interval);
                observe_wake(&mut sessions, &mut t3);
            }

            let watermark = record_watermark(
                &self.root,
                self.args.lock_wait,
                || {
                    progress.notifier.watchdog("recording watermark");
                    stop.is_stopped()
                },
                complete_at,
            );
            let watermark_deferred = match watermark {
                Ok(()) => false,
                Err(semon_asi::Error::WriterBusy) => {
                    // Qualify the current generation with a fresh sweep on retry.
                    let retry = started.elapsed().saturating_add(Duration::from_secs(5));
                    next_sessions = next_sessions.min(retry);
                    true
                }
                Err(error) => return Err(format!("recording materialization watermark: {error}")),
            };
            #[cfg(feature = "asi-query")]
            if !watermark_deferred && next_sessions != Duration::ZERO {
                // Refresh even when the data generation is unchanged. In particular,
                // the lane series can change when only the publisher's lane map changes.
                for (report, schedule) in Publication::ALL.into_iter().zip(&mut schedules) {
                    let hour = report.hour(SystemClock.now_ms());
                    if (matches!(report, Publication::ContextAlerts) && more_work)
                        || !schedule.due(started.elapsed(), hour)
                    {
                        continue;
                    }
                    let label = report.label();
                    // Let the schedules retry contention without blocking input checks.
                    let result =
                        report.publish(&publisher, &self.root, Duration::ZERO, stop, || {
                            progress.before_work(stop, &format!("publishing {label} snapshots"));
                            !stop.is_stopped()
                        });
                    let after_publish = started.elapsed();
                    let published = match result {
                        Ok(published) => published,
                        Err(error) => {
                            eprintln!(
                                "semon analytics materialize: {label} publication failed: {error}"
                            );
                            false
                        }
                    };
                    schedule.record(
                        after_publish,
                        hour,
                        published || matches!(report, Publication::SpendLaneDaily),
                    );
                }
            }
            #[cfg(feature = "asi-query")]
            publisher.retire_workers();
            if ran_sessions && !watermark_deferred && !stop.is_stopped() {
                progress.notifier.watchdog_force("sessions finished");
            }

            let now = started.elapsed();
            let ready = more_work
                || sessions.poll_due(now, next_sessions)
                || (self.args.t3_db.is_some() && t3.is_due(now));
            if !ready && stop.sleep(Duration::from_secs(1)) {
                break;
            }
        }
        Ok(())
    }

    fn sessions(
        &self,
        stop: &Stop,
        retirement: Option<&RetirementDeadline>,
        mut progress: Option<&mut WatchProgress>,
        compaction: Option<&mut WatchCompactionGate>,
        warned: &mut BTreeSet<String>,
        last_status: &mut Option<PassStatus>,
    ) -> Result<bool, String> {
        let Self {
            args,
            root,
            local,
            selection,
            ..
        } = self;
        let started = Instant::now();
        let sources = self.sources()?;
        let (targets, mut skipped) = targets_for_pass(&sources, selection, local, root, warned)?;
        let mut work = PassWork {
            preflight: started.elapsed(),
            selected_targets: targets.len(),
            ..Default::default()
        };
        let (batches, more_work, last_served) = drain_targets(
            targets,
            DrainOptions {
                args,
                root,
                stop,
                started,
                retirement,
                progress: progress.as_deref_mut(),
                antigravity_stamps: &mut self.antigravity_stamps.borrow_mut(),
                work: &mut work,
            },
            &mut skipped,
            warned,
        )?;
        if stop.is_stopped() {
            return Ok(false);
        }
        retire_received_if_due(root, stop, retirement);
        if self.machines.is_some() {
            let lock =
                WriterLock::acquire_with_wait_until(root, args.lock_wait, || stop.is_stopped())
                    .map_err(|error| {
                        if matches!(error, semon_asi::Error::WriterBusy) {
                            semon_sessions::analytics::Error {
                                kind: semon_sessions::analytics::ErrorKind::WriterBusy,
                                stage: semon_sessions::analytics::Stage::Ownership,
                            }
                            .to_string()
                        } else {
                            error.to_string()
                        }
                    })?;
            let write_metadata = |lock: &WriterLock| {
                if let Some(key) = last_served {
                    lock.write_received_rotation(key)
                        .map_err(|error| format!("writing received rotation: {error}"))?;
                }
                lock.write_received_status(&skipped)
                    .map_err(|error| format!("writing received-status.json: {error}"))
            };
            let time_left = || {
                !stop.is_stopped()
                    && args
                        .max_wall_time
                        .is_none_or(|limit| started.elapsed() < limit)
            };
            // Retire before writing receiver metadata so it can use the
            // freed space, even when no origin was selected.
            if args.watch.is_none()
                && time_left()
                && semon_asi::read_manifest(root)
                    .map_err(|error| error.to_string())?
                    .is_some()
            {
                let mut store = semon_asi::Store::open_with_lock(lock, semon_asi::SystemClock)
                    .map_err(|error| format!("analytics writer refused: {error}"))?;
                if time_left() {
                    store
                        .retire()
                        .map_err(|error| format!("analytics retirement: {error}"))?;
                }
                write_metadata(store.writer_lock())?;
                drop(store);
            } else {
                write_metadata(&lock)?;
            }
        }
        let can_compact = !stop.is_stopped()
            && args
                .max_wall_time
                .is_none_or(|limit| started.elapsed() < limit);
        if can_compact
            && let Some(elapsed) = compaction
                .as_ref()
                .and_then(|gate| gate.deferred_for(Instant::now(), more_work))
        {
            println!(
                "semon analytics materialize: compaction_deferred batches={batches} more_work=true since_last_compaction_secs={}",
                elapsed.as_secs()
            );
        } else if can_compact {
            let control = work_control(stop, progress, "compacting analytics partitions".into());
            // Keep ordinary maintenance on idle one-shots. Coalesce small
            // cold partitions during publication or periodic watch passes.
            let policy = if args.watch.is_none() && batches == 0 {
                semon_asi::CompactionPolicy {
                    cold_partition_max_files: usize::MAX,
                    ..Default::default()
                }
            } else {
                semon_asi::CompactionPolicy::default()
            };
            let cancelled = || {
                control.is_stopped()
                    || args
                        .max_wall_time
                        .is_some_and(|limit| started.elapsed() >= limit)
            };
            let compaction_started = Instant::now();
            let result = semon_asi::compact_off_lock(
                root,
                &SystemClock,
                &policy,
                args.lock_wait,
                cancelled,
                || control.tick(),
            );
            work.compaction = Some(compaction_started.elapsed());
            work.compaction_published = matches!(&result, Ok(Some(_)));
            if let Some(gate) = compaction {
                gate.record(Instant::now(), &result);
            }
            if let Err(error) = result
                && !matches!(error, semon_asi::Error::WriterBusy)
            {
                return Err(format!("analytics compaction: {error}"));
            }
        }
        if args.watch.is_some() {
            work.log(started.elapsed(), batches, more_work);
        }
        let status = (batches, more_work, skipped);
        if last_status.as_ref() != Some(&status) {
            let progress = if more_work {
                format!("partial batches={batches} more_work=true")
            } else if batches > 0 {
                format!("complete batches={batches} more_work=false")
            } else {
                "idle more_work=false".to_owned()
            };
            let skipped = &status.2;
            let names = if skipped.is_empty() {
                String::new()
            } else {
                let labels: Vec<_> = skipped.iter().map(|(_, label)| label.as_str()).collect();
                format!(" ({})", labels.join(", "))
            };
            println!(
                "analytics materialized: store={} status={progress} skipped={}{names}",
                root.display(),
                skipped.len()
            );
            *last_status = Some(status);
        }
        Ok(more_work)
    }

    fn materialize_antigravity(
        &self,
        sources: &semon_sessions::ManagedAntigravitySources,
        stop: &Stop,
        control: ProgressControl,
    ) -> Result<(), String> {
        let index = semon_sessions::analytics_index_path(&self.local.cache);
        let initialized = semon_sessions::analytics::initialize_shared(
            &index,
            &self.root,
            self.args.lock_wait,
            || stop.is_stopped(),
        )
        .map_err(|error| format!("managed Antigravity: {error}"))?;
        let namespace = initialized.binding.namespace;
        let mut config = AnalyticsWriterConfig::new(namespace.clone(), index, &self.root);
        config.machine_display_name = semon_sessions::observed_local_hostname(&self.local);
        let mut identity = semon_sessions::local_analytics_identity(&self.local);
        identity.analytics_namespace = Some(namespace.clone());
        config.origin_identity = Some(identity);
        config.control = control;
        let generation = initialized
            .owner
            .materialize_managed_antigravity(&config, sources)?;
        println!("managed Antigravity materialized: namespace={namespace} generation={generation}");
        Ok(())
    }
}

fn retire_received_if_due(
    root: &Path,
    stop: &semon_push::Stop,
    retirement: Option<&RetirementDeadline>,
) {
    if let Some(deadline) = retirement
        && !stop.is_stopped()
        && deadline.is_due(SystemClock.now_ms())
    {
        if let Err(error) = retire_received_store(root) {
            eprintln!("analytics retirement: {error}");
        }
        deadline.advance(SystemClock.now_ms());
    }
}

fn retire_received_store(root: &Path) -> semon_asi::Result<()> {
    let lock = WriterLock::acquire(root)?;
    if semon_asi::read_manifest(root)?.is_some() {
        let mut store = semon_asi::Store::open_with_lock(lock, semon_asi::SystemClock)?;
        store.retire()?;
    }
    Ok(())
}

fn outside_receiver(path: &Path, receiver: &Path) -> Result<(), String> {
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(resolved) if resolved.starts_with(receiver) => {
                return Err(format!(
                    "analytics path {} must be outside --machines DIR",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("analytics path {}: {error}", path.display())),
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Target<'a> {
    options: &'a Options,
    display_name: Option<String>,
    received: Option<&'a ReceivedAnalyticsSource>,
    identity: OriginIdentity,
}

impl<'a> Target<'a> {
    fn key(&self) -> &'a str {
        self.received.map_or("local", |source| source.id.as_str())
    }
}

type SkippedReceived = Vec<(String, String)>;

impl Materialization<'_> {
    fn materialize_received_t3(
        &self,
        local_db: &Path,
        received_only: bool,
        stop: &Stop,
        mut progress: Option<&mut WatchProgress>,
    ) -> Result<bool, String> {
        let local = &self.local;
        let root = &self.root;
        let sources = self.sources()?;
        let mut warned = BTreeSet::new();
        let no_local = self.selection.no_local || received_only;
        // Check local identity for mirrors even if local publication is disabled.
        let received = ReceivedArgs {
            no_local: false,
            ..self.selection.clone()
        };
        let (targets, mut skipped) =
            targets_for_pass(&sources, &received, local, root, &mut warned)?;
        let local_hostname = semon_sessions::observed_local_hostname(local);
        let local_key = local_hostname.as_deref().unwrap_or("localhost");
        let mut label_counts = BTreeMap::from([(local_key, 1)]);
        for source in targets.iter().filter_map(|target| target.received) {
            *label_counts
                .entry(received_display_label(source))
                .or_default() += 1;
        }
        for mut target in targets
            .into_iter()
            .filter(|target| !no_local || target.received.is_some())
        {
            let key = target.key();
            let control = work_control(
                stop,
                progress.as_deref_mut(),
                format!("materializing T3 telemetry machine={key}"),
            );
            if stop.is_stopped() {
                break;
            }
            let snapshot = if let Some(source) = target.received {
                let label = received_display_label(source);
                if label_counts[label] > 1 {
                    skip_received(
                        source,
                        "its display label is shared by another T3 source",
                        &mut skipped,
                        &mut warned,
                    );
                    continue;
                }
                match read_received_t3(source) {
                    Ok(Some(payload)) => Some((label, payload.snapshot)),
                    Ok(None) => continue,
                    Err(error) => {
                        skip_received(
                            source,
                            &format!("invalid T3 telemetry: {error}"),
                            &mut skipped,
                            &mut warned,
                        );
                        continue;
                    }
                }
            } else {
                None
            };

            let index = semon_sessions::analytics_index_path(&target.options.cache);
            let initialized = semon_sessions::analytics::initialize_shared(
                &index,
                root,
                self.args.lock_wait,
                || stop.is_stopped(),
            )
            .map_err(|error| format!("machine {key}: {error}"))?;
            let namespace = initialized.binding.namespace;
            if let Some(source) = target.received {
                if let Some(manifest) =
                    semon_asi::read_manifest(root).map_err(|error| error.to_string())?
                    && let Err(error) =
                        manifest.check_origin_identity(Some(&namespace), &target.identity)
                {
                    skip_received(source, &error.to_string(), &mut skipped, &mut warned);
                    continue;
                }
            } else {
                target.identity.analytics_namespace = Some(namespace.clone());
            }
            let mut config = AnalyticsWriterConfig::new(namespace, index, root);
            config.origin_identity = Some(target.identity);
            config.control = control;
            let generation = match snapshot {
                Some((label, snapshot)) => initialized
                    .owner
                    .materialize_t3_snapshot(&config, label, snapshot),
                None => initialized.owner.materialize_t3(&config, local, local_db),
            }
            .map_err(|error| format!("machine {key}: {error}"))?;
            println!("T3 telemetry materialized: machine={key} generation={generation}");
            if let Some(progress) = progress.as_deref_mut() {
                progress
                    .notifier
                    .watchdog_force(&format!("T3 telemetry finished machine={key}"));
            }
        }
        Ok(skipped.is_empty())
    }
}

#[cfg(feature = "asi-query")]
pub(crate) fn received_report_snapshots(
    machines: &Path,
    cache: &Path,
    manifest: &semon_asi::Manifest,
    snapshots_cache: &crate::analytics_t3_snapshots::SnapshotCache,
) -> Result<crate::analytics_t3_snapshots::Snapshots, String> {
    let local = Options {
        cache: cache.to_owned(),
        ..Options::default()
    };
    let machines = ReceivedMachines::new(machines, &local);
    let sources = machines
        .analytics_sources()
        .map_err(|error| error.to_string())?;
    let args = ReceivedArgs {
        dir: machines.dir().to_owned(),
        no_local: false,
        exclude: vec![],
    };
    let (targets, _) = targets_for_manifest(
        &sources,
        &args,
        &local,
        Some(manifest),
        &mut BTreeSet::new(),
    )?;
    let mut counts = BTreeMap::new();
    let sources: Vec<_> = targets
        .iter()
        .filter_map(|target| target.received)
        .map(|source| {
            let host = crate::analytics_t3_snapshots::normalize(received_display_label(source));
            *counts.entry(host.clone()).or_insert(0) += 1;
            (host, source)
        })
        .collect();
    let local_host = crate::analytics_t3_snapshots::local_host();
    Ok(sources
        .into_iter()
        .filter(|(host, _)| host != &local_host && counts[host] == 1)
        .filter_map(|(host, source)| {
            let snapshot = snapshots_cache
                .load(&source.t3_telemetry_path(), |file| {
                    decode_received_t3(file)
                        .map(|payload| payload.snapshot)
                        .map_err(io::Error::other)
                })
                .ok()??;
            Some((host, snapshot))
        })
        .collect())
}

fn read_received_t3(source: &ReceivedAnalyticsSource) -> Result<Option<T3TelemetryPush>, String> {
    let path = source.t3_telemetry_path();
    let file = match semon_sessions::open_read_only_input(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    decode_received_t3(&file).map(Some)
}

fn decode_received_t3(file: &std::fs::File) -> Result<T3TelemetryPush, String> {
    if file.metadata().map_err(|error| error.to_string())?.len() > MAX_BODY_BYTES as u64 {
        return Err("file exceeds 6 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err("file exceeds 6 MiB".into());
    }
    let payload: T3TelemetryPush =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    payload.validate()?;
    Ok(payload)
}

fn received_display_label(source: &ReceivedAnalyticsSource) -> &str {
    source
        .owner_name
        .as_deref()
        .or(source.hostname.as_deref())
        .unwrap_or(&source.id)
}

fn skip_received(
    source: &ReceivedAnalyticsSource,
    reason: &str,
    skipped: &mut SkippedReceived,
    warned: &mut BTreeSet<String>,
) {
    let raw = received_display_label(source);
    let label = if raw.contains(['/', '\\']) {
        "unknown"
    } else {
        raw
    };
    skipped.push((source.id.clone(), label.to_owned()));
    if warned.insert(format!("{}:{reason}", source.id)) {
        eprintln!(
            "semon analytics materialize: skipping received machine {} because {reason}",
            source.id
        );
    }
}

fn targets_for_pass<'a>(
    sources: &'a [ReceivedAnalyticsSource],
    received: &ReceivedArgs,
    local: &'a Options,
    root: &Path,
    warned: &mut BTreeSet<String>,
) -> Result<(Vec<Target<'a>>, SkippedReceived), String> {
    let manifest =
        semon_sessions::analytics::qualify_shared(root).map_err(|error| error.to_string())?;
    targets_for_manifest(sources, received, local, manifest.as_ref(), warned)
}

fn targets_for_manifest<'a>(
    sources: &'a [ReceivedAnalyticsSource],
    received: &ReceivedArgs,
    local: &'a Options,
    manifest: Option<&semon_asi::Manifest>,
    warned: &mut BTreeSet<String>,
) -> Result<(Vec<Target<'a>>, SkippedReceived), String> {
    let local_origin =
        (!received.no_local).then(|| semon_sessions::local_analytics_identity(local));
    let local_identity = local_origin
        .as_ref()
        .and_then(OriginIdentity::machine_identity);
    let local_namespace = local_origin
        .as_ref()
        .and_then(|origin| origin.analytics_namespace.clone());
    let mut targets = Vec::new();
    let mut skipped = SkippedReceived::default();
    if let Some(identity) = local_origin {
        if let Some(manifest) = manifest {
            manifest
                .check_origin_identity(identity.analytics_namespace.as_deref(), &identity)
                .map_err(|error| error.to_string())?;
        }
        targets.push(Target {
            options: local,
            display_name: semon_sessions::observed_local_hostname(local),
            received: None,
            identity,
        });
    }
    let mut mirrors = Vec::new();
    let mut candidates = Vec::new();
    for source in sources {
        if received
            .exclude
            .iter()
            .any(|name| matches_name(source, name))
        {
            continue;
        }
        let Some((origin, identity)) = source
            .origin_identity
            .as_ref()
            .and_then(|origin| origin.machine_identity().map(|identity| (origin, identity)))
        else {
            skip_received(
                source,
                "facts.json is missing, unreadable, or lacks a valid stable machine identity; refresh it with semon push",
                &mut skipped,
                warned,
            );
            continue;
        };
        let published = manifest.is_some_and(|manifest| {
            manifest
                .origin_identities
                .values()
                .any(|published| published.enrollment_id.as_deref() == Some(source.id.as_str()))
        });
        let local_claim = local_identity
            .as_ref()
            .is_some_and(|local| local.matches(&identity));
        let host_id_conflict = local_identity
            .as_ref()
            .is_some_and(|local| local.host_conflicts(&identity));
        let local_mirror = !published && local_claim && !host_id_conflict;
        if let Some(manifest) = manifest {
            let check = if local_mirror {
                manifest.check_local_mirror_identity(local_namespace.as_deref(), origin)
            } else {
                manifest.check_origin_identity(None, origin)
            };
            if let Err(error) = check {
                skip_received(source, &error.to_string(), &mut skipped, warned);
                continue;
            }
        }
        if local_claim && !local_mirror {
            skip_received(
                source,
                "its stable identity conflicts with the local machine",
                &mut skipped,
                warned,
            );
            continue;
        }
        if local_mirror {
            mirrors.push((source, identity));
            continue;
        }
        let target = Target {
            options: &source.options,
            display_name: Some(received_display_label(source).to_owned()),
            received: Some(source),
            identity: origin.clone(),
        };
        if published {
            targets.push(target);
        } else {
            candidates.push((source, identity, target));
        }
    }
    // A published target may have gained an identifier since the last manifest.
    // Refuse its unpublished duplicates before they can block other claimants.
    let mut conflicts_with_published =
        |source: &ReceivedAnalyticsSource, identity: &MachineIdentity| {
            let Some(target) = targets.iter().find(|target| {
                target.received.is_some()
                    && target
                        .identity
                        .machine_identity()
                        .is_some_and(|published| identity.matches(&published))
            }) else {
                return false;
            };
            skip_received(
                source,
                &format!(
                    "enrollment {} already owns a published origin with that stable machine identity",
                    target.key()
                ),
                &mut skipped,
                warned,
            );
            true
        };
    mirrors.retain(|(source, identity)| !conflicts_with_published(source, identity));
    candidates.retain(|(source, identity, _)| !conflicts_with_published(source, identity));

    // Cross-check the remaining unpublished enrollments. Either
    // claimant could be a clone, so refuse both until the operator excludes one.
    for (source, identity) in &mirrors {
        if let Some((other, ..)) = candidates.iter().find(|(other, other_identity, _)| {
            other.id != source.id && identity.matches(other_identity)
        }) {
            skip_received(
                source,
                &format!(
                    "enrollment {} claims the same stable machine identity; retry with --exclude-machine <ID> for one copy",
                    other.id
                ),
                &mut skipped,
                warned,
            );
        } else if warned.insert(format!("mirror:{}", source.id)) {
            eprintln!(
                "semon analytics materialize: skipping received machine {} because its stable identity matches the local machine",
                source.id
            );
        }
    }
    for (source, identity, target) in &candidates {
        if let Some((other, ..)) = candidates.iter().find(|(other, other_identity, _)| {
            other.id != source.id && identity.matches(other_identity)
        }) {
            skip_received(
                source,
                &format!(
                    "enrollment {} claims the same stable machine identity; retry with --exclude-machine <ID> for one copy",
                    other.id
                ),
                &mut skipped,
                warned,
            );
            continue;
        }
        if let Some((other, _)) = mirrors.iter().find(|(other, other_identity)| {
            other.id != source.id && identity.matches(other_identity)
        }) {
            skip_received(
                source,
                &format!(
                    "enrollment {} claims the same stable machine identity; retry with --exclude-machine <ID> for one copy",
                    other.id
                ),
                &mut skipped,
                warned,
            );
            continue;
        }
        targets.push(target.clone());
    }
    Ok((targets, skipped))
}

#[derive(Default)]
struct PassWork {
    preflight: Duration,
    selected_targets: usize,
    qualification: Duration,
    qualifications: usize,
    writer_open: Duration,
    writers_opened: usize,
    writer_open_rollups: RollupWork,
    admissions: usize,
    admission: WarehouseAdmissionWork,
    publish: Duration,
    session_publish: SessionPublishWork,
    compaction: Option<Duration>,
    compaction_published: bool,
}

impl PassWork {
    fn record_drain(&mut self, elapsed: Duration, admission: Option<WarehouseAdmissionWork>) {
        self.admissions += usize::from(admission.is_some());
        let admission = admission.unwrap_or_default();
        self.publish += elapsed.saturating_sub(admission.elapsed);
        self.admission.elapsed += admission.elapsed;
        self.admission.checks += admission.checks;
        self.admission.check_time += admission.check_time;
        self.admission.unchanged += admission.unchanged;
        self.admission.unchanged_check_time += admission.unchanged_check_time;
        self.admission.scans += admission.scans;
        self.admission.scan_time += admission.scan_time;
    }

    fn log(&self, elapsed: Duration, batches: usize, more_work: bool) {
        let admission = &self.admission;
        let startup_rollups = &self.writer_open_rollups;
        let rollups = &self.session_publish.rollups;
        println!(
            "semon analytics materialize: session_pass elapsed_ms={} batches={batches} more_work={more_work} \
             preflight_ms={} selected_targets={} qualification_ms={} qualifications={} writer_open_ms={} writers_opened={} \
             writer_open_rollup_ms={} writer_open_rollup_days={} writer_open_rollup_reused_fragments={} \
             writer_open_rollup_reused_fragment_ms={} writer_open_rollup_new_fragments={} writer_open_rollup_new_fragment_ms={} \
             admission_ms={} admissions={} admission_check_ms={} admission_checks={} admission_unchanged={} admission_unchanged_check_ms={} \
             admission_scan_ms={} admission_scans={} publish_ms={} input_read_ms={} input_changes={} \
             rollup_ms={} rollup_days={} rollup_reused_fragments={} rollup_reused_fragment_ms={} rollup_new_fragments={} rollup_new_fragment_ms={} \
             compaction_ms={} compaction_attempted={} compaction_published={}",
            elapsed.as_millis(),
            self.preflight.as_millis(),
            self.selected_targets,
            self.qualification.as_millis(),
            self.qualifications,
            self.writer_open.as_millis(),
            self.writers_opened,
            startup_rollups.elapsed.as_millis(),
            startup_rollups.days,
            startup_rollups.reused_fragments,
            startup_rollups.reused_fragment_time.as_millis(),
            startup_rollups.new_fragments,
            startup_rollups.new_fragment_time.as_millis(),
            admission.elapsed.as_millis(),
            self.admissions,
            admission.check_time.as_millis(),
            admission.checks,
            admission.unchanged,
            admission.unchanged_check_time.as_millis(),
            admission.scan_time.as_millis(),
            admission.scans,
            self.publish.as_millis(),
            self.session_publish.input_read_time.as_millis(),
            self.session_publish.input_changes,
            rollups.elapsed.as_millis(),
            rollups.days,
            rollups.reused_fragments,
            rollups.reused_fragment_time.as_millis(),
            rollups.new_fragments,
            rollups.new_fragment_time.as_millis(),
            self.compaction.unwrap_or_default().as_millis(),
            self.compaction.is_some(),
            self.compaction_published,
        );
    }
}

struct DrainOptions<'a> {
    args: &'a MaterializeArgs,
    root: &'a Path,
    stop: &'a semon_push::Stop,
    started: Instant,
    retirement: Option<&'a RetirementDeadline>,
    progress: Option<&'a mut WatchProgress>,
    antigravity_stamps: &'a mut BTreeMap<(String, String), FileStamp>,
    work: &'a mut PassWork,
}

fn drain_targets<'a>(
    mut targets: Vec<Target<'a>>,
    options: DrainOptions<'_>,
    skipped: &mut SkippedReceived,
    warned: &mut BTreeSet<String>,
) -> Result<(usize, bool, Option<&'a str>), String> {
    let DrainOptions {
        args,
        root,
        stop,
        started,
        retirement,
        mut progress,
        antigravity_stamps,
        work,
    } = options;
    let watch = args.watch.is_some();
    let max_batches = args.max_batches.filter(|_| !watch);
    let bounded_batches = watch || max_batches.is_some();
    let initial_origins = targets.len();
    let rotate = initial_origins > 1 && (bounded_batches || args.max_wall_time.is_some());
    if rotate {
        targets.sort_unstable_by_key(Target::key);
        if let Some(last_served) = semon_asi::store::read_received_rotation(root)
            .map_err(|error| format!("reading received rotation: {error}"))?
        {
            let next = targets.partition_point(|target| target.key() <= last_served.as_str());
            targets.rotate_left(next);
        }
    }
    let mut targets = VecDeque::from(targets);
    let mut batches = 0;
    let mut first = true;
    let mut last_served = None;
    let mut visited = 0;
    while (!watch || visited < initial_origins)
        && let Some(mut target) = targets.pop_front()
    {
        let max_wall_time = args
            .max_wall_time
            .map(|limit| limit.saturating_sub(started.elapsed()));
        if max_batches.is_some_and(|limit| batches >= limit.get())
            || (!first && max_wall_time == Some(Duration::ZERO))
        {
            return Ok((batches, true, last_served));
        }
        first = false;
        visited += usize::from(watch);
        let index = semon_sessions::analytics_index_path(&target.options.cache);
        let machine = target.key();
        let control = work_control(
            stop,
            progress.as_deref_mut(),
            format!("materializing sessions machine={machine}"),
        );
        if stop.is_stopped() {
            break;
        }
        retire_received_if_due(root, stop, retirement);
        let qualification_started = Instant::now();
        let initialized =
            semon_sessions::analytics::initialize_shared(&index, root, args.lock_wait, || {
                stop.is_stopped()
            })
            .map_err(|error| format!("machine {machine}: {error}"))?;
        work.qualification += qualification_started.elapsed();
        work.qualifications += 1;
        let namespace = initialized.binding.namespace;
        if let Some(source) = target.received {
            // The preflight snapshot may predate another writer's publication.
            // Check again with exclusive ownership before syncing facts.
            if let Some(manifest) =
                semon_asi::read_manifest(root).map_err(|error| error.to_string())?
                && let Err(error) =
                    manifest.check_origin_identity(Some(&namespace), &target.identity)
            {
                skip_received(source, &error.to_string(), skipped, warned);
                continue;
            }
            source
                .sync_analytics_facts()
                .map_err(|error| format!("machine {machine} facts: {error}"))?;
        } else {
            target.identity.analytics_namespace = Some(namespace.clone());
        }
        let mut config = AnalyticsWriterConfig::new(namespace.clone(), index, root);
        config.storage_namespace = machine.to_owned();
        config.machine_display_name = target.display_name.clone();
        config.origin_identity = Some(target.identity.clone());
        config.magpie_cache_receipts = target
            .received
            .map(ReceivedAnalyticsSource::magpie_cache_receipts_path);
        config.input_budget = args.input_budget;
        config.control = control.clone();
        config.compact_after_publish = false;
        // A bounded pass gives each origin one batch before returning to an
        // unfinished origin. The global budget counts only input batches.
        config.max_batches = bounded_batches.then_some(NonZeroUsize::MIN);
        config.max_wall_time = args
            .max_wall_time
            .map(|limit| limit.saturating_sub(started.elapsed()));
        config.interval = Duration::ZERO;
        config.retirement = retirement.map_or(RetirementSchedule::BeforeCompaction, |deadline| {
            RetirementSchedule::ReceiverWatch(deadline.clone())
        });
        let mut next_stamp = None;
        if let Some(source) = target.received
            && let Some(sender) = target.identity.analytics_namespace.as_deref()
        {
            let key = (source.id.clone(), sender.to_owned());
            let snapshot = (|| {
                let Some(path) = source.antigravity_telemetry_path()? else {
                    return Ok::<_, io::Error>(None);
                };
                let Some(stamp) = FileStamp::from_metadata(fs::symlink_metadata(&path)?)? else {
                    return Ok(None);
                };
                if antigravity_stamps.get(&key) == Some(&stamp) {
                    return Ok(None);
                }
                source
                    .read_antigravity_telemetry(&path, &config.namespace, &control)
                    .map(|rows| Some((stamp, rows)))
            })();
            match snapshot {
                Ok(Some((stamp, rows))) => {
                    config.received_antigravity = Some(rows);
                    next_stamp = Some((key, stamp));
                }
                Ok(None) => {}
                Err(_) if stop.is_stopped() => break,
                Err(error) => {
                    skip_received(
                        source,
                        &format!("invalid Antigravity telemetry: {error}"),
                        skipped,
                        warned,
                    );
                }
            }
        }
        let open_started = Instant::now();
        let writer = initialized
            .owner
            .start_warehouse(config, target.options.clone())?;
        work.writer_open += open_started.elapsed();
        work.writers_opened += 1;
        work.writer_open_rollups += writer.startup_rollup_work();
        if let Some((key, stamp)) = next_stamp {
            antigravity_stamps.insert(key, stamp);
        }
        let drain_started = Instant::now();
        let result = drain_warehouse(&writer, target.options, machine, stop, &control, watch);
        let drain_elapsed = drain_started.elapsed();
        let committed = writer.committed_batches();
        work.session_publish += writer.session_publish_work();
        batches += committed;
        writer.stop_and_join();
        let (partial, admission) = result.map_err(|error| format!("machine {machine}: {error}"))?;
        work.record_drain(drain_elapsed, admission);
        if partial.is_some() {
            targets.push_back(target);
        }
        if rotate {
            last_served = Some(machine);
        }
    }
    if watch && !targets.is_empty() && !stop.is_stopped() {
        return Ok((batches, true, last_served));
    }
    Ok((batches, false, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_compaction_defers_only_while_work_remains_before_the_deadline() {
        let started = Instant::now();
        let gate = WatchCompactionGate {
            last_compaction: started,
        };
        let before_deadline = WATCH_COMPACTION_DEFER_MAX - Duration::from_secs(1);
        assert_eq!(
            gate.deferred_for(started + before_deadline, true),
            Some(before_deadline)
        );
        assert_eq!(gate.deferred_for(started + before_deadline, false), None);
        assert_eq!(
            gate.deferred_for(started + WATCH_COMPACTION_DEFER_MAX, true),
            None
        );
    }

    #[test]
    fn watch_compaction_restarts_the_window_only_after_success() {
        let started = Instant::now();
        let mut gate = WatchCompactionGate {
            last_compaction: started,
        };
        let deadline = started + WATCH_COMPACTION_DEFER_MAX;
        gate.record(deadline, &Err(semon_asi::Error::WriterBusy));
        assert_eq!(gate.deferred_for(deadline, true), None);

        gate.record(deadline, &Ok(None));
        assert_eq!(gate.deferred_for(deadline, true), Some(Duration::ZERO));
        assert_eq!(
            gate.deferred_for(deadline + WATCH_COMPACTION_DEFER_MAX, true),
            None
        );
    }

    #[test]
    fn standalone_telemetry_makes_the_session_poll_ready_immediately() {
        let sessions = Debounce {
            last: None,
            due: None,
        };
        let now = Duration::from_secs(60);
        let mut next_sessions = Duration::from_secs(300);
        assert!(!sessions.poll_due(now, next_sessions));

        requalify_after_telemetry(&mut next_sessions, None, false);
        assert!(sessions.poll_due(now, next_sessions));
    }

    #[cfg(feature = "asi-query")]
    #[test]
    fn spend_schedule_coalesces_periodic_publication_and_utc_rollover() {
        let mut schedule = PublicationSchedule::default();
        let hour = |time| Publication::Spend.hour(time);
        let midnight = 86_400_000;
        assert!(schedule.due(Duration::ZERO, hour(midnight - 60_000)));
        schedule.record(Duration::ZERO, hour(midnight - 60_000), true);
        assert!(!schedule.due(Duration::from_secs(30), hour(midnight - 30_000)));
        assert!(schedule.due(Duration::from_secs(60), hour(midnight)));
        schedule.record(Duration::from_secs(60), hour(midnight), true);
        assert!(!schedule.due(Duration::from_secs(300), hour(midnight + 240_000)));
        assert!(schedule.due(Duration::from_secs(360), hour(midnight + 300_000)));
    }

    #[cfg(feature = "asi-query")]
    #[test]
    fn spend_schedule_backs_off_from_completion_and_preserves_render_hour() {
        let mut schedule = PublicationSchedule::default();
        let hour = |time| Publication::Spend.hour(time);
        let midnight = 86_400_000;
        let evaluated_at = midnight - 10_000;
        let after_publish = Duration::from_secs(20);

        schedule.record(after_publish, hour(evaluated_at), false);
        assert!(!schedule.due(after_publish, hour(midnight - 1)));
        assert!(!schedule.due(Duration::from_secs(24), hour(midnight - 1)));
        assert!(schedule.due(Duration::from_secs(25), hour(midnight - 1)));
        assert!(schedule.due(after_publish, hour(midnight)));
    }

    fn local_options(directory: &Path) -> Options {
        Options {
            claude_home: directory.join("claude"),
            codex_home: directory.join("codex"),
            copilot_home: directory.join("copilot"),
            ..Options::default()
        }
    }

    fn write_local_file(home: &Path, rel: &str) -> PathBuf {
        let path = home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{}\n").unwrap();
        path
    }

    #[test]
    fn local_watch_detects_new_appended_rotated_zst_and_sidecar_changes() {
        use std::io::Write;

        let directory = tempfile::tempdir().unwrap();
        let options = local_options(directory.path());
        let mut watch = LocalWatch::new(&options);
        let mut warned = BTreeSet::new();
        let mut debounce = Debounce {
            last: None,
            due: None,
        };
        watch.refresh_baseline(&mut warned);
        let mut check_change = |changed| {
            debounce.due = None;
            watch.observe(&mut debounce, Duration::ZERO, Duration::ZERO, &mut warned);
            assert_eq!(debounce.is_due(Duration::ZERO), changed);
        };

        for rel in [
            "sessions/2026/12/rollout.jsonl",
            "archived_sessions/rollout.jsonl",
        ] {
            let log = write_local_file(&options.codex_home, rel);
            check_change(true);
            fs::OpenOptions::new()
                .append(true)
                .open(&log)
                .unwrap()
                .write_all(b"{}\n")
                .unwrap();
            check_change(true);
            fs::rename(log, options.codex_home.join(format!("{rel}.zst"))).unwrap();
            check_change(true);
        }
        let sidecar = write_local_file(
            &options.claude_home,
            "projects/project/session/subagents/agent-a.meta.json",
        );
        check_change(true);
        fs::write(sidecar, b"{\"agentType\":\"reviewer\"}\n").unwrap();
        check_change(true);
        write_local_file(&options.copilot_home, "session-state/session/events.jsonl");
        check_change(true);

        for rel in [
            "sessions/rollout.jsonl.seal/segment.jsonl.zst",
            "sessions/.jsonl.zst",
            "sessions/notes.txt",
        ] {
            write_local_file(&options.codex_home, rel);
        }
        let pid = write_local_file(&options.claude_home, "sessions/123.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&pid, options.codex_home.join("sessions/link.jsonl")).unwrap();
            write_local_file(directory.path(), "outside/rollout.jsonl");
            symlink(
                directory.path().join("outside"),
                options.codex_home.join("sessions/link-dir"),
            )
            .unwrap();
        }
        check_change(false);
        fs::remove_file(pid).unwrap();
        check_change(false);
    }

    #[test]
    fn local_watch_debounce_is_non_starving_and_quiet_when_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let options = local_options(directory.path());
        let mut watch = LocalWatch::new(&options);
        let mut warned = BTreeSet::new();
        let mut debounce = Debounce {
            last: None,
            due: None,
        };
        let delay = Duration::from_secs(5);
        let log = write_local_file(&options.codex_home, "sessions/rollout.jsonl");
        watch.refresh_baseline(&mut warned);
        watch.observe(&mut debounce, Duration::ZERO, delay, &mut warned);
        assert_eq!(debounce.due, None);

        fs::write(&log, b"{\"new\":true}\n").unwrap();
        watch.observe(&mut debounce, Duration::from_secs(1), delay, &mut warned);
        fs::write(&log, b"{\"new\":false}\n").unwrap();
        watch.observe(&mut debounce, Duration::from_secs(5), delay, &mut warned);
        assert!(!debounce.is_due(Duration::from_secs(5)));
        assert!(debounce.is_due(Duration::from_secs(6)));

        debounce.due = None;
        watch.observe(&mut debounce, Duration::from_secs(10), delay, &mut warned);
        assert_eq!(debounce.due, None);
    }

    #[cfg(unix)]
    #[test]
    fn local_watch_fails_open_with_single_warning_on_unreadable_dir() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let options = local_options(directory.path());
        write_local_file(&options.codex_home, "sessions/hidden/rollout.jsonl");
        let blocked = options.codex_home.join("sessions/hidden");
        let original = fs::metadata(&blocked).unwrap().permissions();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&blocked).is_ok() {
            // Privileged test users can read directories with no permission bits.
            fs::set_permissions(&blocked, original).unwrap();
            return;
        }

        let mut watch = LocalWatch::new(&options);
        let mut warned = BTreeSet::new();
        let mut debounce = Debounce {
            last: None,
            due: None,
        };
        watch.refresh_baseline(&mut warned);
        let initial_warnings = warned.len();
        write_local_file(&options.codex_home, "archived_sessions/rollout.jsonl");
        watch.observe(&mut debounce, Duration::ZERO, Duration::ZERO, &mut warned);
        fs::set_permissions(&blocked, original).unwrap();

        assert_eq!(initial_warnings, 1);
        assert_eq!(warned.len(), 1);
        assert!(debounce.is_due(Duration::ZERO));
    }

    #[test]
    fn debounce_uses_the_first_observation_and_tracks_a_new_receiver_epoch() {
        let mut debounce = Debounce {
            last: None,
            due: None,
        };
        let delay = Duration::from_secs(60);
        debounce.observe((1, 0), Duration::ZERO, delay);
        assert_eq!(debounce.due, None);
        debounce.observe((1, 1), Duration::from_secs(1), delay);
        debounce.observe((1, 2), Duration::from_secs(59), delay);
        assert!(!debounce.is_due(Duration::from_secs(60)));
        assert!(debounce.is_due(Duration::from_secs(61)));

        debounce.due = None;
        debounce.observe((1, 2), Duration::from_secs(62), delay);
        assert_eq!(debounce.due, None);
        debounce.observe((2, 0), Duration::from_secs(63), delay);
        assert_eq!(debounce.due, None);
        debounce.observe((2, 1), Duration::from_secs(64), delay);
        debounce.observe((2, 2), Duration::from_secs(123), delay);
        assert!(!debounce.is_due(Duration::from_secs(123)));
        assert!(debounce.is_due(Duration::from_secs(124)));
    }
}
