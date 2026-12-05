//! Public reference data only: no provider credentials or native source access.
mod backfill;

#[cfg(test)]
pub(crate) use backfill::backfill_at;
pub use backfill::{BackfillStats, backfill_history};

use super::history::{self, History, Kind, Rates, Selector};
use super::{FastPrice, FastRates, LongContextPrice, Price, normalize_model_id, price_data};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_BODY: u64 = 16 * 1024 * 1024;
const INTERVAL: u64 = 6 * 60 * 60;
const RETRY: u64 = 30 * 60;
const CACHE_VERSION: u32 = 2;
// The on-disk checksum protects the rate data independently of lookup rules.
// Version 6 is the checksum namespace already used by the v2 cache.
const CACHE_FINGERPRINT_VERSION: u32 = 6;
pub(crate) const CACHE_FILE: &str = "models-dev-rate-history.json";
const REQUIRED_PROVIDERS: [&str; 2] = ["anthropic", "openai"];
pub(super) const GOOGLE: &str = "google";
pub(crate) const CODEX_GATEWAY_PREFIX: &str = "onsager/codex/";
const CODEX_GATEWAY_PRICE_PROVIDER: &str = "proxy:openai";
const MAX_INDEXES: usize = 64;
const INDEX_RETIRE_AFTER: Duration = Duration::from_secs(30 * 60);
const WORKER_FALLBACK_WAKE: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Row {
    price: Price,
    provenance: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    v2_fetched_at: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EffectiveTable {
    version: u32,
    pub(crate) fetched_at: u64,
    pub fingerprint: String,
    history: History,
    providers: BTreeMap<String, BTreeMap<String, Row>>,
}

/// A rate from the exact effective table which priced an admitted generation.
/// It is a read model, never a request to calculate a new valuation.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedRate {
    pub fingerprint: String,
    pub provider: String,
    pub model: String,
    pub model_alias: String,
    pub is_proxy: bool,
    pub rate_status: &'static str,
    pub fast_mode: &'static str,
    pub fast_multiplier: Option<f64>,
    pub source: String,
    pub kind: &'static str,
    pub tier: Option<String>,
    pub speed: Option<String>,
    pub service_tier: Option<String>,
    pub threshold_tokens: Option<u64>,
    pub unit: &'static str,
    pub usd_per_unit: f64,
    pub learned_at: i64,
    pub valid_from: i64,
    pub valid_to: Option<i64>,
}

/// Serialize the full effective table with the activity generation.  A later
/// reader must use this payload rather than the mutable process-global table.
pub fn recorded_snapshot(table: &EffectiveTable) -> String {
    serde_json::to_string(table).expect("effective pricing table serializes")
}

/// Read an exact recorded table. Invalid snapshots fail rather than falling
/// back to a current rate table.
#[cfg(any(test, feature = "test-hooks"))]
pub fn recorded_rates(
    snapshot: &str,
    expected: &str,
) -> Result<Vec<RecordedRate>, serde_json::Error> {
    let table: EffectiveTable = serde_json::from_str(snapshot)?;
    table.validate().map_err(serde_json::Error::io)?;
    let fingerprint = table
        .fingerprint_for(LOOKUP_RULES_VERSION)
        .map_err(serde_json::Error::io)?;
    if fingerprint != table.fingerprint || table.fingerprint != expected {
        return Err(serde_json::Error::io(invalid(
            "pricing snapshot fingerprint mismatch",
        )));
    }
    let mut rates = Vec::new();
    for (provider, models) in &table.history {
        for (model, series) in models {
            for s in series {
                let selector = s.selector;
                if selector.kind == Kind::Boundary {
                    continue;
                }
                for i in &s.intervals {
                    append_gateway_rate(
                        &mut rates,
                        recorded_rate(&table, provider, model, selector, i),
                    );
                }
            }
        }
    }
    Ok(rates)
}

fn recorded_rate(
    table: &EffectiveTable,
    provider: &str,
    model: &str,
    selector: Selector,
    interval: &history::Interval,
) -> RecordedRate {
    let web = selector.kind == Kind::WebSearch;
    let missing = selector.kind == Kind::Boundary;
    RecordedRate {
        fingerprint: table.fingerprint.clone(),
        provider: provider.into(),
        model: model.into(),
        model_alias: normalize_model_id(model).into(),
        is_proxy: false,
        rate_status: if missing { "missing" } else { "available" },
        fast_mode: if selector.fast {
            "fast_rates"
        } else {
            "standard"
        },
        // Dated history contains explicit fast rates. Bootstrap multipliers
        // have no execution interval.
        fast_multiplier: None,
        source: if provider == GOOGLE && backfill::is_bundled_google(interval) {
            "bundled_google".into()
        } else {
            interval.source.clone()
        },
        kind: match selector.kind {
            Kind::WebSearch => "web_search_request",
            Kind::Boundary => "input",
            kind => kind.key(),
        },
        tier: selector.threshold.map(|_| "long_context".into()),
        speed: selector.fast.then(|| "fast".into()),
        service_tier: (provider == GOOGLE).then(|| "standard".into()),
        threshold_tokens: selector.threshold,
        unit: if web { "request" } else { "mtok" },
        usd_per_unit: match selector.kind {
            Kind::WebSearch => interval.amount / 1000.0,
            Kind::Boundary => 0.0,
            _ => interval.amount,
        },
        learned_at: interval.learned_at,
        valid_from: interval.valid_from,
        valid_to: interval.valid_to,
    }
}

fn append_gateway_rate(rates: &mut Vec<RecordedRate>, rate: RecordedRate) {
    if rate.provider == "openai" && !rate.model.contains('/') {
        rates.push(RecordedRate {
            provider: CODEX_GATEWAY_PRICE_PROVIDER.into(),
            model: format!("{CODEX_GATEWAY_PREFIX}{}", rate.model),
            is_proxy: true,
            source: "proxy".into(),
            ..rate.clone()
        });
    }
    rates.push(rate);
}

/// Split history across the union of component endpoints before pivoting.
pub fn normalize_recorded_rates(table: &EffectiveTable) -> Vec<RecordedRate> {
    let mut rates = Vec::new();
    for (provider, models) in &table.history {
        for (model, series) in models {
            let mut endpoints: Vec<_> = series
                .iter()
                .flat_map(|s| &s.intervals)
                .flat_map(|i| [Some(i.valid_from), i.valid_to].into_iter().flatten())
                .collect();
            endpoints.sort_unstable();
            endpoints.dedup();

            for (index, &from) in endpoints.iter().enumerate() {
                let active: Vec<_> = series
                    .iter()
                    .filter_map(|s| Some((s.selector, history::interval_at(s, from)?)))
                    .collect();
                if !active.iter().any(|(s, _)| s.kind != Kind::Boundary) {
                    continue;
                }
                for &(selector, interval) in &active {
                    if selector.kind == Kind::Boundary
                        && (selector.threshold.is_none()
                            || active.iter().any(|(s, _)| {
                                s.kind != Kind::Boundary
                                    && s.fast == selector.fast
                                    && s.threshold == selector.threshold
                            }))
                    {
                        continue;
                    }
                    let mut rate = recorded_rate(table, provider, model, selector, interval);
                    rate.valid_from = from;
                    rate.valid_to = endpoints.get(index + 1).copied();
                    append_gateway_rate(&mut rates, rate);
                }
            }
        }
    }
    rates
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn add_bundled_google_history(table: &mut EffectiveTable) {
    backfill::add_bundled_google_history(table);
}

fn observed_rates(row: &Row) -> io::Result<Rates> {
    let mut result = Rates::new();
    let value = serde_json::to_value(row.price)?;
    for (fast, prefix) in [(false, ""), (true, "fast.rates.")] {
        for tier in [false, true] {
            let group = format!("{prefix}{}", if tier { "long_context." } else { "" });
            let threshold = if tier {
                let path = format!("{group}threshold_tokens").replace('.', "/");
                let Some(threshold) = value.pointer(&format!("/{path}")).and_then(Value::as_u64)
                else {
                    continue;
                };
                Some(threshold)
            } else {
                None
            };
            for kind in [
                Kind::Input,
                Kind::Output,
                Kind::CacheRead,
                Kind::CacheWrite5m,
                Kind::CacheWrite1h,
                Kind::WebSearch,
                Kind::Boundary,
            ] {
                let field = format!("{group}{}", kind.key());
                let Some(source) = row
                    .provenance
                    .get(&field)
                    .filter(|s| matches!(s.as_str(), "models_dev" | "models_dev_v2"))
                else {
                    continue;
                };
                if let Some(amount) = value
                    .pointer(&format!("/{}", field.replace('.', "/")))
                    .and_then(Value::as_f64)
                {
                    result.insert(
                        Selector {
                            fast,
                            threshold,
                            kind,
                        },
                        (amount, source.clone()),
                    );
                }
            }
        }
    }
    Ok(result)
}

// Bump when lookup rules for recorded catalogs change.
const LOOKUP_RULES_VERSION: u32 = 7;

impl EffectiveTable {
    pub(crate) fn execution_price(&self, provider: &str, id: &str, at: i64) -> Option<Price> {
        if provider == GOOGLE || id.starts_with("google/") {
            if provider != GOOGLE {
                return None;
            }
            let id = id.strip_prefix("google/").unwrap_or(id);
            return self
                .history
                .get(GOOGLE)?
                .get(id)
                .and_then(|series| history::price_at(series, at));
        }
        if let Some(model) = id.strip_prefix(CODEX_GATEWAY_PREFIX) {
            if model.contains('/') {
                return None;
            }
            return self
                .history
                .get("openai")?
                .get(model)
                .and_then(|series| history::price_at(series, at));
        }
        let routed = id.rsplit_once('/');
        let id = routed.map_or(id, |(_, native)| native);
        let alias = normalize_model_id(id);
        let mut matched = None;
        for (name, models) in self.history.iter().filter(|(name, _)| *name != GOOGLE) {
            if routed.is_none() && name != provider {
                continue;
            }
            let active = |key: &str| models.get(key).and_then(|s| history::price_at(s, at));
            let price = if let Some(price) = active(id).or_else(|| active(alias)) {
                price
            } else {
                let mut candidates = models
                    .iter()
                    .filter(|(key, _)| normalize_model_id(key) == alias)
                    .filter_map(|(_, series)| history::price_at(series, at));
                let Some(price) = candidates.next() else {
                    continue;
                };
                if candidates.next().is_some() {
                    return None;
                }
                price
            };
            if matched.replace(price).is_some() {
                return None;
            }
        }
        matched
    }

    pub fn observe_rates(&mut self, previous: Option<&Self>) -> io::Result<()> {
        let at = i64::try_from(self.fetched_at).map_err(|_| invalid("invalid observation time"))?;
        let mut history = previous.map(|p| p.history.clone()).unwrap_or_default();
        for (provider, rows) in &self.providers {
            let models = history.entry(provider.clone()).or_default();
            for (id, series) in models.iter_mut() {
                let rates = rows
                    .get(id)
                    .map(observed_rates)
                    .transpose()?
                    .unwrap_or_default();
                history::observe(series, rates, at);
            }
            for (id, row) in rows {
                if !models.contains_key(id) {
                    let rates = observed_rates(row)?;
                    if !rates.is_empty() {
                        history::observe(models.entry(id.clone()).or_default(), rates, at);
                    }
                }
            }
        }
        self.history = history;
        self.seal()
    }

    pub(crate) fn price_for(&self, provider: &str, id: &str) -> Option<Price> {
        let rows = self.providers.get(provider)?;
        rows.get(id)
            .or_else(|| {
                let alias = normalize_model_id(id);
                rows.get(alias).or_else(|| {
                    rows.iter()
                        .find(|(key, _)| normalize_model_id(key) == alias)
                        .map(|(_, row)| row)
                })
            })
            .map(|row| row.price)
    }

    fn seal(&mut self) -> io::Result<()> {
        self.fingerprint = self.fingerprint_for(LOOKUP_RULES_VERSION)?;
        Ok(())
    }

    fn fingerprint_for(&self, version: u32) -> io::Result<String> {
        // BTreeMap ordering makes the digest independent of upstream object order
        // and fetch time. Include provenance as well as all effective rates,
        // but not the last successful supplement fetch timestamp.
        let mut fingerprint_rows = self.providers.clone();
        for rows in fingerprint_rows.values_mut() {
            for row in rows.values_mut() {
                row.v2_fetched_at = None;
            }
        }
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(
                version,
                fingerprint_rows,
                &self.history
            ))?)
        ))
    }

    fn validate(&self) -> io::Result<()> {
        if self.version != CACHE_VERSION
            || self
                .providers
                .keys()
                .chain(self.history.keys())
                .any(|provider| {
                    provider != GOOGLE && !REQUIRED_PROVIDERS.contains(&provider.as_str())
                })
        {
            return Err(invalid("unsupported pricing cache"));
        }
        for models in self.history.values() {
            for series in models.values().flatten() {
                for (n, interval) in series.intervals.iter().enumerate() {
                    validate_rate(interval.amount)?;
                    if !matches!(interval.source.as_str(), "models_dev" | "models_dev_v2")
                        || interval
                            .valid_to
                            .is_some_and(|end| end <= interval.valid_from)
                        || (n > 0
                            && series.intervals[n - 1]
                                .valid_to
                                .is_none_or(|end| end > interval.valid_from))
                        || (interval.valid_from < interval.learned_at
                            && interval
                                .effective_date_source
                                .as_deref()
                                .is_none_or(str::is_empty))
                    {
                        return Err(invalid("invalid pricing interval"));
                    }
                }
            }
        }
        for provider in REQUIRED_PROVIDERS {
            // A complete API currently contains 17/51 rows. Two priced models
            // per provider allows small deterministic offline fixtures while
            // rejecting empty or severely malformed responses.
            if self
                .providers
                .get(provider)
                .ok_or_else(|| invalid("missing provider"))?
                .values()
                .filter(|r| r.price.input.is_some() && r.price.output.is_some())
                .count()
                < 2
            {
                return Err(invalid("insufficient priced models"));
            }
        }
        for (provider, rows) in &self.providers {
            for (id, row) in rows {
                if id.is_empty() || id.len() > 512 {
                    return Err(invalid("invalid model identity"));
                }
                if row
                    .provenance
                    .values()
                    .any(|source| source == "models_dev_v2")
                    && row.v2_fetched_at.is_none()
                {
                    return Err(invalid(format!(
                        "provider {provider} model {id} field v2_fetched_at: missing"
                    )));
                }
                validate_price(&row.price)?;
            }
        }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
fn model_error(provider: &str, model: &str, error: io::Error) -> io::Error {
    invalid(format!("provider {provider} model {model}: {error}"))
}

fn bundled() -> EffectiveTable {
    let mut providers: BTreeMap<String, BTreeMap<String, Row>> = REQUIRED_PROVIDERS
        .into_iter()
        .map(|p| (p.into(), BTreeMap::new()))
        .collect();
    for (id, row) in &price_data().models {
        // The authored bootstrap catalog contains native lab IDs only. Runtime
        // identity selection is explicit, never based on this bootstrap rule.
        let provider = if id.starts_with("claude-") {
            "anthropic"
        } else if id.starts_with("gpt-")
            || id.starts_with("o1")
            || id.starts_with("o3")
            || id.starts_with("o4")
        {
            "openai"
        } else {
            continue;
        };
        let value = serde_json::to_value(row.price).expect("bundled price serializes");
        let mut provenance = BTreeMap::new();
        provenance_fields(&value, "", "bundled", &mut provenance);
        providers
            .get_mut(provider)
            .expect("provider exists")
            .insert(
                id.clone(),
                Row {
                    price: row.price,
                    provenance,
                    v2_fetched_at: None,
                },
            );
    }
    let mut table = EffectiveTable {
        version: CACHE_VERSION,
        fetched_at: 0,
        fingerprint: String::new(),
        providers,
        history: History::new(),
    };
    table.seal().expect("bundled table serializes");
    table
}

fn provenance_fields(
    value: &Value,
    prefix: &str,
    source: &str,
    into: &mut BTreeMap<String, String>,
) {
    if let Some(object) = value.as_object() {
        for (key, value) in object {
            let key = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            provenance_fields(value, &key, source, into);
        }
    } else if !value.is_null() {
        into.insert(prefix.into(), source.into());
    }
}

static TABLE: OnceLock<RwLock<Arc<EffectiveTable>>> = OnceLock::new();
fn store() -> &'static RwLock<Arc<EffectiveTable>> {
    TABLE.get_or_init(|| {
        let mut table = bundled();
        backfill::add_bundled_google_history(&mut table);
        RwLock::new(Arc::new(table))
    })
}
#[cfg(test)]
thread_local! {
    static FIXTURE_TABLE: std::cell::RefCell<Option<Arc<EffectiveTable>>> = const { std::cell::RefCell::new(None) };
}

/// Install synthetic observations for a consumer test on its own thread.
#[cfg(test)]
pub(crate) fn fixture_prices() -> impl Drop {
    struct Scope(Option<Arc<EffectiveTable>>);
    impl Drop for Scope {
        fn drop(&mut self) {
            FIXTURE_TABLE.replace(self.0.take());
        }
    }
    let mut api: Value =
        serde_json::from_slice(include_bytes!("fixtures/models-dev.json")).unwrap();
    for (id, cost) in [
        (
            "claude-sonnet-4-6",
            serde_json::json!({"input":3,"output":15,"cache_read":0.3}),
        ),
        (
            "claude-opus-5",
            serde_json::json!({"input":5,"output":25,"cache_read":0.5,"cache_write_5m":6.25,"cache_write_1h":10}),
        ),
    ] {
        api["anthropic"]["models"][id] = serde_json::json!({"id":id,"cost":cost});
    }
    let table = adapt(&serde_json::to_vec(&api).unwrap(), 1).unwrap();
    Scope(FIXTURE_TABLE.replace(Some(Arc::new(table))))
}

pub(crate) fn snapshot() -> Arc<EffectiveTable> {
    #[cfg(test)]
    if let Some(table) = FIXTURE_TABLE.with_borrow(Clone::clone) {
        return table;
    }
    Arc::clone(&store().read().unwrap_or_else(|e| e.into_inner()))
}

/// The same sealed snapshot supplies both the version and its dated rates.
pub fn current_normalized_rates() -> (String, Vec<RecordedRate>) {
    let table = snapshot();
    (table.fingerprint.clone(), normalize_recorded_rates(&table))
}

pub fn cache_path() -> PathBuf {
    INITIALIZED
        .get()
        .cloned()
        .unwrap_or_else(|| crate::state_dir().join(CACHE_FILE))
}

pub fn reload_cache(path: &Path) -> io::Result<()> {
    install(read_cache(path)?);
    Ok(())
}

pub fn to_asi_prices(rates: Vec<RecordedRate>) -> io::Result<Vec<semon_asi::input::Price>> {
    use semon_asi::input::{Price, PriceUnit, RateKind};
    rates
        .into_iter()
        .map(|rate| {
            let rate_kind = match rate.kind {
                "input" => RateKind::Input,
                "output" => RateKind::Output,
                "cache_read" => RateKind::CacheRead,
                "cache_write_5m" => RateKind::CacheWrite5m,
                "cache_write_1h" => RateKind::CacheWrite1h,
                "web_search_request" => RateKind::WebSearchRequest,
                _ => return Err(invalid("unknown ASI rate kind")),
            };
            let unit = match rate.unit {
                "mtok" => PriceUnit::Mtok,
                "request" => PriceUnit::Request,
                _ => return Err(invalid("unknown ASI rate unit")),
            };
            Ok(Price {
                price_version: rate.fingerprint,
                provider: rate.provider,
                model: rate.model,
                model_alias: rate.model_alias,
                is_proxy: rate.is_proxy,
                rate_status: rate.rate_status,
                fast_mode: rate.fast_mode,
                fast_multiplier: rate.fast_multiplier,
                source: rate.source,
                rate_kind,
                tier: rate.tier,
                speed: rate.speed,
                service_tier: rate.service_tier,
                threshold_tokens: rate.threshold_tokens,
                unit,
                usd_per_unit: rate.usd_per_unit,
                valid_from: rate.valid_from,
                valid_to: rate.valid_to,
                learned_at: rate.learned_at,
            })
        })
        .collect()
}

fn install(mut table: EffectiveTable) {
    backfill::add_bundled_google_history(&mut table);
    let changed = {
        let mut current = store().write().unwrap_or_else(|e| e.into_inner());
        let changed = current.fingerprint != table.fingerprint;
        *current = Arc::new(table);
        changed
    };
    if changed {
        notify_reprice();
    }
}

fn validate_rate(value: f64) -> io::Result<()> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(invalid("invalid rate"))
    }
}
fn validate_price(price: &Price) -> io::Result<()> {
    // serde_json cannot encode nonfinite numbers; validate before fingerprinting.
    for value in [
        price.input,
        price.output,
        price.cache_read,
        price.cache_write_5m,
        price.cache_write_1h,
        price.web_search_per_1k,
    ]
    .into_iter()
    .flatten()
    {
        validate_rate(value)?;
    }
    if let Some(tier) = price.long_context {
        validate_tier(tier)?;
    }
    if let Some(fast) = price.fast {
        match fast {
            FastPrice::Multiplier { multiplier } => validate_rate(multiplier)?,
            FastPrice::Rates { rates } => {
                for value in [
                    rates.input,
                    rates.output,
                    rates.cache_read,
                    rates.cache_write_5m,
                    rates.cache_write_1h,
                ]
                .into_iter()
                .flatten()
                {
                    validate_rate(value)?;
                }
                if let Some(tier) = rates.long_context {
                    validate_tier(tier)?;
                }
            }
        }
    }
    Ok(())
}
fn validate_tier(tier: LongContextPrice) -> io::Result<()> {
    if tier.threshold_tokens == 0 {
        return Err(invalid("zero context threshold"));
    }
    for value in [
        tier.input,
        tier.output,
        tier.cache_read,
        tier.cache_write_5m,
        tier.cache_write_1h,
    ]
    .into_iter()
    .flatten()
    {
        validate_rate(value)?;
    }
    Ok(())
}

fn rate(cost: &Value, key: &str) -> io::Result<Option<f64>> {
    match cost.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let value = value
                .as_f64()
                .ok_or_else(|| invalid(format!("field {key}: nonnumeric rate")))?;
            validate_rate(value).map_err(|_| invalid(format!("field {key}: invalid rate")))?;
            Ok(Some(value))
        }
    }
}

fn rates(cost: &Value, provider: &str) -> io::Result<FastRates> {
    if !cost.is_object() {
        return Err(invalid("field cost: invalid object"));
    }
    let write_5m = if provider == "anthropic" {
        // Generic cache_write has no TTL in the API contract. Explicit aliases
        // are accepted; generic writes are never guessed, even for Anthropic.
        rate(cost, "cache_write_5m")?.or(rate(cost, "cache_write5m")?)
    } else {
        None
    };
    Ok(FastRates {
        input: rate(cost, "input")?,
        output: rate(cost, "output")?,
        cache_read: rate(cost, "cache_read")?,
        cache_write_5m: write_5m,
        cache_write_1h: if provider == "anthropic" {
            rate(cost, "cache_write_1h")?
        } else {
            None
        },
        long_context: None,
    })
}

fn context_boundary(entry: &Value) -> io::Result<Option<u64>> {
    let kind = entry
        .pointer("/tier/type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("field cost.tiers[].tier.type: invalid type"))?;
    if kind != "context" {
        return Ok(None);
    }
    entry
        .pointer("/tier/size")
        .and_then(Value::as_u64)
        .filter(|size| *size > 0)
        .map(Some)
        .ok_or_else(|| invalid("field cost.tiers[].tier.size: invalid boundary"))
}

fn long_context(cost: &Value, provider: &str) -> io::Result<Option<LongContextPrice>> {
    let explicit = match cost.get("tiers") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let tiers = value
                .as_array()
                .ok_or_else(|| invalid("field cost.tiers: invalid array"))?;
            // Unknown non-context tiers do not affect the native context
            // calculator. More than one context boundary cannot be represented.
            let mut context = None;
            for tier in tiers {
                if tier.pointer("/tier/type").and_then(Value::as_str).is_none() {
                    continue;
                }
                let Some(size) = context_boundary(tier)? else {
                    continue;
                };
                if context.is_some() {
                    return Err(invalid(
                        "field cost.tiers: multiple context tiers unsupported",
                    ));
                }
                context = Some((size, tier));
            }
            context
        }
    };
    if let Some(compatibility) = cost.get("context_over_200k").filter(|v| !v.is_null()) {
        rates(compatibility, provider)
            .map_err(|error| invalid(format!("field cost.context_over_200k: {error}")))?;
    }
    let Some((threshold_tokens, value)) = explicit.or_else(|| {
        cost.get("context_over_200k")
            .filter(|v| !v.is_null())
            .map(|v| (200_000, v))
    }) else {
        return Ok(None);
    };
    // `tier` is metadata, not a rate.
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("tier");
    }
    let r = rates(&value, provider)
        .map_err(|error| invalid(format!("field cost.tiers[].cost: {error}")))?;
    Ok(Some(LongContextPrice {
        threshold_tokens,
        input: r.input,
        output: r.output,
        cache_read: r.cache_read,
        cache_write_5m: r.cache_write_5m,
        cache_write_1h: r.cache_write_1h,
    }))
}

fn overlay_rates(mut upstream: FastRates, base: FastRates) -> FastRates {
    upstream.input = upstream.input.or(base.input);
    upstream.output = upstream.output.or(base.output);
    upstream.cache_read = upstream.cache_read.or(base.cache_read);
    upstream.cache_write_5m = upstream.cache_write_5m.or(base.cache_write_5m);
    upstream.cache_write_1h = upstream.cache_write_1h.or(base.cache_write_1h);
    upstream
}
fn base_rates(price: Price) -> FastRates {
    FastRates {
        input: price.input,
        output: price.output,
        cache_read: price.cache_read,
        cache_write_5m: price.cache_write_5m,
        cache_write_1h: price.cache_write_1h,
        long_context: price.long_context,
    }
}
fn overlay_tier(
    upstream: Option<LongContextPrice>,
    base: Option<LongContextPrice>,
) -> Option<LongContextPrice> {
    match (upstream, base) {
        (Some(mut u), Some(b)) if u.threshold_tokens == b.threshold_tokens => {
            u.input = u.input.or(b.input);
            u.output = u.output.or(b.output);
            u.cache_read = u.cache_read.or(b.cache_read);
            u.cache_write_5m = u.cache_write_5m.or(b.cache_write_5m);
            u.cache_write_1h = u.cache_write_1h.or(b.cache_write_1h);
            Some(u)
        }
        (Some(u), _) => Some(u),
        (None, b) => b,
    }
}

pub fn adapt(body: &[u8], fetched_at: u64) -> io::Result<EffectiveTable> {
    if body.len() as u64 > MAX_BODY {
        return Err(invalid("pricing response too large"));
    }
    let api: Value = serde_json::from_slice(body)?;
    let bootstrap = bundled();
    // Absent upstream models keep their authored, same-provider bootstrap rows.
    let mut table = bootstrap.clone();
    table.fetched_at = fetched_at;
    // An absent optional catalog closes any previous Google intervals without
    // changing validation of the required catalogs or the offline bootstrap.
    table.providers.entry(GOOGLE.into()).or_default();
    for provider in REQUIRED_PROVIDERS.into_iter().chain([GOOGLE]) {
        if provider == GOOGLE && api.get(provider).is_none() {
            continue;
        }
        let entry = api
            .get(provider)
            .ok_or_else(|| invalid(format!("provider {provider} field provider: missing")))?;
        if entry["id"] != provider {
            return Err(invalid(format!(
                "provider {provider} field id: identity mismatch"
            )));
        }
        let models = entry["models"]
            .as_object()
            .ok_or_else(|| invalid(format!("provider {provider} field models: missing")))?;
        let mut priced = 0;
        for (id, model) in models {
            if model["id"] != *id {
                return Err(invalid(format!(
                    "provider {provider} model {id} field id: identity mismatch"
                )));
            }
            let Some(cost) = model.get("cost").filter(|v| !v.is_null()) else {
                continue;
            };
            let raw = rates(cost, provider).map_err(|error| model_error(provider, id, error))?;
            if raw.input.is_some() && raw.output.is_some() {
                priced += 1;
            }
            // Exact lookup first; the existing native dated alias is allowed
            // within the same provider only for bundled fallback.
            let base = bootstrap.price_for(provider, id).unwrap_or_default();
            let r = overlay_rates(raw, base_rates(base));
            let explicit_tier =
                long_context(cost, provider).map_err(|error| model_error(provider, id, error))?;
            let tier = overlay_tier(explicit_tier, base.long_context);
            let mut price = Price {
                input: r.input,
                output: r.output,
                cache_read: r.cache_read,
                cache_write_5m: r.cache_write_5m,
                cache_write_1h: r.cache_write_1h,
                long_context: tier,
                fast: base.fast,
                web_search_per_1k: base.web_search_per_1k,
            };
            let mut provenance = BTreeMap::new();
            provenance_fields(&serde_json::to_value(base)?, "", "bundled", &mut provenance);
            let explicit = Price {
                input: raw.input,
                output: raw.output,
                cache_read: raw.cache_read,
                cache_write_5m: raw.cache_write_5m,
                cache_write_1h: raw.cache_write_1h,
                long_context: explicit_tier,
                fast: None,
                web_search_per_1k: None,
            };
            provenance_fields(
                &serde_json::to_value(explicit)?,
                "",
                "models_dev",
                &mut provenance,
            );
            if provider != GOOGLE
                && let Some(fast) = model.pointer("/experimental/modes/fast/cost")
            {
                let mut r = rates(fast, provider).map_err(|error| {
                    invalid(format!(
                        "provider {provider} model {id} field experimental.fast: {error}"
                    ))
                })?;
                r.long_context = long_context(fast, provider).map_err(|error| {
                    invalid(format!(
                        "provider {provider} model {id} field experimental.fast: {error}"
                    ))
                })?;
                // Fill only categories with an actual same-model fast fallback,
                // never multiply newly updated ordinary rates implicitly.
                let fallback = match base.fast {
                    Some(FastPrice::Rates { rates }) => rates,
                    Some(FastPrice::Multiplier { multiplier }) => {
                        let mut r = base_rates(base);
                        r.input = r.input.map(|v| v * multiplier);
                        r.output = r.output.map(|v| v * multiplier);
                        r.cache_read = r.cache_read.map(|v| v * multiplier);
                        r.cache_write_5m = r.cache_write_5m.map(|v| v * multiplier);
                        r.cache_write_1h = r.cache_write_1h.map(|v| v * multiplier);
                        if let Some(mut t) = r.long_context {
                            t.input = t.input.map(|v| v * multiplier);
                            t.output = t.output.map(|v| v * multiplier);
                            t.cache_read = t.cache_read.map(|v| v * multiplier);
                            t.cache_write_5m = t.cache_write_5m.map(|v| v * multiplier);
                            t.cache_write_1h = t.cache_write_1h.map(|v| v * multiplier);
                            r.long_context = Some(t);
                        }
                        r
                    }
                    None => FastRates::default(),
                };
                provenance_fields(
                    &serde_json::to_value(r)?,
                    "fast.rates",
                    "models_dev",
                    &mut provenance,
                );
                r = overlay_rates(r, fallback);
                let fallback_tier = fallback.long_context.filter(|t| {
                    price
                        .long_context
                        .is_some_and(|p| p.threshold_tokens == t.threshold_tokens)
                });
                r.long_context = overlay_tier(r.long_context, fallback_tier);
                price.fast = Some(FastPrice::Rates { rates: r });
            }
            table
                .providers
                .get_mut(provider)
                .expect("provider exists")
                .insert(
                    id.clone(),
                    Row {
                        price,
                        provenance,
                        v2_fetched_at: None,
                    },
                );
        }
        if provider != GOOGLE && priced < 2 {
            return Err(invalid(format!(
                "provider {provider} field cost: insufficient upstream priced models"
            )));
        }
    }
    table.validate()?;
    table.observe_rates(None)?;
    Ok(table)
}

#[derive(Clone, Copy, Default)]
struct TtlRates {
    five_minutes: Option<f64>,
    one_hour: Option<f64>,
}

fn v2_ttl_rates(value: &Value, field: &str) -> io::Result<TtlRates> {
    let mut object = value
        .as_object()
        .ok_or_else(|| invalid(format!("field {field}: invalid cost object")))?;
    for key in ["text", "input", "cache", "write"] {
        let Some(child) = object.get(key) else {
            return Ok(TtlRates::default());
        };
        object = child
            .as_object()
            .ok_or_else(|| invalid(format!("field {field}: invalid {key} object")))?;
    }
    v2_ttl_rates_write(object, &format!("{field}.text.input.cache.write"))
}

fn v2_ttl_rates_write(
    object: &serde_json::Map<String, Value>,
    field: &str,
) -> io::Result<TtlRates> {
    let mut rates = TtlRates::default();
    for (key, target) in [("5m", &mut rates.five_minutes), ("1h", &mut rates.one_hour)] {
        if let Some(value) = object.get(key).filter(|value| !value.is_null()) {
            let rate = value
                .as_f64()
                .ok_or_else(|| invalid(format!("field {field}.{key}: nonnumeric rate")))?;
            validate_rate(rate)
                .map_err(|_| invalid(format!("field {field}.{key}: invalid rate")))?;
            *target = Some(rate);
        }
    }
    Ok(rates)
}

fn v2_context_ttls(cost: &Value, threshold: u64) -> io::Result<Option<TtlRates>> {
    let Some(overrides) = cost
        .pointer("/text/input/overrides")
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    let entries = overrides
        .as_array()
        .ok_or_else(|| invalid("field cost.text.input.overrides: invalid array"))?;
    let mut rates = None;
    for entry in entries {
        let Some(when) = entry.get("when").and_then(Value::as_object) else {
            continue;
        };
        // The override must describe only this context boundary. Other filters
        // (such as speed or service_tier) are distinct prices, not the standard rate.
        if when.len() != 1 {
            continue;
        }
        let Some(context) = when.get("context").and_then(Value::as_object) else {
            continue;
        };
        if context.len() != 1 {
            continue;
        }
        let Some(gt) = context.get("gt") else {
            continue;
        };
        let boundary = gt
            .as_u64()
            .or_else(|| {
                gt.as_f64().and_then(|number| {
                    (number > 0.0 && number < u64::MAX as f64 && number.fract() == 0.0)
                        .then_some(number as u64)
                })
            })
            .filter(|size| *size > 0)
            .ok_or_else(|| {
                invalid("field cost.text.input.overrides[].when.context.gt: invalid boundary")
            })?;
        if boundary != threshold {
            continue;
        }
        if rates.is_some() {
            return Err(invalid(
                "field cost.text.input.overrides: duplicate context boundary",
            ));
        }
        let cache_write = match entry.get("cache") {
            None | Some(Value::Null) => None,
            Some(cache) => cache
                .as_object()
                .ok_or_else(|| {
                    invalid("field cost.text.input.overrides[].cache: invalid cache object")
                })?
                .get("write"),
        };
        rates = Some(match cache_write {
            None | Some(Value::Null) => TtlRates::default(),
            Some(write) => {
                let field = "cost.text.input.overrides[].cache.write";
                let object = write
                    .as_object()
                    .ok_or_else(|| invalid(format!("field {field}: invalid write object")))?;
                v2_ttl_rates_write(object, field)?
            }
        });
    }
    Ok(rates)
}

fn cache_write_path(one_hour: bool) -> &'static str {
    if one_hour {
        "cache_write_1h"
    } else {
        "cache_write_5m"
    }
}

fn copy_v2_category(target: &mut Row, previous: &Row, path: &str) {
    if previous.provenance.get(path).map(String::as_str) != Some("models_dev_v2")
        || target.provenance.get(path).map(String::as_str) == Some("models_dev")
    {
        return;
    }
    match path {
        "cache_write_5m" => {
            let Some(value) = previous.price.cache_write_5m else {
                return;
            };
            target.price.cache_write_5m = Some(value);
        }
        "cache_write_1h" => {
            let Some(value) = previous.price.cache_write_1h else {
                return;
            };
            target.price.cache_write_1h = Some(value);
        }
        "long_context.cache_write_5m" => {
            let (Some(new), Some(old)) =
                (&mut target.price.long_context, previous.price.long_context)
            else {
                return;
            };
            if new.threshold_tokens != old.threshold_tokens {
                return;
            }
            let Some(value) = old.cache_write_5m else {
                return;
            };
            new.cache_write_5m = Some(value);
        }
        "long_context.cache_write_1h" => {
            let (Some(new), Some(old)) =
                (&mut target.price.long_context, previous.price.long_context)
            else {
                return;
            };
            if new.threshold_tokens != old.threshold_tokens {
                return;
            }
            let Some(value) = old.cache_write_1h else {
                return;
            };
            new.cache_write_1h = Some(value);
        }
        _ => return,
    }
    target
        .provenance
        .insert(path.into(), "models_dev_v2".into());
    target.v2_fetched_at = previous.v2_fetched_at;
}

fn preserve_v2_supplement(table: &mut EffectiveTable, previous: Option<&EffectiveTable>) {
    let Some(previous) = previous else { return };
    let (Some(current_rows), Some(previous_rows)) = (
        table.providers.get_mut("anthropic"),
        previous.providers.get("anthropic"),
    ) else {
        return;
    };
    for (id, prior) in previous_rows {
        let Some(current) = current_rows.get_mut(id) else {
            continue;
        };
        for path in [
            "cache_write_5m",
            "cache_write_1h",
            "long_context.cache_write_5m",
            "long_context.cache_write_1h",
        ] {
            copy_v2_category(current, prior, path);
        }
    }
}

/// Apply only explicit Anthropic cache TTLs from the optional schema-2
/// supplement. The required v1 catalog remains independently usable.
pub fn supplement_v2(
    table: &mut EffectiveTable,
    v1_body: &[u8],
    v2_body: &[u8],
    fetched_at: u64,
    previous: Option<&EffectiveTable>,
) -> io::Result<()> {
    if v2_body.len() as u64 > MAX_BODY {
        return Err(invalid("models.dev v2 field response: too large"));
    }
    let api_v2: Value = serde_json::from_slice(v2_body)
        .map_err(|error| invalid(format!("models.dev v2 field JSON: {error}")))?;
    let provider = api_v2
        .get("anthropic")
        .ok_or_else(|| invalid("provider anthropic field provider: missing in v2"))?;
    if provider.get("id").and_then(Value::as_str) != Some("anthropic") {
        return Err(invalid(
            "provider anthropic field id: identity mismatch in v2",
        ));
    }
    let models = provider
        .get("models")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("provider anthropic field models: missing in v2"))?;
    let api_v1: Value = serde_json::from_slice(v1_body)
        .map_err(|error| invalid(format!("models.dev v1 field JSON: {error}")))?;
    let v1_models = api_v1
        .pointer("/anthropic/models")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("provider anthropic field models: missing in v1"))?;
    let rows = table
        .providers
        .get_mut("anthropic")
        .ok_or_else(|| invalid("provider anthropic field cache: missing"))?;

    for (id, model) in models {
        // Key/model mismatches and v2 aliases are ignored. Only exact IDs in
        // the merged v1/bootstrap table can receive this supplement.
        if model.get("id").and_then(Value::as_str) != Some(id.as_str()) {
            eprintln!(
                "semon: ignored models.dev v2 provider anthropic model {id} field id: mismatch"
            );
            if let (Some(current), Some(prior)) = (
                rows.get_mut(id),
                previous
                    .and_then(|table| table.providers.get("anthropic"))
                    .and_then(|rows| rows.get(id)),
            ) {
                for path in [
                    "cache_write_5m",
                    "cache_write_1h",
                    "long_context.cache_write_5m",
                    "long_context.cache_write_1h",
                ] {
                    copy_v2_category(current, prior, path);
                }
            }
            continue;
        }
        let Some(current) = rows.get_mut(id) else {
            continue;
        };
        let Some(cost) = model.get("cost") else {
            eprintln!(
                "semon: ignored models.dev v2 provider anthropic model {id} field cost: missing"
            );
            if let Some(prior) = previous
                .and_then(|table| table.providers.get("anthropic"))
                .and_then(|rows| rows.get(id))
            {
                for path in [
                    "cache_write_5m",
                    "cache_write_1h",
                    "long_context.cache_write_5m",
                    "long_context.cache_write_1h",
                ] {
                    copy_v2_category(current, prior, path);
                }
            }
            continue;
        };
        let base = match v2_ttl_rates(cost, "cost") {
            Ok(rates) => rates,
            Err(error) => {
                eprintln!("semon: ignored models.dev v2 provider anthropic model {id} {error}");
                if let Some(prior) = previous
                    .and_then(|table| table.providers.get("anthropic"))
                    .and_then(|rows| rows.get(id))
                {
                    for path in [
                        "cache_write_5m",
                        "cache_write_1h",
                        "long_context.cache_write_5m",
                        "long_context.cache_write_1h",
                    ] {
                        copy_v2_category(current, prior, path);
                    }
                }
                continue;
            }
        };

        for (one_hour, value) in [(false, base.five_minutes), (true, base.one_hour)] {
            let path = cache_write_path(one_hour);
            if let Some(value) = value
                && current.provenance.get(path).map(String::as_str) != Some("models_dev")
            {
                if one_hour {
                    current.price.cache_write_1h = Some(value);
                } else {
                    current.price.cache_write_5m = Some(value);
                }
                current
                    .provenance
                    .insert(path.into(), "models_dev_v2".into());
                current.v2_fetched_at = Some(fetched_at);
            }
        }

        // Context cache-write tiers are useful only at the exact v1 boundary.
        let v1_cost = v1_models.get(id).and_then(|model| model.get("cost"));
        let v1_threshold = v1_cost
            .and_then(|cost| long_context(cost, "anthropic").ok().flatten())
            .map(|tier| tier.threshold_tokens);
        let Some(threshold) = v1_threshold else {
            continue;
        };
        let tier = match v2_context_ttls(cost, threshold) {
            Ok(Some(rates)) => rates,
            Ok(None) => continue,
            Err(error) => {
                eprintln!("semon: ignored models.dev v2 provider anthropic model {id} {error}");
                if let Some(prior) = previous
                    .and_then(|table| table.providers.get("anthropic"))
                    .and_then(|rows| rows.get(id))
                {
                    for path in ["long_context.cache_write_5m", "long_context.cache_write_1h"] {
                        copy_v2_category(current, prior, path);
                    }
                }
                continue;
            }
        };
        let Some(price_tier) = current
            .price
            .long_context
            .as_mut()
            .filter(|tier| tier.threshold_tokens == threshold)
        else {
            continue;
        };
        for (one_hour, value) in [(false, tier.five_minutes), (true, tier.one_hour)] {
            let path = if one_hour {
                "long_context.cache_write_1h"
            } else {
                "long_context.cache_write_5m"
            };
            if let Some(value) = value
                && current.provenance.get(path).map(String::as_str) != Some("models_dev")
            {
                if one_hour {
                    price_tier.cache_write_1h = Some(value);
                } else {
                    price_tier.cache_write_5m = Some(value);
                }
                current
                    .provenance
                    .insert(path.into(), "models_dev_v2".into());
                current.v2_fetched_at = Some(fetched_at);
            }
        }
    }
    table.validate()?;
    table.seal()?;
    Ok(())
}

fn read_pricing_file<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = fs::File::open(path)?;
    let mut body = Vec::new();
    file.take(MAX_BODY + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_BODY {
        return Err(invalid("pricing JSON file too large"));
    }
    Ok(serde_json::from_slice(&body)?)
}

pub(crate) fn read_cache(path: &Path) -> io::Result<EffectiveTable> {
    let mut table: EffectiveTable = read_pricing_file(path)?;
    table.validate()?;
    if table.fingerprint_for(CACHE_FINGERPRINT_VERSION)? != table.fingerprint {
        return Err(invalid("pricing fingerprint mismatch"));
    }
    table.seal()?;
    Ok(table)
}

fn encode_cache(table: &EffectiveTable) -> io::Result<Vec<u8>> {
    let mut cache = table.clone();
    cache.fingerprint = table.fingerprint_for(CACHE_FINGERPRINT_VERSION)?;
    let bytes = serde_json::to_vec(&cache)?;
    if bytes.len() as u64 > MAX_BODY {
        return Err(invalid("normalized pricing cache too large"));
    }
    Ok(bytes)
}

pub fn persist(path: &Path, table: &EffectiveTable) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("missing pricing cache directory"))?;
    fs::create_dir_all(parent)?;
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        let bytes = encode_cache(table)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        fs::File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

trait Fetcher {
    fn fetch(&self) -> io::Result<Vec<u8>>;
    fn fetch_v2(&self) -> io::Result<Vec<u8>> {
        Err(invalid("optional models.dev v2 endpoint unavailable"))
    }
}
struct HttpFetcher;
fn fetch_url(url: &str) -> io::Result<Vec<u8>> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| invalid("pricing HTTP client unavailable"))?;
    let response = client
        .get(url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|_| invalid(format!("pricing request failed for {url}")))?;
    if response.content_length().is_some_and(|n| n > MAX_BODY) {
        return Err(invalid(format!("pricing response too large for {url}")));
    }
    let mut body = Vec::new();
    response.take(MAX_BODY + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_BODY {
        return Err(invalid(format!("pricing response too large for {url}")));
    }
    Ok(body)
}
impl Fetcher for HttpFetcher {
    fn fetch(&self) -> io::Result<Vec<u8>> {
        fetch_url("https://models.dev/api.json")
    }
    fn fetch_v2(&self) -> io::Result<Vec<u8>> {
        fetch_url("https://models.dev/experimental/v2.0/api.json")
    }
}

fn lock_cache(path: &Path) -> io::Result<fs::File> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("missing cache directory"))?;
    fs::create_dir_all(parent)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn refresh(path: &Path, fetcher: &impl Fetcher) -> io::Result<EffectiveTable> {
    let _lock = lock_cache(path)?;
    let previous = match read_cache(path) {
        Ok(table) => Some(table),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let body = fetcher.fetch()?;
    let v2 = fetcher.fetch_v2();
    let fetched_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis()
        .try_into()
        .map_err(|_| invalid("invalid observation time"))?;
    if previous
        .as_ref()
        .is_some_and(|prior| prior.fetched_at > fetched_at)
    {
        return Err(invalid("pricing observation clock did not advance"));
    }
    let mut table = adapt(&body, fetched_at)?;
    match v2 {
        Ok(v2) => {
            let mut candidate = table.clone();
            match supplement_v2(&mut candidate, &body, &v2, fetched_at, previous.as_ref()) {
                Ok(()) => table = candidate,
                Err(error) => {
                    eprintln!(
                        "semon: optional models.dev v2 refresh failed ({error}); retaining prior TTL supplement"
                    );
                    preserve_v2_supplement(&mut table, previous.as_ref());
                }
            }
        }
        Err(error) => {
            eprintln!(
                "semon: optional models.dev v2 refresh failed ({error}); retaining prior TTL supplement"
            );
            preserve_v2_supplement(&mut table, previous.as_ref());
        }
    }
    table.validate()?;
    table.observe_rates(previous.as_ref())?;
    if previous.as_ref().is_some_and(|prior| {
        prior.fetched_at == fetched_at && prior.fingerprint != table.fingerprint
    }) {
        return Err(invalid("distinct prices at the same observation time"));
    }
    // A disk failure is an unsuccessful update. The old table remains active.
    persist(path, &table)?;
    Ok(table)
}

static INITIALIZED: OnceLock<PathBuf> = OnceLock::new();
/// Load validated local reference data once, with no network I/O. Call before
/// admitting consumers. One-shot commands may use this without starting threads.
pub fn initialize(data_dir: &Path) {
    INITIALIZED.get_or_init(|| {
        let path = data_dir.join(CACHE_FILE);
        match read_cache(&path) {
            Ok(table) => install(table),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => eprintln!("semon: invalid pricing history; usage has no verified rates"),
        }
        path
    });
}

/// Load the cache from Semon's existing XDG state directory.
pub fn initialize_default() {
    initialize(&crate::state_dir());
}
/// Long-running standalone Semon entrypoint.
pub fn start_default_refresh() {
    start_refresh(&crate::state_dir());
}

static STARTED: OnceLock<()> = OnceLock::new();
#[derive(Default)]
struct IndexRegistry {
    entries: BTreeMap<PathBuf, Instant>,
    wake_epoch: u64,
}
impl IndexRegistry {
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|path, touched| {
            let age = now.saturating_duration_since(*touched);
            age < INDEX_RETIRE_AFTER && path.is_file()
        });
    }

    fn register(&mut self, path: PathBuf, now: Instant) -> bool {
        self.prune(now);
        let newly_registered = !self.entries.contains_key(&path);
        self.entries.insert(path, now);
        if self.entries.len() > MAX_INDEXES
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, touched)| **touched)
                .map(|(path, _)| path.clone())
        {
            self.entries.remove(&oldest);
        }
        if newly_registered {
            self.wake_epoch = self.wake_epoch.wrapping_add(1);
        }
        newly_registered
    }
}

static INDEXES: OnceLock<(Mutex<IndexRegistry>, Condvar)> = OnceLock::new();
fn registry() -> &'static (Mutex<IndexRegistry>, Condvar) {
    INDEXES.get_or_init(|| (Mutex::new(IndexRegistry::default()), Condvar::new()))
}

/// A new index wakes the worker; re-registering one only refreshes its LRU age.
/// The process-local set is capped; persistent SQLite cursors remain authoritative.
pub(crate) fn register_index(path: PathBuf) {
    let (state, wake) = registry();
    let newly_registered = state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(path, Instant::now());
    if newly_registered {
        wake.notify_one();
    }
}

/// Wake a parked projection worker after a writer may have enqueued an owner.
pub(crate) fn notify_reprice() {
    let (state, wake) = registry();
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    state.wake_epoch = state.wake_epoch.wrapping_add(1);
    wake.notify_one();
}

fn reprice_worker() {
    loop {
        let (state_lock, wake) = registry();
        let mut state = state_lock.lock().unwrap_or_else(|e| e.into_inner());
        state.prune(Instant::now());
        let mut observed_epoch = state.wake_epoch;
        if state.entries.is_empty() {
            let epoch = state.wake_epoch;
            let (next, _) = wake
                .wait_timeout_while(state, WORKER_FALLBACK_WAKE, |state| {
                    state.entries.is_empty() && state.wake_epoch == epoch
                })
                .unwrap_or_else(|error| error.into_inner());
            state = next;
            state.prune(Instant::now());
            observed_epoch = state.wake_epoch;
        }
        let paths: Vec<_> = state.entries.keys().cloned().collect();
        drop(state);

        let table = snapshot();
        let mut progress = false;
        for path in paths {
            match crate::events::store::reprice::step(&path, Arc::clone(&table)) {
                Ok(changed) => progress |= changed,
                Err(error) => {
                    // Failure is retried; it must never discard native facts.
                    eprintln!("semon: derived cost refresh deferred: {error}");
                }
            }
        }
        if !progress {
            let (state_lock, wake) = registry();
            let state = state_lock.lock().unwrap_or_else(|e| e.into_inner());
            if state.wake_epoch != observed_epoch {
                continue;
            }
            let epoch = observed_epoch;
            let _ = wake
                .wait_timeout_while(state, WORKER_FALLBACK_WAKE, |state| {
                    state.wake_epoch == epoch
                })
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}

/// Start exactly one process-wide background refresh and repricing worker.
/// Foreground reads only clone an immutable Arc; they never wait for HTTP.
pub fn start_refresh(data_dir: &Path) {
    initialize(data_dir);
    STARTED.get_or_init(|| {
        let path=INITIALIZED.get().expect("pricing initialized").clone();
        let off=std::env::var("SEMON_PRICING_REFRESH").ok().as_deref()==Some("off");
        if !off {
            let interval=std::env::var("SEMON_PRICING_REFRESH_SECS").ok().and_then(|v|v.parse::<u64>().ok()).filter(|s|*s>0).unwrap_or(INTERVAL);
            if std::thread::Builder::new().name("semon-prices".into()).spawn(move || loop {
                let delay=match refresh(&path,&HttpFetcher) {
                    Ok(table)=>{install(table);interval},
                    Err(error)=>{eprintln!("semon: pricing refresh failed ({error}); retaining last-known-good prices");RETRY},
                };
                std::thread::sleep(Duration::from_secs(delay));
            }).is_err() { eprintln!("semon: pricing refresh worker unavailable"); }
        }
        if std::thread::Builder::new()
            .name("semon-reprice".into())
            .spawn(reprice_worker)
            .is_err()
        {
            eprintln!("semon: pricing projection worker unavailable");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        events::{BillingUsage, MessageUsage},
        pricing::CostBuild,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    const FIXTURE: &[u8] = include_bytes!("fixtures/models-dev.json");
    const V2_FIXTURE: &[u8] = include_bytes!("fixtures/models-dev-v2.json");
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fn path() -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "semon-pricing-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
            .join("prices.json")
    }
    #[test]
    fn normalized_intervals_align_components_boundaries_and_gateway() {
        use history::{Interval, Series};

        let series = |kind, threshold, from, to, amount, source: &str| Series {
            selector: Selector {
                kind,
                threshold,
                fast: false,
            },
            intervals: vec![Interval {
                valid_from: from,
                valid_to: to,
                learned_at: from,
                effective_date_source: None,
                amount,
                source: source.into(),
            }],
        };
        let mut table = bundled();
        table.history.entry("openai".into()).or_default().insert(
            "fixture-20260101".into(),
            vec![
                series(Kind::Boundary, Some(100), 10, None, 100.0, "models_dev"),
                series(Kind::Input, None, 20, Some(50), 1.0, "models_dev"),
                series(Kind::Output, None, 30, Some(50), 2.0, "models_dev"),
                series(Kind::Input, Some(100), 40, Some(50), 3.0, "models_dev"),
            ],
        );
        table.history.entry("anthropic".into()).or_default().insert(
            "fixture".into(),
            vec![
                series(Kind::Input, None, 10, None, 1.0, "models_dev"),
                series(Kind::CacheWrite5m, None, 30, Some(40), 1.5, "models_dev_v2"),
            ],
        );
        add_bundled_google_history(&mut table);
        let rows = normalize_recorded_rates(&table);
        let openai: Vec<_> = rows.iter().filter(|r| r.provider == "openai").collect();
        let intervals: std::collections::BTreeSet<_> =
            openai.iter().map(|r| (r.valid_from, r.valid_to)).collect();
        assert_eq!(
            intervals.into_iter().collect::<Vec<_>>(),
            [(20, Some(30)), (30, Some(40)), (40, Some(50))]
        );
        let sentinels: Vec<_> = openai
            .iter()
            .filter(|r| r.rate_status == "missing")
            .collect();
        assert_eq!(sentinels.len(), 2);
        assert!(sentinels.iter().all(|r| r.kind == "input"
            && r.threshold_tokens == Some(100)
            && r.usd_per_unit == 0.0));
        let proxies: Vec<_> = rows.iter().filter(|r| r.is_proxy).collect();
        assert_eq!(openai.len(), proxies.len());
        for (native, proxy) in openai.into_iter().zip(proxies) {
            assert_eq!(
                proxy,
                &RecordedRate {
                    provider: "proxy:openai".into(),
                    model: "onsager/codex/fixture-20260101".into(),
                    is_proxy: true,
                    source: "proxy".into(),
                    ..native.clone()
                }
            );
            assert_eq!(native.model_alias, "fixture");
        }
        assert!(rows.iter().any(|r| r.provider == "anthropic"
            && r.kind == "input"
            && r.valid_from == 30
            && r.valid_to == Some(40)));
        assert!(
            rows.iter()
                .any(|r| r.kind == "cache_write_5m" && r.source == "models_dev_v2")
        );
        let google: Vec<_> = rows.iter().filter(|r| r.provider == GOOGLE).collect();
        assert!(!google.is_empty());
        assert!(google.iter().all(|r| r.source == "bundled_google"));
    }

    fn fixture() -> Value {
        serde_json::from_slice(FIXTURE).unwrap()
    }
    fn table(value: Value) -> EffectiveTable {
        adapt(&serde_json::to_vec(&value).unwrap(), 10).unwrap()
    }

    #[test]
    fn gateway_codex_uses_dated_openai_rates_and_records_them_as_proxy() {
        let mut catalog = fixture();
        let models = [
            ("gpt-6.2-sol", 2.0, 10.0, 0.1),
            ("gpt-6.2-astra", 8.0, 40.0, 0.4),
            ("gpt-6-luna", 0.1, 0.5, 0.01),
        ];
        for (id, input, output, cache_read) in models {
            catalog["openai"]["models"][id] = serde_json::json!({
                "id": id, "cost": {"input": input, "output": output, "cache_read": cache_read}
            });
        }
        // The gateway namespace selects OpenAI even when another provider
        // lists the same bare ID.
        catalog["anthropic"]["models"]["gpt-6.2-sol"] = serde_json::json!({
            "id": "gpt-6.2-sol", "cost": {"input": 99, "output": 99}
        });
        let table = Arc::new(table(catalog));
        let recorded = recorded_rates(&recorded_snapshot(&table), &table.fingerprint).unwrap();
        for (id, input, output, cache_read) in models {
            let gateway = format!("onsager/codex/{id}");
            assert!(table.execution_price("openai", &gateway, 9).is_none());
            assert_eq!(
                table.execution_price("anthropic", &gateway, 10),
                table.execution_price("openai", id, 10)
            );
            for (kind, expected) in [
                ("input", input),
                ("output", output),
                ("cache_read", cache_read),
            ] {
                let direct = recorded
                    .iter()
                    .find(|rate| rate.provider == "openai" && rate.model == id && rate.kind == kind)
                    .unwrap();
                let proxy = recorded
                    .iter()
                    .find(|rate| rate.model == gateway && rate.kind == kind)
                    .unwrap();
                assert_eq!(proxy.provider, "proxy:openai");
                assert_eq!(proxy.usd_per_unit, expected);
                assert_eq!(proxy.valid_from, direct.valid_from);
                assert_eq!(proxy.valid_to, direct.valid_to);
            }
            let mut billing = BillingUsage {
                input: 100,
                output: 20,
                cache_read: 30,
                timestamp: Some(10),
                ..Default::default()
            };
            let mut cost = CostBuild::with_table(table.clone());
            cost.observe("anthropic", Some(&gateway), &billing);
            let expected = (100.0 * input + 20.0 * output + 30.0 * cache_read) / 1_000_000.0;
            assert!((cost.finish_step().list.unwrap() - expected).abs() < 1e-12);

            billing.cache_unknown = true;
            let mut unknown = CostBuild::with_table(table.clone());
            unknown.observe("anthropic", Some(&gateway), &billing);
            assert_eq!(unknown.finish_step(), Default::default());
        }
        for id in [
            "unknown-model",
            "claude-haiku-5-5",
            "nested/gpt-6.2-sol",
            "gpt-6.2-sol[1m]",
        ] {
            assert!(
                table
                    .execution_price("openai", &format!("onsager/codex/{id}"), 10)
                    .is_none()
            );
        }
    }

    #[test]
    fn unchanged_rate_cache_gets_a_new_valuation_fingerprint() {
        let path = path();
        let mut previous = table(fixture());
        previous.fingerprint = previous.fingerprint_for(6).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Before lookup rules v7, the valuation fingerprint was also the disk checksum.
        let before = serde_json::to_vec(&previous).unwrap();
        fs::write(&path, &before).unwrap();

        let current = read_cache(&path).unwrap();
        assert_eq!(current.fetched_at, previous.fetched_at);
        assert_ne!(current.fingerprint, previous.fingerprint);
        let gateway = "onsager/codex/gpt-6-luna";
        let dated = current.execution_price("openai", gateway, 10).unwrap();
        assert_eq!(dated.input, Some(0.1));
        assert!(current.execution_price("openai", gateway, 9).is_none());
        assert_eq!(fs::read(&path).unwrap(), before);

        let mut catalog = fixture();
        catalog["openai"]["models"]["gpt-6-luna"]["cost"]["input"] = 0.3.into();
        let refreshed =
            refresh(&path, &Offline(Ok(serde_json::to_vec(&catalog).unwrap()))).unwrap();
        let reloaded = read_cache(&path).unwrap();
        assert_eq!(reloaded.fingerprint, refreshed.fingerprint);
        assert_eq!(reloaded.execution_price("openai", gateway, 10), Some(dated));
        assert_eq!(
            reloaded
                .execution_price("openai", gateway, refreshed.fetched_at as i64)
                .unwrap()
                .input,
            Some(0.3)
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn legacy_current_price_file_allows_a_fresh_rate_history() {
        let scratch = path();
        let dir = scratch.parent().unwrap();
        let legacy = dir.join("models-dev-pricing.json");
        let path = dir.join(CACHE_FILE);
        fs::create_dir_all(dir).unwrap();
        let mut previous = serde_json::to_value(table(fixture())).unwrap();
        previous["version"] = 1.into();
        previous.as_object_mut().unwrap().remove("history");
        let before = serde_json::to_vec(&previous).unwrap();
        fs::write(&legacy, &before).unwrap();

        // Offline startup only checks for the dated cache.
        assert_eq!(
            read_cache(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let gateway = "onsager/codex/gpt-6-luna";
        assert!(bundled().execution_price("openai", gateway, 10).is_none());

        let first = refresh(&path, &Offline(Ok(FIXTURE.to_vec()))).unwrap();
        let restored = read_cache(&path).unwrap();
        let observed_at = first.fetched_at as i64;
        assert_eq!(restored.fingerprint, first.fingerprint);
        assert!(
            restored
                .execution_price("openai", gateway, observed_at - 1)
                .is_none()
        );
        assert_eq!(
            restored
                .execution_price("openai", gateway, observed_at)
                .unwrap()
                .input,
            Some(0.1)
        );
        assert_eq!(fs::read(&legacy).unwrap(), before);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn v1_validates_only_recognized_context_tiers() {
        let mut catalog = fixture();
        catalog["anthropic"]["models"]["claude-new"] = serde_json::json!({
            "id":"claude-new","cost":{"input":7,"tiers":[
                {"tier":{"size":"unknown"},"input":"ignored"},
                {"tier":{"type":42},"input":"ignored"},
                {"tier":{"type":"context","size":200000},"input":11}
            ]}
        });
        let effective = adapt(&serde_json::to_vec(&catalog).unwrap(), 100).unwrap();
        let price = effective.price_for("anthropic", "claude-new").unwrap();
        assert_eq!(price.input, Some(7.0));
        let tier = price.long_context.unwrap();
        assert_eq!(tier.threshold_tokens, 200_000);
        assert_eq!(tier.input, Some(11.0));

        catalog["anthropic"]["models"]["claude-new"]["cost"]["tiers"][2]["tier"]["size"] =
            Value::from("200000");
        let error = adapt(&serde_json::to_vec(&catalog).unwrap(), 100).unwrap_err();
        assert!(error.to_string().contains("invalid boundary"));
    }

    #[test]
    fn v2_ttl_supplement_prices_new_exact_anthropic_ids_and_context_overrides() {
        let mut v1 = fixture();
        v1["anthropic"]["models"]["claude-new"] = serde_json::json!({
            "id":"claude-new",
            "cost":{
                "input":7,"output":11,"cache_write":9,
                "tiers":[
                    {"tier":{"type":"image","size":1},"input":"ignored"},
                    {"tier":{"type":"context","size":272000},"input":10,"output":15}
                ],
                "future_metric":{"not_a_rate":"ignored"}
            }
        });
        v1["anthropic"]["models"]["claude-opus-5-5"]["cost"]["cache_write_5m"] = Value::from(2.0);
        let v1_body = serde_json::to_vec(&v1).unwrap();
        let mut v2: Value = serde_json::from_slice(V2_FIXTURE).unwrap();
        v2["anthropic"]["models"]["claude-opus-5-5"] = serde_json::json!({
            "id":"claude-opus-5-5",
            "cost":{"text":{"input":{"cache":{"write":{"5m":9.0,"1h":10.0}}}}}
        });
        let mut effective = adapt(&v1_body, 100).unwrap();
        supplement_v2(
            &mut effective,
            &v1_body,
            &serde_json::to_vec(&v2).unwrap(),
            200,
            None,
        )
        .unwrap();

        let new = effective.price_for("anthropic", "claude-new").unwrap();
        assert_eq!(new.cache_write_5m, Some(3.75));
        assert_eq!(new.cache_write_1h, Some(6.0));
        let long = new.long_context.unwrap();
        assert_eq!(long.threshold_tokens, 272_000);
        assert_eq!(long.cache_write_5m, Some(5.5));
        assert_eq!(long.cache_write_1h, Some(8.0));
        let row = &effective.providers["anthropic"]["claude-new"];
        assert_eq!(row.provenance["cache_write_5m"], "models_dev_v2");
        assert_eq!(
            row.provenance["long_context.cache_write_5m"],
            "models_dev_v2"
        );
        assert_eq!(
            row.provenance["long_context.cache_write_1h"],
            "models_dev_v2"
        );
        assert_eq!(row.v2_fetched_at, Some(200));

        effective.fetched_at = 200;
        effective.observe_rates(None).unwrap();
        for kind in [Kind::CacheWrite5m, Kind::CacheWrite1h] {
            let series = effective.history["anthropic"]["claude-new"]
                .iter()
                .find(|series| {
                    series.selector.kind == kind && series.selector.threshold == Some(272_000)
                })
                .unwrap();
            assert_eq!(series.intervals[0].valid_from, 200);
            assert_eq!(series.intervals[0].valid_to, None);
        }
        let usage = MessageUsage {
            model: Some("claude-new".into()),
            billing: BillingUsage {
                timestamp: Some(201),
                cache_write_5m: 1_000_000,
                prompt_size: 1_000_000,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut cost = CostBuild::with_table(Arc::new(effective.clone()));
        cost.message(&usage);
        assert_eq!(cost.finish().usd, Some(5.5));
        let mut cost = CostBuild::with_table(Arc::new(effective.clone()));
        cost.message(&usage);
        let priced = cost.finish_step();
        assert_eq!(priced.cache_write, Some(5.5));
        assert_eq!(priced.list, Some(5.5));

        // Explicit v1 category data outranks the optional v2 field.
        let opus = &effective.providers["anthropic"]["claude-opus-5-5"];
        assert_eq!(opus.price.cache_write_5m, Some(2.0));
        assert_eq!(opus.provenance["cache_write_5m"], "models_dev");
        // The same model ID in OpenAI, and an Anthropic alias absent from v1,
        // are not mapped from the supplement.
        assert!(effective.price_for("openai", "claude-new").is_none());
        assert!(
            effective
                .providers
                .get("anthropic")
                .is_none_or(|rows| !rows.contains_key("claude-new-alias"))
        );

        let used = MessageUsage {
            model: Some("claude-new".into()),
            billing: BillingUsage {
                timestamp: Some(200),
                cache_write_5m: 100_000,
                prompt_size: 100_000,
                ..Default::default()
            },
            ..Default::default()
        };
        let effective = Arc::new(effective);
        let mut cost = CostBuild::with_table(Arc::clone(&effective));
        cost.message(&used);
        assert_eq!(cost.finish().usd, Some(0.375));
        let mut long = used;
        long.billing.cache_write_5m = 1_000_000;
        long.billing.prompt_size = 1_000_000;
        let mut cost = CostBuild::with_table(effective);
        cost.message(&long);
        assert_eq!(cost.finish().usd, Some(5.5));
    }

    #[test]
    fn v2_context_overrides_require_exact_unfiltered_integer_threshold_and_valid_rates() {
        let cost = serde_json::json!({"text":{"input":{"overrides":[
            {"when":{"context":{"gt":272000.0}},"cache":{"write":{"5m":5.5,"1h":8}}},
            {"when":{"context":{"gt":272000},"speed":"fast"},"cache":{"write":{"5m":99}}},
            {"when":{"context":{"gt":272000,"lte":500000}},"cache":{"write":{"5m":99}}},
            {"when":{"context":{"gt":300000}},"cache":{"write":{"5m":99}}},
            {"when":{"speed":"fast"},"cache":{"write":{"5m":99}}}
        ]}}});
        let rates = v2_context_ttls(&cost, 272_000).unwrap().unwrap();
        assert_eq!(rates.five_minutes, Some(5.5));
        assert_eq!(rates.one_hour, Some(8.0));
        assert!(v2_context_ttls(&cost, 100_000).unwrap().is_none());

        let mut duplicate = cost.clone();
        duplicate["text"]["input"]["overrides"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"when":{"context":{"gt":272000}}}));
        assert!(v2_context_ttls(&duplicate, 272_000).is_err());

        for gt in [
            serde_json::json!("272000"),
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(272000.5),
            Value::Null,
        ] {
            let mut malformed = cost.clone();
            malformed["text"]["input"]["overrides"][0]["when"]["context"]["gt"] = gt;
            assert!(v2_context_ttls(&malformed, 272_000).is_err());
        }

        for cache in [
            serde_json::json!("bad"),
            serde_json::json!({"write":"bad"}),
            serde_json::json!({"write":{"5m":"bad"}}),
        ] {
            let mut malformed = cost.clone();
            malformed["text"]["input"]["overrides"][0]["cache"] = cache;
            assert!(v2_context_ttls(&malformed, 272_000).is_err());
        }

        for cache in [
            Value::Null,
            serde_json::json!({}),
            serde_json::json!({"write":null}),
        ] {
            let mut no_rates = cost.clone();
            no_rates["text"]["input"]["overrides"][0]["cache"] = cache;
            let rates = v2_context_ttls(&no_rates, 272_000).unwrap().unwrap();
            assert_eq!(rates.five_minutes, None);
            assert_eq!(rates.one_hour, None);
        }
    }

    #[test]
    fn optional_v2_failure_and_invalid_entries_keep_prior_ttl_while_v1_advances() {
        let mut v1 = fixture();
        v1["anthropic"]["models"]["claude-new"] = serde_json::json!({
            "id":"claude-new","cost":{"input":7,"output":11,"cache_write":9}
        });
        let v1_body = serde_json::to_vec(&v1).unwrap();
        let mut prior = adapt(&v1_body, 100).unwrap();
        supplement_v2(&mut prior, &v1_body, V2_FIXTURE, 200, None).unwrap();

        let mut changed_v1 = v1.clone();
        changed_v1["anthropic"]["models"]["claude-new"]["cost"]["input"] = Value::from(9.0);
        let changed_body = serde_json::to_vec(&changed_v1).unwrap();
        let mut updated = adapt(&changed_body, 300).unwrap();
        preserve_v2_supplement(&mut updated, Some(&prior));
        assert_eq!(
            updated.price_for("anthropic", "claude-new").unwrap().input,
            Some(9.0)
        );
        let cached = &updated.providers["anthropic"]["claude-new"];
        assert_eq!(cached.price.cache_write_5m, Some(3.75));
        assert_eq!(cached.v2_fetched_at, Some(200));

        let mut invalid_v2: Value = serde_json::from_slice(V2_FIXTURE).unwrap();
        invalid_v2["anthropic"]["models"]["claude-new"]["cost"]["text"]["input"]["cache"]["write"]
            ["5m"] = Value::from("bad");
        let mut candidate = adapt(&changed_body, 400).unwrap();
        supplement_v2(
            &mut candidate,
            &changed_body,
            &serde_json::to_vec(&invalid_v2).unwrap(),
            500,
            Some(&prior),
        )
        .unwrap();
        let row = &candidate.providers["anthropic"]["claude-new"];
        assert_eq!(row.price.input, Some(9.0));
        assert_eq!(row.price.cache_write_5m, Some(3.75));
        assert_eq!(row.v2_fetched_at, Some(200));
    }

    struct Responses {
        primary: Vec<u8>,
        supplement: Option<Vec<u8>>,
    }
    impl Fetcher for Responses {
        fn fetch(&self) -> io::Result<Vec<u8>> {
            Ok(self.primary.clone())
        }
        fn fetch_v2(&self) -> io::Result<Vec<u8>> {
            self.supplement
                .clone()
                .ok_or_else(|| invalid("optional v2 fixture failure"))
        }
    }

    #[test]
    fn refresh_commits_valid_v1_when_optional_v2_fetch_fails() {
        let path = path();
        let mut v1 = fixture();
        v1["anthropic"]["models"]["claude-new"] = serde_json::json!({
            "id":"claude-new","cost":{"input":7,"output":11,"cache_write":9}
        });
        let first_body = serde_json::to_vec(&v1).unwrap();
        let first = refresh(
            &path,
            &Responses {
                primary: first_body,
                supplement: Some(V2_FIXTURE.to_vec()),
            },
        )
        .unwrap();
        let mut changed_v1 = v1;
        changed_v1["anthropic"]["models"]["claude-new"]["cost"]["input"] = Value::from(9.0);
        let second = refresh(
            &path,
            &Responses {
                primary: serde_json::to_vec(&changed_v1).unwrap(),
                supplement: None,
            },
        )
        .unwrap();
        let row = &second.providers["anthropic"]["claude-new"];
        assert_eq!(row.price.input, Some(9.0));
        assert_eq!(row.price.cache_write_5m, Some(3.75));
        assert_eq!(
            row.v2_fetched_at,
            first.providers["anthropic"]["claude-new"].v2_fetched_at
        );
        assert_eq!(read_cache(&path).unwrap().fingerprint, second.fingerprint);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn index_registry_caps_entries_and_evicts_the_least_recently_used() {
        let root = path().parent().unwrap().join("registry");
        fs::create_dir_all(&root).unwrap();
        let start = Instant::now();
        let mut registry = IndexRegistry::default();
        for index in 0..MAX_INDEXES {
            let path = root.join(format!("index-{index}"));
            fs::write(&path, b"").unwrap();
            registry.register(path, start + Duration::from_secs(index as u64));
        }
        let recently_used = root.join("index-0");
        registry.register(recently_used.clone(), start + Duration::from_secs(70));
        let over_cap = root.join("index-over-cap");
        fs::write(&over_cap, b"").unwrap();
        registry.register(over_cap, start + Duration::from_secs(71));
        assert_eq!(registry.entries.len(), MAX_INDEXES);
        assert!(registry.entries.contains_key(&recently_used));
        assert!(!registry.entries.contains_key(&root.join("index-1")));
        fs::remove_file(&recently_used).unwrap();
        registry.prune(start + Duration::from_secs(72));
        assert!(!registry.entries.contains_key(&recently_used));
        registry.prune(start + INDEX_RETIRE_AFTER + Duration::from_secs(72));
        assert!(registry.entries.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn index_registry_repeated_registration_wakes_only_for_new_or_retired_paths() {
        let root = path().parent().unwrap().join("registry-wakes");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("first");
        let second = root.join("second");
        fs::write(&first, b"").unwrap();
        fs::write(&second, b"").unwrap();
        let start = Instant::now();
        let mut registry = IndexRegistry::default();
        let initial_epoch = registry.wake_epoch;

        assert!(registry.register(first.clone(), start));
        assert_eq!(registry.wake_epoch, initial_epoch + 1);
        for touch in 1..8 {
            assert!(!registry.register(first.clone(), start + Duration::from_secs(touch)));
        }
        assert_eq!(registry.wake_epoch, initial_epoch + 1);

        assert!(registry.register(second.clone(), start + Duration::from_secs(8)));
        assert_eq!(registry.wake_epoch, initial_epoch + 2);

        let retired_at = start + INDEX_RETIRE_AFTER + Duration::from_secs(9);
        registry.prune(retired_at);
        assert!(!registry.entries.contains_key(&first));
        let before_reregister = registry.wake_epoch;
        assert!(registry.register(first.clone(), retired_at));
        assert_eq!(registry.wake_epoch, before_reregister + 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_identity_tiers_fast_and_cache_ttl_semantics() {
        let mut value = fixture();
        let cost = &mut value["anthropic"]["models"]["claude-opus-5-5"]["cost"];
        cost["cache_write_5m"] = Value::from(6.75);
        let fast =
            &mut value["openai"]["models"]["gpt-6.1-sol"]["experimental"]["modes"]["fast"]["cost"];
        fast["output"] = Value::from(17.0); // deliberately not a uniform multiplier
        let table = table(value);
        let openai = table.price_for("openai", "gpt-6.1-sol").unwrap();
        assert_eq!(openai.long_context.unwrap().threshold_tokens, 272_000);
        assert_eq!(openai.cache_write_5m, None);
        assert_eq!(openai.cache_write_1h, None);
        let anthropic = table.price_for("anthropic", "claude-opus-5-5").unwrap();
        assert_eq!(anthropic.cache_write_5m, Some(6.75));
        assert_eq!(
            anthropic.cache_write_1h,
            bundled()
                .price_for("anthropic", "claude-opus-5-5")
                .unwrap()
                .cache_write_1h
        );
        assert!(table.price_for("anthropic", "gpt-6.1-sol").is_none());
        assert!(table.price_for("openai", "claude-opus-5-5").is_none());
        let FastPrice::Rates { rates } = openai.fast.unwrap() else {
            panic!("explicit fast rates expected")
        };
        assert_eq!(rates.input, Some(4.0));
        assert_eq!(rates.output, Some(17.0));
        assert_eq!(
            table.providers["anthropic"]["claude-opus-5-5"].provenance["cache_write_1h"],
            "bundled"
        );
    }

    #[test]
    fn newly_discovered_models_price_actual_billing_and_missing_categories_stay_unknown() {
        let mut value = fixture();
        value["anthropic"]["models"]["claude-new"] =
            serde_json::json!({"id":"claude-new","cost":{"input":7,"output":11,"cache_write":9}});
        let table = Arc::new(table(value));
        assert!(bundled().price_for("anthropic", "claude-new").is_none());
        let mut used = MessageUsage {
            model: Some("claude-new".into()),
            billing: BillingUsage {
                timestamp: Some(10),
                input: 1_000_000,
                prompt_size: 1_000_000,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut cost = CostBuild::with_table(Arc::clone(&table));
        cost.message(&used);
        assert_eq!(cost.finish().usd, Some(7.0));
        used.billing.cache_write_5m = 1;
        let mut cost = CostBuild::with_table(table);
        cost.message(&used);
        assert_eq!(cost.finish().usd, None);
    }

    #[test]
    fn long_threshold_and_explicit_fast_are_used_by_the_cost_consumer() {
        let mut value = fixture();
        value["openai"]["models"]["gpt-6.1-sol"]["experimental"]["modes"]["fast"]["cost"]["output"] =
            Value::from(17.0);
        let mut new = value["openai"]["models"]["gpt-6.1-sol"].clone();
        new["id"] = Value::from("gpt-new");
        value["openai"]["models"]["gpt-new"] = new;
        let table = Arc::new(table(value));
        let event = crate::events::CodexUsageEvent {
            model: "gpt-6.1-sol".into(),
            tokens: crate::events::ModelTokens {
                input: 272_000,
                output: 0,
                cache_write: 0,
                cache_read: 0,
            },
            timestamp: Some(10),
        };
        let mut at = CostBuild::with_table(Arc::clone(&table));
        at.codex(&event);
        assert_eq!(at.finish().usd, Some(0.544));
        let mut above = event.clone();
        above.tokens.input += 1;
        let mut cost = CostBuild::with_table(Arc::clone(&table));
        cost.codex(&above);
        assert_eq!(cost.finish().usd, Some(1.088004));
        // The shared calculator accepts explicit billing dimensions, including
        // nonuniform fast rates, independently of native adapter selection.
        let mut billing = BillingUsage {
            timestamp: Some(10),
            input: 1_000_000,
            output: 1_000_000,
            speed: Some("fast".into()),
            prompt_size: 1,
            ..Default::default()
        };
        let fast_cost = |usage: &BillingUsage| {
            let mut build = CostBuild::with_table(table.clone());
            build.observe("openai", Some("gpt-new"), usage);
            build.finish().usd
        };
        assert_eq!(fast_cost(&billing), Some(21.0));
        billing.prompt_size = 300_000;
        // No upstream fast long-context tier or same-boundary bundled fast
        // fallback exists for this model: unknown is the honest result.
        assert_eq!(fast_cost(&billing), None);
    }

    #[test]
    fn dated_aliases_resolve_only_among_models_active_at_execution() {
        let mut catalog = fixture();
        let mut previous = None;
        for (at, active) in [
            (100, vec![("family-20260101", 1)]),
            (200, vec![("family-20260201", 2)]),
            (300, vec![("family-20260201", 2), ("family-20260301", 3)]),
            (400, vec![("family-20260201", 2), ("family", 4)]),
        ] {
            let models = catalog["openai"]["models"].as_object_mut().unwrap();
            models.retain(|key, _| !key.starts_with("family"));
            for (id, amount) in active {
                models.insert(
                    id.into(),
                    serde_json::json!({"id":id, "cost":{"input":amount,"output":amount}}),
                );
            }
            let mut next = adapt(&serde_json::to_vec(&catalog).unwrap(), at).unwrap();
            next.observe_rates(previous.as_ref()).unwrap();
            previous = Some(next);
        }
        let table = previous.unwrap();
        for id in ["family", "gateway/route/family"] {
            for (at, rate) in [
                (99, None),
                (100, Some(1.0)),
                (200, Some(2.0)),
                (300, None),
                (400, Some(4.0)),
            ] {
                assert_eq!(
                    table
                        .execution_price("openai", id, at)
                        .and_then(|p| p.input),
                    rate
                );
            }
        }
        assert_eq!(
            table
                .execution_price("openai", "family-20260301", 300)
                .unwrap()
                .input,
            Some(3.0)
        );
    }

    #[test]
    fn zero_token_steps_keep_zero_components_but_require_coverage_for_list_cost() {
        let mut catalog = fixture();
        catalog["openai"]["models"]["gpt-5"]["cost"]["input"] = Value::from(0);
        let table = Arc::new(adapt(&serde_json::to_vec(&catalog).unwrap(), 100).unwrap());
        for (time, input, expected) in [(99, 0, None), (100, 0, Some(0.0)), (100, 7, Some(0.0))] {
            let mut cost = CostBuild::with_table(table.clone());
            cost.observe(
                "openai",
                Some("gpt-5"),
                &BillingUsage {
                    timestamp: Some(time),
                    input,
                    ..Default::default()
                },
            );
            let step = cost.clone().finish_step();
            assert_eq!(step.list, expected);
            assert_eq!(
                [
                    step.fresh_input,
                    step.output,
                    step.cache_read,
                    step.cache_write
                ],
                [Some(0.0); 4]
            );
            let total = cost.finish();
            assert_eq!(
                total.provenance == crate::CostProvenance::ListPriced,
                expected.is_some()
            );
        }
    }

    #[test]
    fn google_neon_uses_exact_observed_standard_rates_for_allocated_usage() {
        // models.dev v1 projection of providers/google/models/gemini-4-neon.toml.
        let mut catalog = fixture();
        catalog[GOOGLE] = serde_json::json!({
            "id": GOOGLE,
            "models": {"gemini-4-neon": {
                "id": "gemini-4-neon",
                "cost": {"input": 3, "cache_read": 0.15, "output": 15, "input_audio": 3}
            }}
        });
        let body = serde_json::to_vec(&catalog).unwrap();
        let first = adapt(&body, 100).unwrap();
        let mut repeated = adapt(&body, 200).unwrap();
        repeated.observe_rates(Some(&first)).unwrap();
        assert_eq!(repeated.fingerprint, first.fingerprint);

        let path = path();
        persist(&path, &repeated).unwrap();
        let table = Arc::new(read_cache(&path).unwrap());
        let rates: Vec<_> = recorded_rates(&recorded_snapshot(&table), &table.fingerprint)
            .unwrap()
            .into_iter()
            .filter(|rate| rate.provider == GOOGLE)
            .collect();
        assert_eq!(rates.len(), 3);
        assert!(rates.iter().all(|rate| rate.model == "gemini-4-neon"
            && rate.service_tier.as_deref() == Some("standard")
            && rate.learned_at == 100
            && rate.valid_from == 100
            && rate.valid_to.is_none()));

        // Synthetic, same-response witness: 12 inclusive input, 3 cache
        // reads, and 4 output including 2 reasoning. The normalized input
        // category is fresh input, and reasoning is already billed in output.
        let usage = BillingUsage {
            input: 9,
            cache_read: 3,
            output: 4,
            prompt_size: 12,
            service_tier: Some("standard".into()),
            timestamp: Some(100),
            ..Default::default()
        };
        let price = |provider, model, usage: &BillingUsage| {
            let mut cost = CostBuild::with_table(table.clone());
            cost.observe(provider, model, usage);
            cost.finish_step()
        };
        let model = "google/gemini-4-neon";
        let neon = Some(model);
        let priced = price(GOOGLE, neon, &usage);
        assert_eq!(priced.fresh_input, Some(27.0 / 1_000_000.0));
        assert_eq!(priced.output, Some(60.0 / 1_000_000.0));
        assert!((priced.list.unwrap() - 87.45 / 1_000_000.0).abs() < 1e-15);
        assert_eq!(price(GOOGLE, None, &usage).list, None);
        assert_eq!(price("openai", neon, &usage).list, None);
        for id in ["google/gemini-4-neon-20261118", "gateway/gemini-4-neon"] {
            assert_eq!(price(GOOGLE, Some(id), &usage).list, None);
        }
        assert_eq!(
            price(
                GOOGLE,
                neon,
                &BillingUsage {
                    timestamp: Some(99),
                    ..usage.clone()
                }
            )
            .list,
            None
        );
        for tier in [None, Some("flex"), Some("priority")] {
            assert_eq!(
                price(
                    GOOGLE,
                    neon,
                    &BillingUsage {
                        service_tier: tier.map(str::to_owned),
                        ..usage.clone()
                    }
                )
                .list,
                None
            );
        }
        for unsupported in [
            BillingUsage {
                cache_write_5m: 1,
                ..usage.clone()
            },
            BillingUsage {
                split_unknown: true,
                ..usage.clone()
            },
        ] {
            assert_eq!(price(GOOGLE, neon, &unsupported).list, None);
        }

        catalog.as_object_mut().unwrap().remove(GOOGLE);
        let mut removed = adapt(&serde_json::to_vec(&catalog).unwrap(), 300).unwrap();
        removed.observe_rates(Some(&table)).unwrap();
        assert!(removed.execution_price(GOOGLE, model, 299).is_some());
        assert!(removed.execution_price(GOOGLE, model, 300).is_none());
    }

    #[test]
    fn context_metadata_alone_cannot_price_a_step_or_hide_a_priced_alias() {
        let mut catalog = fixture();
        let id = "boundary-model";
        catalog["openai"]["models"][id] = serde_json::json!({
            "id":id,"cost":{"tiers":[{"tier":{"type":"context","size":200000}}]}
        });
        let price_step = |catalog: &Value, prompt, input| {
            let table = Arc::new(adapt(&serde_json::to_vec(catalog).unwrap(), 100).unwrap());
            let mut cost = CostBuild::with_table(table);
            cost.observe(
                "openai",
                Some(id),
                &BillingUsage {
                    timestamp: Some(100),
                    prompt_size: prompt,
                    input,
                    ..Default::default()
                },
            );
            cost.finish_step().list
        };
        assert_eq!(price_step(&catalog, 0, 0), None);
        let alias = "boundary-model-20260101";
        catalog["openai"]["models"][alias] = serde_json::json!({"id":alias,"cost":{"input":0}});
        assert_eq!(price_step(&catalog, 1, 1), Some(0.0));
        // Once the exact model has a real base rate, its threshold still
        // selects the unpriced long tier. The alias cannot fill that tier.
        catalog["openai"]["models"][id]["cost"]["input"] = Value::from(7);
        assert_eq!(price_step(&catalog, 200000, 1_000_000), Some(7.0));
        assert_eq!(price_step(&catalog, 200001, 1_000_000), None);
        assert_eq!(price_step(&catalog, 200001, 0), None);
    }

    #[test]
    fn malformed_v2_context_size_preserves_only_the_matching_ttl_history() {
        let mut previous = None;
        for (at, v1_size, v2_size) in [
            (100, 200000, Value::from(200000)),
            (200, 200000, Value::from("200000")),
            (300, 200000, Value::from(200000)),
            (400, 200000, Value::from(300000)), // valid, no matching tier
            (500, 300000, Value::from(300000)),
            (600, 300000, Value::Null), // tier removed
        ] {
            let mut v1 = fixture();
            v1["anthropic"]["models"]["claude-new"] = serde_json::json!({
                "id":"claude-new","cost":{"input":1,"output":2,
                "tiers":[{"tier":{"type":"context","size":v1_size},"input":3}]}
            });
            let v1 = serde_json::to_vec(&v1).unwrap();
            let mut v2: Value = serde_json::from_slice(V2_FIXTURE).unwrap();
            let input = &mut v2["anthropic"]["models"]["claude-new"]["cost"]["text"]["input"];
            input["cache"]["write"]["1h"] = Value::from(at);
            if v2_size.is_null() {
                input.as_object_mut().unwrap().remove("overrides");
            } else {
                input["overrides"][0]["when"]["context"]["gt"] = v2_size;
            }
            let mut next = adapt(&v1, at).unwrap();
            supplement_v2(
                &mut next,
                &v1,
                &serde_json::to_vec(&v2).unwrap(),
                at,
                previous.as_ref(),
            )
            .unwrap();
            next.observe_rates(previous.as_ref()).unwrap();
            let price = next
                .execution_price("anthropic", "claude-new", at as i64)
                .unwrap();
            assert_eq!(price.cache_write_1h, Some(at as f64));
            previous = Some(next);
        }
        let table = previous.unwrap();
        let intervals: Vec<_> = recorded_rates(&recorded_snapshot(&table), &table.fingerprint)
            .unwrap()
            .into_iter()
            .filter(|r| {
                r.model == "claude-new"
                    && r.kind == "cache_write_1h"
                    && r.threshold_tokens.is_some()
            })
            .map(|r| {
                (
                    r.threshold_tokens.unwrap(),
                    r.learned_at,
                    r.valid_from,
                    r.valid_to,
                    r.usd_per_unit,
                )
            })
            .collect();
        assert_eq!(
            intervals,
            [
                (200000, 100, 100, Some(400), 8.0),
                (300000, 500, 500, Some(600), 8.0)
            ]
        );
    }

    #[test]
    fn malformed_v2_ancestor_keeps_the_interval_until_verified_removal() {
        let mut v1 = fixture();
        v1["anthropic"]["models"]["claude-new"] =
            serde_json::json!({"id":"claude-new","cost":{"input":7,"output":11}});
        let v1 = serde_json::to_vec(&v1).unwrap();
        let mut previous = None;
        for (at, cache) in [
            (100, serde_json::json!({"write":{"1h":6}})),
            (200, Value::from("bad")),
            (300, serde_json::json!({"write":{"1h":6}})),
            (400, serde_json::json!({})),
        ] {
            let mut v2: Value = serde_json::from_slice(V2_FIXTURE).unwrap();
            v2["anthropic"]["models"]["claude-new"]["cost"]["text"]["input"]["cache"] = cache;
            let mut next = adapt(&v1, at).unwrap();
            supplement_v2(
                &mut next,
                &v1,
                &serde_json::to_vec(&v2).unwrap(),
                at,
                previous.as_ref(),
            )
            .unwrap();
            next.observe_rates(previous.as_ref()).unwrap();
            previous = Some(next);
        }
        let final_table = previous.unwrap();
        let ttl: Vec<_> =
            recorded_rates(&recorded_snapshot(&final_table), &final_table.fingerprint)
                .unwrap()
                .into_iter()
                .filter(|r| {
                    r.model == "claude-new" && r.kind == "cache_write_1h" && r.tier.is_none()
                })
                .map(|r| (r.learned_at, r.valid_from, r.valid_to, r.usd_per_unit))
                .collect();
        assert_eq!(ttl, [(100, 100, Some(400), 6.0)]);
    }

    #[test]
    fn execution_cost_tracks_each_rate_across_changes_gaps_and_reload() {
        let mut catalog = fixture();
        let id = "synthetic-exact";
        let model = serde_json::json!({"id":id,"cost":{"input":2,"output":3}});
        catalog["openai"]["models"][id] = model.clone();
        let observation = |catalog: &Value, at, previous: Option<&EffectiveTable>| {
            let mut next = adapt(&serde_json::to_vec(catalog).unwrap(), at).unwrap();
            next.observe_rates(previous).unwrap();
            next
        };
        let first = observation(&catalog, 100, None);
        let unchanged = observation(&catalog, 150, Some(&first));
        assert_eq!(first.fingerprint, unchanged.fingerprint);
        catalog["openai"]["models"][id]["cost"]["output"] = Value::from(0);
        let updated = observation(&catalog, 200, Some(&unchanged));
        catalog["openai"]["models"]
            .as_object_mut()
            .unwrap()
            .remove(id);
        let removed = observation(&catalog, 300, Some(&updated));
        catalog["openai"]["models"][id] = model;
        let restored = observation(&catalog, 400, Some(&removed));
        assert_ne!(first.fingerprint, restored.fingerprint);
        let path = path();
        persist(&path, &restored).unwrap();
        let restored = Arc::new(read_cache(&path).unwrap());
        for (time, expected) in [
            (None, None),
            (Some(99), None),
            (Some(100), Some(5.0)),
            (Some(199), Some(5.0)),
            (Some(200), Some(2.0)),
            (Some(299), Some(2.0)),
            (Some(300), None),
            (Some(399), None),
            (Some(400), Some(5.0)),
        ] {
            let mut cost = CostBuild::with_table(restored.clone());
            cost.codex(&crate::events::CodexUsageEvent {
                model: id.into(),
                timestamp: time,
                tokens: crate::events::ModelTokens {
                    input: 1_000_000,
                    output: 1_000_000,
                    ..Default::default()
                },
            });
            let cost = cost.finish();
            assert_eq!(cost.usd, expected, "at {time:?}");
            assert_eq!(
                cost.priced_tokens,
                if expected.is_some() { 2_000_000 } else { 0 }
            );
        }
        let rates = recorded_rates(&recorded_snapshot(&restored), &restored.fingerprint).unwrap();
        let input: Vec<_> = rates
            .iter()
            .filter(|r| r.model == id && r.kind == "input")
            .map(|r| (r.valid_from, r.valid_to, r.learned_at))
            .collect();
        assert_eq!(input, [(100, Some(300), 100), (400, None, 400)]);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn recorded_snapshot_keeps_historical_rates_after_a_later_table_changes() {
        let before = table(fixture());
        let snapshot = recorded_snapshot(&before);
        let old_input = recorded_rates(&snapshot, &before.fingerprint)
            .unwrap()
            .into_iter()
            .find(|rate| {
                rate.provider == "openai"
                    && rate.model == "gpt-6.1-sol"
                    && rate.kind == "input"
                    && rate.speed.is_none()
                    && rate.tier.is_none()
            })
            .unwrap();

        let mut changed = fixture();
        changed["openai"]["models"]["gpt-6.1-sol"]["cost"]["input"] = Value::from(99.0);
        let after = table(changed);
        assert_ne!(before.fingerprint, after.fingerprint);

        let historical = recorded_rates(&snapshot, &before.fingerprint)
            .unwrap()
            .into_iter()
            .find(|rate| {
                rate.provider == "openai"
                    && rate.model == "gpt-6.1-sol"
                    && rate.kind == "input"
                    && rate.speed.is_none()
                    && rate.tier.is_none()
            })
            .unwrap();
        assert_eq!(historical.fingerprint, before.fingerprint);
        assert_eq!(historical.usd_per_unit, old_input.usd_per_unit);
        assert_ne!(historical.usd_per_unit, 99.0);
    }

    struct Offline(io::Result<Vec<u8>>);
    impl Fetcher for Offline {
        fn fetch(&self) -> io::Result<Vec<u8>> {
            self.0.as_ref().cloned().map_err(|_| invalid("offline"))
        }
    }

    #[test]
    fn invalid_updates_retain_the_last_known_good_cache() {
        let path = path();
        let good = adapt(FIXTURE, 1).unwrap();
        persist(&path, &good).unwrap();
        let before = fs::read(&path).unwrap();
        let mut cases = Vec::new();
        for rate in [Value::from(-1), Value::from("2.0")] {
            let mut value = fixture();
            value["openai"]["models"]["gpt-6.1-sol"]["cost"]["input"] = rate;
            cases.push(serde_json::to_vec(&value).unwrap());
        }
        let mut missing = fixture();
        missing.as_object_mut().unwrap().remove("anthropic");
        cases.push(serde_json::to_vec(&missing).unwrap());
        let mut empty = fixture();
        empty["anthropic"]["models"] = serde_json::json!({});
        cases.push(serde_json::to_vec(&empty).unwrap());
        let mut zero = fixture();
        zero["openai"]["models"]["gpt-6.1-sol"]["cost"]["tiers"][0]["tier"]["size"] =
            Value::from(0);
        cases.push(serde_json::to_vec(&zero).unwrap());
        cases.extend([
            b"".to_vec(),
            b"{\"openai\":NaN}".to_vec(),
            vec![b' '; MAX_BODY as usize + 1],
        ]);
        for body in cases {
            assert!(refresh(&path, &Offline(Ok(body))).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        assert!(refresh(&path, &Offline(Err(invalid("offline")))).is_err());
        assert_eq!(read_cache(&path).unwrap().fingerprint, good.fingerprint);
        let mut nonfinite = good.clone();
        nonfinite
            .providers
            .get_mut("openai")
            .unwrap()
            .get_mut("gpt-6.1-sol")
            .unwrap()
            .price
            .input = Some(f64::NAN);
        assert!(nonfinite.validate().is_err());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn atomic_cache_reload_corruption_and_disk_failure() {
        let path = path();
        let first = refresh(&path, &Offline(Ok(FIXTURE.to_vec()))).unwrap();
        assert_eq!(read_cache(&path).unwrap().fingerprint, first.fingerprint);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        let mut reordered = fixture();
        reordered["openai"]["models"]["gpt-6.1-sol"]["name"] = Value::from("irrelevant metadata");
        let mut unchanged = table(reordered);
        unchanged.fetched_at = first.fetched_at + 1;
        unchanged.observe_rates(Some(&first)).unwrap();
        assert_eq!(unchanged.fingerprint, first.fingerprint);
        fs::write(&path, b"corrupt").unwrap();
        assert!(read_cache(&path).is_err());
        // The startup selection has the same pure, offline fallback rule.
        let selected = read_cache(&path).unwrap_or_else(|_| bundled());
        assert_eq!(selected.fingerprint, bundled().fingerprint);
        let obstacle = path.parent().unwrap().join("file");
        fs::write(&obstacle, b"file").unwrap();
        assert!(refresh(&obstacle.join("prices"), &Offline(Ok(FIXTURE.to_vec()))).is_err());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
