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
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json, value::RawValue};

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
pub(crate) struct Envelope<T = RouteInputs, P = Value> {
    schema_version: u32,
    manifest_generation: u64,
    as_of: String,
    evaluated_at: String,
    generated_at: String,
    payload: P,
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

fn age_seconds(now: i64, as_of: i64) -> i64 {
    now.saturating_sub(as_of).max(0) / 1000
}

pub(crate) fn freshness(mut payload: Value, now: i64, as_of: i64) -> Value {
    let age = age_seconds(now, as_of);
    payload["snapshot_age_seconds"] = json!(age);
    payload["stale"] = json!(age > STALE_AFTER_SECONDS);
    payload["stale_after_seconds"] = json!(STALE_AFTER_SECONDS);
    payload
}

type RawFields = BTreeMap<String, Box<RawValue>>;

#[derive(Deserialize)]
struct WindowBounds {
    as_of: String,
    start: String,
    end: String,
}

// Serde skips report rows and other fields that aren't needed for validation.
#[derive(Deserialize)]
struct SnapshotWindow {
    range: String,
    granularity: String,
    tz: String,
    kind: String,
    as_of: String,
    start: String,
    end: String,
}

#[derive(Deserialize)]
struct PeriodWindow<'a> {
    #[serde(borrow)]
    window: &'a RawValue,
}

#[derive(Deserialize)]
struct BillingHeadline<'a> {
    #[serde(borrow)]
    metered_cash: &'a RawValue,
    #[serde(borrow)]
    subscription_list_equivalent: &'a RawValue,
}

#[derive(Deserialize)]
struct Digest<'a> {
    #[serde(borrow)]
    markdown_lines: &'a RawValue,
}

// Serde also accepts positional arrays for derived structs. The snapshot
// contract requires named fields in JSON objects.
fn decode_object<'a, T: Deserialize<'a>>(raw: &'a str) -> Option<T> {
    raw.starts_with('{').then_some(())?;
    serde_json::from_str(raw).ok()
}

impl Envelope<RouteInputs, RawFields> {
    fn as_of_ms(&self, key: Canonical) -> Option<i64> {
        let as_of = millis(&self.as_of)?;
        let evaluated_at = millis(&self.evaluated_at)?;
        let window = key.window(evaluated_at).ok()?;
        let (start, end) = window.bounds(as_of)?;
        let (range, granularity) = key.request();
        let body = &self.payload;
        let raw = |key| body.get(key).map(|value| value.get());
        let string = |key| serde_json::from_str::<String>(raw(key)?).ok();
        let window: SnapshotWindow = decode_object(raw("window")?)?;
        let headline: BillingHeadline<'_> = decode_object(raw("billing_headline")?)?;
        let digest: Digest<'_> = decode_object(raw("digest")?)?;
        if self.schema_version != 1
            || string("schema")? != SCHEMA
            || string("as_of")? != self.as_of
            || string("generated_at_utc")? != self.as_of
            || string("evaluated_at")? != self.evaluated_at
            || string("generated_at")? != self.generated_at
            || string("served_from")? != "published_snapshot"
            || serde_json::from_str::<u64>(raw("refresh_interval_seconds")?).ok()?
                != REFRESH_INTERVAL.as_secs()
            || window.range != range
            || window.granularity != granularity
            || window.tz != "UTC"
            || window.as_of != self.as_of
            || window.kind != "calendar"
            || window.start != start
            || window.end != end
            || !headline.metered_cash.get().starts_with('{')
            || !headline.subscription_list_equivalent.get().starts_with('[')
            || !digest.markdown_lines.get().starts_with('[')
            || !raw("quota_headroom")?.starts_with('[')
            || !raw("by_route")?.starts_with('[')
            || !raw("hourly_attribution")?.starts_with('[')
        {
            return None;
        }
        let totals: BTreeMap<String, &RawValue> = serde_json::from_str(raw("totals")?).ok()?;
        for period in [
            "today",
            "prev_7d",
            "same_time_yesterday",
            "24h",
            "7d",
            "30d",
        ] {
            let period: PeriodWindow<'_> = decode_object(totals.get(period)?.get())?;
            let window: WindowBounds = decode_object(period.window.get())?;
            if window.as_of != self.as_of
                || millis(&window.start).is_none()
                || millis(&window.end).is_none()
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

const BILLING_FIELDS: [&str; 4] = ["billing_headline", "by_route", "digest", "quota_headroom"];
const DYNAMIC_FIELDS: [&str; 5] = [
    "snapshot_age_seconds",
    "stale",
    "stale_after_seconds",
    "overlay_as_of",
    "overlay_reason",
];

type OverlaidFields = Option<(Arc<analytics_magpie::Billing>, Arc<RawFields>)>;

struct CachedSnapshot {
    stamp: FileStamp,
    as_of_ms: i64,
    payload: RawFields,
    evaluated_at: chrono::NaiveDate,
    route_inputs: RouteInputs,
    overlaid: Mutex<OverlaidFields>,
}

impl CachedSnapshot {
    fn billing_fields(
        &self,
        billing: &Arc<analytics_magpie::Billing>,
    ) -> serde_json::Result<Option<Arc<RawFields>>> {
        let Ok(mut cached) = self.overlaid.lock() else {
            return Ok(None);
        };
        if **billing == analytics_magpie::Billing::default() {
            *cached = None;
            return Ok(None);
        }
        if let Some((applied, fields)) = cached.as_ref()
            && Arc::ptr_eq(applied, billing)
        {
            return Ok(Some(Arc::clone(fields)));
        }

        // Markdown reads coverage and derives top drivers from by_scope_model.
        // Only the fields changed by RouteInputs::apply have to be encoded again.
        let mut report = serde_json::Map::new();
        for key in [
            "billing_headline",
            "digest",
            "pricing_coverage",
            "by_scope_model",
        ] {
            if let Some(raw) = self.payload.get(key) {
                report.insert(key.into(), serde_json::from_str(raw.get())?);
            }
        }
        let mut report = Value::Object(report);
        self.route_inputs.apply(&mut report, billing);
        let fields = BILLING_FIELDS
            .into_iter()
            .map(|key| Ok((key.into(), serde_json::value::to_raw_value(&report[key])?)))
            .collect::<serde_json::Result<_>>()?;
        let fields = Arc::new(fields);
        *cached = Some((Arc::clone(billing), Arc::clone(&fields)));
        Ok(Some(fields))
    }

    fn render(
        &self,
        now: i64,
        billing: &Arc<analytics_magpie::Billing>,
        overlay: analytics_magpie::Overlay,
    ) -> serde_json::Result<Vec<u8>> {
        let fields = self.billing_fields(billing)?;
        serde_json::to_vec(&SnapshotResponse {
            payload: &self.payload,
            billing: fields.as_deref(),
            age: age_seconds(now, self.as_of_ms),
            overlay,
        })
    }
}

struct SnapshotResponse<'a> {
    payload: &'a RawFields,
    billing: Option<&'a RawFields>,
    age: i64,
    overlay: analytics_magpie::Overlay,
}

impl Serialize for SnapshotResponse<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.payload.len() + DYNAMIC_FIELDS.len()))?;
        for (key, raw) in self.payload {
            let value = self
                .billing
                .and_then(|fields| fields.get(key))
                .unwrap_or(raw);
            map.serialize_entry(key, value.as_ref())?;
        }
        let (as_of, reason) = self.overlay.fields();
        map.serialize_entry("snapshot_age_seconds", &self.age)?;
        map.serialize_entry("stale", &(self.age > STALE_AFTER_SECONDS))?;
        map.serialize_entry("stale_after_seconds", &STALE_AFTER_SECONDS)?;
        map.serialize_entry("overlay_as_of", &as_of)?;
        map.serialize_entry("overlay_reason", &reason)?;
        map.end()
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
    ) -> Result<Vec<u8>, Value> {
        let snapshot = self.load(root, key)?;
        let (billing, _, overlay) = magpie.get_nonblocking(snapshot.evaluated_at);
        snapshot.render(now, &billing, overlay).map_err(|error| {
            eprintln!("semon receive: {}: {error}", key.file());
            snapshot_corrupt()
        })
    }

    fn load(&self, root: &Path, key: Canonical) -> Result<Arc<CachedSnapshot>, Value> {
        let mut slot = self.snapshots[key as usize]
            .lock()
            .map_err(|_| snapshot_corrupt())?;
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
            let mut envelope: Envelope<RouteInputs, RawFields> = serde_json::from_slice(&bytes)?;
            let as_of_ms = envelope.as_of_ms(key).ok_or(io::ErrorKind::InvalidData)?;
            let evaluated_at = millis(&envelope.evaluated_at)
                .and_then(DateTime::from_timestamp_millis)
                .ok_or(io::ErrorKind::InvalidData)?
                .date_naive();
            for key in DYNAMIC_FIELDS {
                envelope.payload.remove(key);
            }
            Ok(Arc::new(CachedSnapshot {
                stamp,
                as_of_ms,
                payload: envelope.payload,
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
                slot.as_ref().cloned().ok_or_else(snapshot_corrupt)
            }
        }
    }
}

fn snapshot_corrupt() -> Value {
    asi_error(
        "internal_error",
        "Spend snapshot unreadable",
        "snapshot_corrupt",
    )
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
        let reply: Value = serde_json::from_slice(&reply).unwrap();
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
    fn renders_all_canonical_golden_payloads_on_cold_and_warm_reads() {
        const WEEK: &str = include_str!("../../../docs/reference/fixtures/spend-v2/7d-utc.json");
        const MONTH: &str = include_str!("../../../docs/reference/fixtures/spend-v2/30d-utc.json");
        let root = tempfile::tempdir().unwrap();
        let dir = directory(root.path());
        fs::create_dir_all(&dir).unwrap();
        let cache = PublishedSpend::default();
        let overlay = analytics_magpie::Overlay::Absent("unconfigured");
        let billing = Arc::new(analytics_magpie::Billing::default());

        for (key, golden) in Canonical::ALL.into_iter().zip([TODAY, WEEK, MONTH]) {
            fs::write(dir.join(key.file()), golden).unwrap();
            let envelope: Envelope = serde_json::from_str(golden).unwrap();
            let now = millis(&envelope.generated_at).unwrap();

            let snapshot = cache.load(root.path(), key).unwrap();
            let cold = snapshot.render(now, &billing, overlay).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&cold).unwrap(),
                envelope.payload
            );

            let warm = cache.load(root.path(), key).unwrap();
            assert!(Arc::ptr_eq(&snapshot, &warm));
            let stale_at = snapshot.as_of_ms + 901_000;
            let warm = warm.render(stale_at, &billing, overlay).unwrap();
            let expected = freshness(envelope.payload, stale_at, snapshot.as_of_ms);
            assert_eq!(serde_json::from_slice::<Value>(&warm).unwrap(), expected);
        }
    }

    #[test]
    fn caches_only_the_latest_billing_fields_and_preserves_the_rest_of_the_payload() {
        let root = tempfile::tempdir().unwrap();
        let dir = directory(root.path());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(Canonical::Today.file()), TODAY).unwrap();
        let snapshot = PublishedSpend::default()
            .load(root.path(), Canonical::Today)
            .unwrap();
        let envelope: Envelope = serde_json::from_str(TODAY).unwrap();
        let now = millis(&envelope.generated_at).unwrap();
        let overlay_at = DateTime::from_timestamp_millis(now).unwrap();
        let overlay = analytics_magpie::Overlay::Applied(overlay_at);

        let render = |billing: &Arc<analytics_magpie::Billing>| {
            let bytes = snapshot.render(now, billing, overlay).unwrap();
            let actual: Value = serde_json::from_slice(&bytes).unwrap();
            let mut expected = envelope.payload.clone();
            envelope.route_inputs.apply(&mut expected, billing);
            overlay.apply(&mut expected);
            assert_eq!(actual, expected);
            actual
        };
        let first = Arc::new(analytics_magpie::Billing {
            quota: vec![json!({"label": "Example quota", "summary": "50% remaining"})],
            ..Default::default()
        });
        let first_reply = render(&first);
        let fields = snapshot.billing_fields(&first).unwrap().unwrap();
        assert_eq!(fields.len(), BILLING_FIELDS.len());
        assert!(Arc::ptr_eq(
            &fields,
            &snapshot.billing_fields(&first).unwrap().unwrap()
        ));

        let next = Arc::new(analytics_magpie::Billing {
            quota: vec![json!({"label": "Example quota", "summary": "25% remaining"})],
            ..Default::default()
        });
        let next_reply = render(&next);
        assert_ne!(first_reply["quota_headroom"], next_reply["quota_headroom"]);
        let cached = snapshot.overlaid.lock().unwrap();
        let (cached_billing, next_fields) = cached.as_ref().unwrap();
        assert!(Arc::ptr_eq(cached_billing, &next));
        assert!(!Arc::ptr_eq(next_fields, &fields));
    }

    #[test]
    fn rejects_invalid_snapshot_field_shapes() {
        let root = tempfile::tempdir().unwrap();
        let dir = directory(root.path());
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(Canonical::Today.file());
        let golden: Value = serde_json::from_str(TODAY).unwrap();
        for (field, replacement) in [
            ("/schema_version", json!(2)),
            ("/payload/refresh_interval_seconds", json!("300")),
            ("/payload/window", json!([])),
            ("/payload/window/as_of", Value::Null),
            ("/payload/totals/24h/window/start", json!("invalid")),
            ("/payload/totals/prev_7d/window", json!([])),
            ("/payload/billing_headline/metered_cash", json!([])),
            ("/payload/digest", json!([[]])),
            ("/payload/hourly_attribution", json!({})),
        ] {
            let mut invalid = golden.clone();
            *invalid.pointer_mut(field).unwrap() = replacement;
            fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            let error = PublishedSpend::default()
                .load(root.path(), Canonical::Today)
                .err()
                .unwrap();
            assert_eq!(error["error"]["detail"], "snapshot_corrupt", "{field}");
        }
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
