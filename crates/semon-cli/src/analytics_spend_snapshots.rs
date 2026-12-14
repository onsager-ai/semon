//! Disk publication and receiver cache for canonical spend reports.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::DateTime;
use semon_asi::store::MaterializeWatermark;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json, value::RawValue};

use crate::{
    analytics_api::FileStamp,
    analytics_magpie,
    analytics_snapshots::{
        self as snapshots, REFRESH_INTERVAL, STALE_AFTER_SECONDS, age_seconds, freshness, millis,
    },
    analytics_spend::RouteInputs,
    analytics_spend_window::Window,
    asi_error,
};

const SCHEMA: &str = "semon-analytics-spend/v2";
// The envelope carries a rendered report and up to 2 MB of route evidence.
const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;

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
    snapshots::directory(root, "spend")
}

pub(crate) fn publish<'a>(
    root: &Path,
    envelopes: impl IntoIterator<Item = (Canonical, Envelope<&'a RouteInputs>)>,
) -> io::Result<()> {
    snapshots::publish(
        root,
        "spend",
        envelopes
            .into_iter()
            .map(|(key, value)| (key.file(), value)),
        MAX_SNAPSHOT_BYTES,
    )
}

const BILLING_FIELDS: [&str; 4] = ["billing_headline", "by_route", "digest", "quota_headroom"];
const DYNAMIC_FIELDS: [&str; 6] = [
    "snapshot_age_seconds",
    "stale",
    "stale_after_seconds",
    "stale_reason",
    "overlay_as_of",
    "overlay_reason",
];

type OverlaidFields = Option<(Arc<analytics_magpie::Billing>, Arc<RawFields>)>;

struct CachedSnapshot {
    stamp: FileStamp,
    manifest_generation: u64,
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

        // Markdown reads coverage, cache estimates from totals, and top drivers.
        // Only the fields changed by RouteInputs::apply have to be encoded again.
        let mut report = serde_json::Map::new();
        for key in [
            "billing_headline",
            "digest",
            "pricing_coverage",
            "by_scope_model",
            "totals",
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
        root: &Path,
        now: i64,
        billing: &Arc<analytics_magpie::Billing>,
        overlay: analytics_magpie::Overlay,
    ) -> serde_json::Result<Vec<u8>> {
        let fields = self.billing_fields(billing)?;
        let age = age_seconds(now, self.as_of_ms);
        let stale_reason = (age > STALE_AFTER_SECONDS
            && MaterializeWatermark::read(root)
                .ok()
                .flatten()
                .is_some_and(|watermark| {
                    watermark.partial_drain_deferred
                        && watermark.manifest_generation == self.manifest_generation
                        && watermark.as_of_ms == self.as_of_ms
                }))
        .then_some("partial_drain_deferred");
        serde_json::to_vec(&SnapshotResponse {
            payload: &self.payload,
            billing: fields.as_deref(),
            age,
            stale_reason,
            overlay,
        })
    }
}

struct SnapshotResponse<'a> {
    payload: &'a RawFields,
    billing: Option<&'a RawFields>,
    age: i64,
    stale_reason: Option<&'static str>,
    overlay: analytics_magpie::Overlay,
}

impl Serialize for SnapshotResponse<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let dynamic_count = DYNAMIC_FIELDS.len() - usize::from(self.stale_reason.is_none());
        let mut map = serializer.serialize_map(Some(self.payload.len() + dynamic_count))?;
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
        if let Some(reason) = self.stale_reason {
            map.serialize_entry("stale_reason", reason)?;
        }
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
        snapshots::try_live(&self.live_query, || {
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
        snapshot
            .render(root, now, &billing, overlay)
            .map_err(|error| {
                eprintln!("semon receive: {}: {error}", key.file());
                snapshot_corrupt()
            })
    }

    pub(crate) fn subscriptions(
        &self,
        root: &Path,
        now: i64,
        magpie: &analytics_magpie::Cache,
    ) -> Result<Value, Value> {
        let snapshot = self.load(root, Canonical::Today)?;
        let read = |key| {
            snapshot
                .payload
                .get(key)
                .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                .ok_or_else(snapshot_corrupt)
        };
        let overlay = magpie.peek(snapshot.evaluated_at);
        crate::analytics_subscriptions::project(
            now,
            &read("as_of")?,
            age_seconds(now, snapshot.as_of_ms) > STALE_AFTER_SECONDS,
            &read("antigravity_quota")?,
            &read("billing_headline")?,
            &read("totals")?["today"],
            overlay
                .as_ref()
                .map(|(billing, status)| (billing.as_ref(), *status)),
        )
        .map_err(|detail| asi_error("internal_error", "Invalid subscription evidence", detail))
    }

    fn load(&self, root: &Path, key: Canonical) -> Result<Arc<CachedSnapshot>, Value> {
        let mut slot = self.snapshots[key as usize]
            .lock()
            .map_err(|_| snapshot_corrupt())?;
        let dir = directory(root);
        let path = dir.join(key.file());
        let read = || -> io::Result<Arc<CachedSnapshot>> {
            let stamp = snapshots::stamp(root, &dir, &path)?;
            if let Some(snapshot) = slot.as_ref().filter(|snapshot| snapshot.stamp == stamp) {
                return Ok(Arc::clone(snapshot));
            }
            let (stamp, mut envelope): (_, Envelope<RouteInputs, RawFields>) =
                snapshots::read(&path, MAX_SNAPSHOT_BYTES)?;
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
                manifest_generation: envelope.manifest_generation,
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
    use std::fs;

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
            let cold = snapshot
                .render(root.path(), now, &billing, overlay)
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&cold).unwrap(),
                envelope.payload
            );

            let warm = cache.load(root.path(), key).unwrap();
            assert!(Arc::ptr_eq(&snapshot, &warm));
            let stale_at = snapshot.as_of_ms + 901_000;
            let warm = warm
                .render(root.path(), stale_at, &billing, overlay)
                .unwrap();
            let expected = freshness(envelope.payload, stale_at, snapshot.as_of_ms);
            assert_eq!(serde_json::from_slice::<Value>(&warm).unwrap(), expected);
        }
    }

    #[test]
    fn stale_reason_follows_the_complete_cutoff_even_on_cached_reads() {
        use semon_asi::{WriterLock, store::Manifest};

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let dir = directory(root);
        fs::create_dir_all(&dir).unwrap();
        let key = Canonical::Today;
        let path = dir.join(key.file());
        fs::write(&path, TODAY).unwrap();
        let envelope: Envelope = serde_json::from_str(TODAY).unwrap();
        let as_of = millis(&envelope.as_of).unwrap();
        let mut manifest = Manifest::empty();
        manifest.generation = envelope.manifest_generation;
        fs::write(
            root.join("analytics/manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let lock = WriterLock::acquire(root).unwrap();
        lock.write_materialize_watermark(as_of).unwrap();
        let baseline = MaterializeWatermark::read(root).unwrap().unwrap();

        let cache = PublishedSpend::default();
        let billing = Arc::default();
        let overlay = analytics_magpie::Overlay::Absent("unconfigured");
        let serve = |now| -> Value {
            let snapshot = cache.load(root, key).unwrap();
            serde_json::from_slice(&snapshot.render(root, now, &billing, overlay).unwrap()).unwrap()
        };
        let stale_at = as_of + 901_000;
        let unknown = serve(stale_at);
        assert_eq!(unknown["stale"], true);
        assert!(unknown.get("stale_reason").is_none());

        lock.mark_partial_drain(baseline.clone()).unwrap();
        let fresh = serve(as_of + 900_000);
        assert_eq!(fresh["stale"], false);
        assert!(fresh.get("stale_reason").is_none());

        let mut deferred = serve(stale_at);
        assert_eq!(
            deferred.as_object_mut().unwrap().remove("stale_reason"),
            Some(json!("partial_drain_deferred"))
        );
        assert_eq!(deferred, unknown);

        // A quiet completion can advance the cutoff without changing generation.
        lock.write_materialize_watermark(stale_at).unwrap();
        // A late result from a drain against the old cutoff cannot restore the reason.
        lock.mark_partial_drain(baseline).unwrap();
        let completed = MaterializeWatermark::read(root).unwrap().unwrap();
        assert!(!completed.partial_drain_deferred);
        assert_eq!(completed.as_of_ms, stale_at);
        assert_eq!(serve(stale_at), unknown);

        // Evidence for a different cutoff also leaves the old published file alone.
        lock.mark_partial_drain(completed).unwrap();
        assert_eq!(serve(stale_at), unknown);
        assert_eq!(fs::read_to_string(path).unwrap(), TODAY);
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
            let bytes = snapshot.render(root.path(), now, billing, overlay).unwrap();
            let actual: Value = serde_json::from_slice(&bytes).unwrap();
            let mut expected = envelope.payload.clone();
            envelope.route_inputs.apply(&mut expected, billing);
            overlay.apply(&mut expected);
            assert_eq!(actual, expected);
            assert!(
                actual["digest"]["markdown_lines"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(
                        "Estimated (cache split from backtest): today $0.43 · prev 7d $0.06/day."
                    ))
            );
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
