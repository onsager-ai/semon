//! Disk publication and receiver cache for canonical spend reports.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use chrono::DateTime;
use semon_asi::store::MaterializeWatermark;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    analytics_api::FileStamp, analytics_magpie, analytics_spend::RouteInputs,
    analytics_spend_window::Window, asi_error,
};

const SCHEMA: &str = "semon-analytics-spend/v2";
const STALE_AFTER_SECONDS: i64 = 900;
// The envelope carries a rendered report and up to 2 MB of route evidence.
const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(300);

#[derive(Clone, Copy)]
pub(crate) enum Canonical {
    Today,
    Week,
    Month,
}

impl Canonical {
    pub(crate) const ALL: [Self; 3] = [Self::Today, Self::Week, Self::Month];

    fn request(self) -> (&'static str, &'static str) {
        match self {
            Self::Today => ("today", "hour"),
            Self::Week => ("7d", "day"),
            Self::Month => ("30d", "day"),
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::Today => "today-utc.json",
            Self::Week => "7d-utc.json",
            Self::Month => "30d-utc.json",
        }
    }

    pub(crate) fn window(self, evaluated_at: i64) -> Result<Window, Value> {
        let (range, granularity) = self.request();
        Window::parse(
            &BTreeMap::from([
                ("range".into(), range.into()),
                ("granularity".into(), granularity.into()),
            ]),
            evaluated_at,
        )
    }

    pub(crate) fn of(window: &Window) -> Option<Self> {
        let request = (window.range?, window.granularity());
        (window.tz == "UTC")
            .then(|| Self::ALL.into_iter().find(|key| key.request() == request))
            .flatten()
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Envelope<T = RouteInputs> {
    schema_version: u32,
    manifest_generation: u64,
    as_of: String,
    evaluated_at: String,
    generated_at: String,
    payload: Value,
    route_inputs: T,
}

impl<'a> Envelope<&'a RouteInputs> {
    pub(crate) fn new(
        watermark: &MaterializeWatermark,
        evaluated_at: &str,
        generated_at: &str,
        mut payload: Value,
        route_inputs: &'a RouteInputs,
    ) -> Self {
        payload["generated_at"] = json!(generated_at);
        payload["served_from"] = json!("published_snapshot");
        payload["refresh_interval_seconds"] = json!(REFRESH_INTERVAL.as_secs());
        analytics_magpie::Overlay::Absent("unconfigured").apply(&mut payload);
        let generated_at_ms = millis(generated_at).expect("render completion is a UTC timestamp");
        let payload = freshness(payload, generated_at_ms, watermark.as_of_ms);
        Self {
            schema_version: 1,
            manifest_generation: watermark.manifest_generation,
            as_of: watermark.as_of.clone(),
            evaluated_at: evaluated_at.into(),
            generated_at: generated_at.into(),
            payload,
            route_inputs,
        }
    }
}

fn millis(stamp: &str) -> Option<i64> {
    stamp.ends_with('Z').then_some(())?;
    Some(DateTime::parse_from_rfc3339(stamp).ok()?.timestamp_millis())
}

pub(crate) fn freshness(mut payload: Value, now: i64, as_of: i64) -> Value {
    let age = now.saturating_sub(as_of).max(0) / 1000;
    payload["snapshot_age_seconds"] = json!(age);
    payload["stale"] = json!(age > STALE_AFTER_SECONDS);
    payload["stale_after_seconds"] = json!(STALE_AFTER_SECONDS);
    payload
}

impl Envelope {
    fn as_of_ms(&self, key: Canonical) -> Option<i64> {
        let as_of = millis(&self.as_of)?;
        let evaluated_at = millis(&self.evaluated_at)?;
        let window = key.window(evaluated_at).ok()?;
        let (start, end) = window.bounds(as_of)?;
        let (range, granularity) = key.request();
        let body = &self.payload;
        if self.schema_version != 1
            || body["schema"] != SCHEMA
            || body["as_of"] != self.as_of
            || body["generated_at_utc"] != self.as_of
            || body["evaluated_at"] != self.evaluated_at
            || body["generated_at"] != self.generated_at
            || body["served_from"] != "published_snapshot"
            || body["refresh_interval_seconds"].as_u64() != Some(REFRESH_INTERVAL.as_secs())
            || body["window"]["range"] != range
            || body["window"]["granularity"] != granularity
            || body["window"]["tz"] != "UTC"
            || body["window"]["as_of"] != self.as_of
            || body["window"]["kind"] != "calendar"
            || body["window"]["start"] != start
            || body["window"]["end"] != end
            || !body["billing_headline"]["metered_cash"].is_object()
            || !body["billing_headline"]["subscription_list_equivalent"].is_array()
            || !body["digest"]["markdown_lines"].is_array()
            || !body["quota_headroom"].is_array()
            || !body["by_route"].is_array()
            || !body["hourly_attribution"].is_array()
        {
            return None;
        }
        for period in [
            "today",
            "prev_7d",
            "same_time_yesterday",
            "24h",
            "7d",
            "30d",
        ] {
            let window = &body["totals"][period]["window"];
            if window["as_of"] != self.as_of
                || millis(window["start"].as_str()?).is_none()
                || millis(window["end"].as_str()?).is_none()
            {
                return None;
            }
        }
        millis(&self.generated_at)?;
        Some(as_of)
    }
}

fn directory(root: &Path) -> PathBuf {
    root.join("analytics/published/spend")
}

fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => sync_dir(path.parent().expect("snapshot directory has a parent")),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// The caller holds the analytics writer lock. Stage every file before the
/// first rename so a failed render or temporary write leaves old files intact.
pub(crate) fn publish<'a>(
    root: &Path,
    envelopes: impl IntoIterator<Item = (Canonical, Envelope<&'a RouteInputs>)>,
) -> io::Result<()> {
    let dir = directory(root);
    private_dir(&root.join("analytics/published"))?;
    private_dir(&dir)?;
    let mut staged = Vec::new();
    for (key, envelope) in envelopes {
        let path = dir.join(key.file());
        let temporary = path.with_extension("json.tmp");
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let bytes = serde_json::to_vec(&envelope)?;
        if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "spend snapshot too large",
            ));
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        staged.push((temporary, path));
    }
    for (temporary, path) in staged {
        fs::rename(temporary, path)?;
    }
    sync_dir(&dir)
}

struct CachedSnapshot {
    stamp: FileStamp,
    as_of_ms: i64,
    payload: Arc<Value>,
    evaluated_at: chrono::NaiveDate,
    route_inputs: RouteInputs,
    overlaid: Mutex<Option<(Arc<analytics_magpie::Billing>, Arc<Value>)>>,
}

impl CachedSnapshot {
    fn render(&self, billing: &Arc<analytics_magpie::Billing>) -> Arc<Value> {
        if **billing == analytics_magpie::Billing::default() {
            return Arc::clone(&self.payload);
        }
        if let Ok(mut cached) = self.overlaid.lock() {
            if let Some((applied, payload)) = cached.as_ref()
                && Arc::ptr_eq(applied, billing)
            {
                return Arc::clone(payload);
            }
            let mut payload = (*self.payload).clone();
            self.route_inputs.apply(&mut payload, billing);
            let payload = Arc::new(payload);
            *cached = Some((Arc::clone(billing), Arc::clone(&payload)));
            return payload;
        }
        Arc::clone(&self.payload)
    }
}

#[derive(Default)]
pub(crate) struct PublishedSpend {
    snapshots: [Mutex<Option<Arc<CachedSnapshot>>>; 3],
    live_query: Mutex<()>,
}

impl PublishedSpend {
    pub(crate) fn live(&self) -> Result<MutexGuard<'_, ()>, Value> {
        self.live_query.try_lock().map_err(|_| {
            asi_error(
                "store_busy",
                "A live spend query is already running",
                "live_query",
            )
        })
    }

    pub(crate) fn serve(
        &self,
        root: &Path,
        key: Canonical,
        now: i64,
        magpie: &analytics_magpie::Cache,
    ) -> Result<Value, Value> {
        let snapshot = self.load(root, key)?;
        let (billing, _, overlay) = magpie.get_nonblocking(snapshot.evaluated_at);
        let mut payload = freshness((*snapshot.render(&billing)).clone(), now, snapshot.as_of_ms);
        overlay.apply(&mut payload);
        Ok(payload)
    }

    fn load(&self, root: &Path, key: Canonical) -> Result<Arc<CachedSnapshot>, Value> {
        let corrupt = || {
            asi_error(
                "internal_error",
                "Spend snapshot unreadable",
                "snapshot_corrupt",
            )
        };
        let mut slot = self.snapshots[key as usize].lock().map_err(|_| corrupt())?;
        let dir = directory(root);
        let path = dir.join(key.file());
        let read = || -> io::Result<Arc<CachedSnapshot>> {
            for dir in [
                &root.join("analytics"),
                &root.join("analytics/published"),
                &dir,
            ] {
                if !fs::symlink_metadata(dir)?.is_dir() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            let stamp = FileStamp::regular(&fs::symlink_metadata(&path)?)?;
            if let Some(snapshot) = slot.as_ref().filter(|snapshot| snapshot.stamp == stamp) {
                return Ok(Arc::clone(snapshot));
            }
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options.open(&path)?;
            let stamp = FileStamp::regular(&file.metadata()?)?;
            if stamp.len > MAX_SNAPSHOT_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut bytes = Vec::with_capacity(stamp.len as usize);
            file.take(MAX_SNAPSHOT_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let envelope: Envelope = serde_json::from_slice(&bytes)?;
            let as_of_ms = envelope.as_of_ms(key).ok_or(io::ErrorKind::InvalidData)?;
            let evaluated_at = millis(&envelope.evaluated_at)
                .and_then(DateTime::from_timestamp_millis)
                .ok_or(io::ErrorKind::InvalidData)?
                .date_naive();
            Ok(Arc::new(CachedSnapshot {
                stamp,
                as_of_ms,
                payload: Arc::new(envelope.payload),
                evaluated_at,
                route_inputs: envelope.route_inputs,
                overlaid: Mutex::default(),
            }))
        };
        match read() {
            Ok(snapshot) => {
                *slot = Some(Arc::clone(&snapshot));
                Ok(snapshot)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                slot.as_ref().cloned().ok_or_else(|| {
                    asi_error(
                        "not_materialized",
                        "Spend snapshot unavailable",
                        "snapshot_uninitialized",
                    )
                })
            }
            Err(error) => {
                eprintln!("semon receive: {}: {error}", key.file());
                slot.as_ref().cloned().ok_or_else(corrupt)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: &str = include_str!("../../../docs/reference/fixtures/spend-v2/today-utc.json");

    #[test]
    fn replaces_cached_envelopes_atomically_and_keeps_the_last_good_copy() {
        let root = tempfile::tempdir().unwrap();
        let dir = directory(root.path());
        let cache = PublishedSpend::default();
        let key = Canonical::Today;
        let error = || cache.load(root.path(), key).err().unwrap();
        assert_eq!(error()["error"]["detail"], "snapshot_uninitialized");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(key.file());
        fs::write(&path, TODAY).unwrap();

        let first = cache.load(root.path(), key).unwrap();
        let hit = cache.load(root.path(), key).unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        let replacement = TODAY.replace("2026-12-03T01:30:02.000Z", "2026-12-03T01:30:03.000Z");
        assert_eq!(replacement.len(), TODAY.len());
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, replacement).unwrap();
        fs::rename(temporary, &path).unwrap();
        let reloaded = cache.load(root.path(), key).unwrap();
        assert!(!Arc::ptr_eq(&first, &reloaded));
        assert_eq!(reloaded.as_of_ms, first.as_of_ms);

        fs::write(&path, "{").unwrap();
        let retained = cache.load(root.path(), key).unwrap();
        assert!(Arc::ptr_eq(&retained, &reloaded));
        let magpie = analytics_magpie::Cache::default();
        let held = cache.live().unwrap();
        let reply = cache
            .serve(root.path(), key, retained.as_of_ms + 901_001, &magpie)
            .unwrap();
        assert_eq!(reply["stale"], true);
        assert_eq!(reply["snapshot_age_seconds"], 901);
        assert_eq!(reply["generated_at"], "2026-12-03T01:30:03.000Z");
        assert_eq!(
            PublishedSpend::default()
                .load(root.path(), key)
                .err()
                .unwrap()["error"]["detail"],
            "snapshot_corrupt"
        );
        std::thread::scope(|scope| {
            let busy = scope.spawn(|| cache.live().err().unwrap()).join().unwrap();
            assert_eq!(busy["error"]["code"], "store_busy");
        });
        drop(held);
        assert!(cache.live().is_ok());
    }

    #[test]
    fn failed_staging_preserves_all_three_published_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = directory(root.path());
        fs::create_dir_all(&dir).unwrap();
        let envelope: Envelope = serde_json::from_str(TODAY).unwrap();
        for key in Canonical::ALL {
            fs::write(dir.join(key.file()), b"previous").unwrap();
        }
        fs::create_dir(dir.join("30d-utc.json.tmp")).unwrap();

        let envelopes = Canonical::ALL.map(|key| {
            (
                key,
                Envelope {
                    schema_version: envelope.schema_version,
                    manifest_generation: envelope.manifest_generation,
                    as_of: envelope.as_of.clone(),
                    evaluated_at: envelope.evaluated_at.clone(),
                    generated_at: envelope.generated_at.clone(),
                    payload: envelope.payload.clone(),
                    route_inputs: &envelope.route_inputs,
                },
            )
        });
        assert!(publish(root.path(), envelopes).is_err());
        for key in Canonical::ALL {
            assert_eq!(fs::read(dir.join(key.file())).unwrap(), b"previous");
        }
    }
}
