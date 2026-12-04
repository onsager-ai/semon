//! Verified per-token prices and exact session cost calculation.
//!
//! Prices are USD per million tokens. The compatibility `pricing` object
//! keeps its original four price fields; cost calculations use the separate
//! cache-write, context, speed and tool rates below.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

mod history;
pub(crate) mod runtime;
pub use runtime::{
    BackfillStats, RecordedRate, backfill_history, initialize, initialize_default,
    start_default_refresh, start_refresh,
};
pub(crate) use runtime::{EffectiveTable, snapshot};

#[cfg(any(test, feature = "test-hooks"))]
pub mod parity {
    pub use super::{
        CostBuild, StepCost,
        runtime::{
            EffectiveTable, RecordedRate, adapt, add_bundled_google_history,
            normalize_recorded_rates, recorded_rates, recorded_snapshot, supplement_v2,
        },
    };
    pub use crate::{events::BillingUsage, managed_antigravity::turn_cost};
}

use serde::{Deserialize, Serialize};

use crate::events::{BillingUsage, CodexUsageEvent, MessageUsage};

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Price {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write_5m: Option<f64>,
    pub cache_write_1h: Option<f64>,
    pub long_context: Option<LongContextPrice>,
    pub fast: Option<FastPrice>,
    pub web_search_per_1k: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Default, Deserialize, Serialize)]
pub struct LongContextPrice {
    pub threshold_tokens: u64,
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write_5m: Option<f64>,
    pub cache_write_1h: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum FastPrice {
    Multiplier { multiplier: f64 },
    Rates { rates: FastRates },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct FastRates {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write_5m: Option<f64>,
    pub cache_write_1h: Option<f64>,
    pub long_context: Option<LongContextPrice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[cfg(test)]
struct LegacyPrice {
    input: f64,
    output: f64,
    cache_write: f64,
    cache_read: f64,
}

#[derive(Clone, Serialize)]
#[cfg(test)]
struct PricedModel {
    #[serde(flatten)]
    price: LegacyPrice,
    #[serde(rename = "source")]
    _source: String,
}

#[derive(Serialize)]
#[cfg(test)]
pub(crate) struct Pricing {
    #[serde(rename = "as_of")]
    _as_of: String,
    models: BTreeMap<String, PricedModel>,
}

#[derive(Deserialize)]
struct PriceRow {
    #[serde(flatten)]
    price: Price,
    #[cfg(test)]
    legacy: LegacyPrice,
    #[serde(rename = "source")]
    _source: String,
    #[serde(default, rename = "sync")]
    _sync: bool,
}

#[derive(Deserialize)]
struct PriceTableData {
    #[serde(rename = "as_of")]
    _as_of: String,
    models: BTreeMap<String, PriceRow>,
}

const PRICE_JSON: &str = include_str!("pricing.json");
static PRICE_DATA: OnceLock<PriceTableData> = OnceLock::new();

fn price_data() -> &'static PriceTableData {
    PRICE_DATA.get_or_init(|| {
        serde_json::from_str(PRICE_JSON).expect("pricing.json must be valid and complete")
    })
}

pub fn normalize_model_id(model: &str) -> &str {
    let model = model
        .rfind('[')
        .filter(|_| model.ends_with(']'))
        .map_or(model, |start| &model[..start]);
    let Some((base, date)) = model.rsplit_once('-') else {
        return model;
    };
    if date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit()) {
        base
    } else {
        model
    }
}

#[cfg(test)]
fn price_for(model: &str) -> Option<Price> {
    // Compatibility for bundled-table tests only. Production always supplies
    // the native harness's provider, never infers it from a model name.
    let provider = if model.starts_with("claude-") {
        "anthropic"
    } else {
        "openai"
    };
    snapshot().price_for(provider, model)
}

#[cfg(test)]
pub(crate) fn table() -> Pricing {
    let mut models = BTreeMap::new();
    for (model, row) in &price_data().models {
        let priced = PricedModel {
            price: row.legacy,
            _source: row._source.clone(),
        };
        models.insert(model.clone(), priced.clone());
        let alias = normalize_model_id(model);
        if alias != model.as_str() {
            models.insert(alias.to_owned(), priced);
        }
    }
    Pricing {
        _as_of: price_data()._as_of.clone(),
        models,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct CostTokens {
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write_5m: u64,
    pub(crate) cache_write_1h: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ModelCost {
    pub(crate) usd: Option<f64>,
    pub(crate) tokens: CostTokens,
    #[serde(deserialize_with = "cost_kinds")]
    pub(crate) usd_by_kind: BTreeMap<&'static str, f64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostProvenance {
    ListPriced,
    GatewayBilled,
    Snapshot,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Cost {
    #[serde(default)]
    pub(crate) pricing_fingerprint: String,
    pub(crate) usd: Option<f64>,
    pub(crate) provenance: CostProvenance,
    pub(crate) unpriced_models: Vec<String>,
    #[serde(default)]
    pub(crate) priced_tokens: u64,
    #[serde(default)]
    pub(crate) unpriced_tokens: u64,
    pub(crate) split_unknown_messages: u64,
    pub(crate) by_model: BTreeMap<String, ModelCost>,
    pub(crate) by_day: BTreeMap<String, f64>,
}

/// Billing categories are fixed metadata; reject unknown categories rather
/// than leaking arbitrary strings into a static-lifetime map on restart.
fn cost_kinds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<&'static str, f64>, D::Error> {
    let kinds = BTreeMap::<String, f64>::deserialize(deserializer)?;
    kinds
        .into_iter()
        .map(|(kind, value)| {
            let kind = match kind.as_str() {
                "input" => "input",
                "output" => "output",
                "cache_read" => "cache_read",
                "cache_write_5m" => "cache_write_5m",
                "cache_write_1h" => "cache_write_1h",
                "web_search" => "web_search",
                _ => return Err(serde::de::Error::custom("unknown billing category")),
            };
            Ok((kind, value))
        })
        .collect()
}

impl Default for Cost {
    fn default() -> Self {
        Self {
            pricing_fingerprint: snapshot().fingerprint.clone(),
            usd: Some(0.0),
            provenance: CostProvenance::Unknown,
            unpriced_models: Vec::new(),
            priced_tokens: 0,
            unpriced_tokens: 0,
            split_unknown_messages: 0,
            by_model: BTreeMap::new(),
            by_day: BTreeMap::new(),
        }
    }
}

const KINDS: [&str; 6] = [
    "input",
    "output",
    "cache_read",
    "cache_write_5m",
    "cache_write_1h",
    "web_search",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ModelCostBuild {
    tokens: CostTokens,
    #[serde(deserialize_with = "cost_kinds")]
    usd_by_kind: BTreeMap<&'static str, f64>,
    usd: f64,
    pub(crate) unpriced: bool,
}

/// One usage fact's dollar components. `list` also includes web search, which
/// is outside the four token components, and is known only when every priced
/// category is known.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepCost {
    pub list: Option<f64>,
    pub fresh_input: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub output: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CostBuild {
    #[serde(default)]
    pub(crate) pricing_fingerprint: String,
    #[serde(skip)]
    table: Option<std::sync::Arc<EffectiveTable>>,
    usd: f64,
    has_unpriced: bool,
    #[serde(skip)]
    cache_unknown: bool,
    #[serde(default)]
    priced_tokens: u64,
    #[serde(default)]
    unpriced_tokens: u64,
    split_unknown_messages: u64,
    pub(crate) models: BTreeMap<String, ModelCostBuild>,
    pub(crate) unpriced_models: BTreeSet<String>,
    pub(crate) by_day: BTreeMap<String, f64>,
}

impl CostBuild {
    pub fn with_table(table: std::sync::Arc<EffectiveTable>) -> Self {
        Self {
            pricing_fingerprint: table.fingerprint.clone(),
            table: Some(table),
            ..Self::default()
        }
    }

    pub(crate) fn bind_table(&mut self, table: std::sync::Arc<EffectiveTable>) {
        self.table = Some(table);
    }

    fn lookup(&mut self, provider: &str, model: &str, at: Option<i64>) -> Option<Price> {
        let table = self.table.get_or_insert_with(snapshot);
        if self.pricing_fingerprint.is_empty() && self.models.is_empty() {
            self.pricing_fingerprint = table.fingerprint.clone();
        }
        // A restored accumulator can precede the current reference table.
        // Appended facts remain unknown until the bounded producer recomputes
        // the entire source; never claim a mixed accumulator is current.
        if self.pricing_fingerprint != table.fingerprint {
            return None;
        }
        table.execution_price(provider, model, at?)
    }

    pub fn observe(&mut self, provider: &str, model: Option<&str>, billing: &BillingUsage) {
        let model = model.unwrap_or("unknown");
        let price = self.lookup(provider, model, billing.timestamp).filter(|_| {
            provider != runtime::GOOGLE
                || (billing.service_tier.as_deref() == Some("standard")
                    && billing.speed.is_none()
                    && !billing.split_unknown)
        });
        self.add(
            model,
            billing,
            billing.timestamp,
            billing.split_unknown,
            price,
        );
    }

    pub(crate) fn message(&mut self, message: &MessageUsage) {
        self.observe("anthropic", message.model.as_deref(), &message.billing);
    }
    pub(crate) fn codex(&mut self, event: &CodexUsageEvent) {
        let billing = BillingUsage {
            input: event.tokens.input,
            output: event.tokens.output,
            cache_read: event.tokens.cache_read,
            prompt_size: event.tokens.input + event.tokens.cache_read,
            timestamp: event.timestamp,
            ..Default::default()
        };
        self.observe("openai", Some(&event.model), &billing);
    }

    pub(crate) fn merge(&mut self, mut other: Self) {
        if other.models.is_empty() {
            return;
        }
        let target = self.table.get_or_insert_with(snapshot);
        if other.pricing_fingerprint != target.fingerprint {
            // Restored file totals have lost their per-step execution times.
            // Only replay of the retained facts can qualify these amounts.
            self.pricing_fingerprint.clear();
            other.usd = 0.0;
            other.by_day.clear();
            other.has_unpriced = true;
            other.priced_tokens = 0;
            other.unpriced_tokens = 0;
            for (model, cost) in &mut other.models {
                cost.unpriced = true;
                cost.usd = 0.0;
                cost.usd_by_kind.clear();
                other.unpriced_models.insert(model.clone());
                let t = &cost.tokens;
                other.unpriced_tokens +=
                    t.input + t.output + t.cache_read + t.cache_write_5m + t.cache_write_1h;
            }
        }
        self.usd += other.usd;
        self.has_unpriced |= other.has_unpriced;
        self.priced_tokens += other.priced_tokens;
        self.unpriced_tokens += other.unpriced_tokens;
        self.split_unknown_messages += other.split_unknown_messages;
        self.unpriced_models
            .extend(other.unpriced_models.iter().cloned());
        for (model, cost) in &other.models {
            let entry = self.models.entry(model.clone()).or_default();
            entry.usd += cost.usd;
            entry.unpriced |= cost.unpriced;
            entry.tokens.input += cost.tokens.input;
            entry.tokens.output += cost.tokens.output;
            entry.tokens.cache_read += cost.tokens.cache_read;
            entry.tokens.cache_write_5m += cost.tokens.cache_write_5m;
            entry.tokens.cache_write_1h += cost.tokens.cache_write_1h;
            for (kind, amount) in &cost.usd_by_kind {
                *entry.usd_by_kind.entry(kind).or_default() += amount;
            }
        }
        for (day, amount) in &other.by_day {
            *self.by_day.entry(day.clone()).or_default() += amount;
        }
    }

    fn add(
        &mut self,
        model: &str,
        usage: &BillingUsage,
        timestamp: Option<i64>,
        split_unknown: bool,
        price: Option<Price>,
    ) {
        self.cache_unknown |= usage.cache_unknown;
        let price = price.filter(|_| !usage.cache_unknown);
        let prompt_long = price
            .and_then(|price| {
                if usage.speed.as_deref() == Some("fast")
                    && let Some(FastPrice::Rates { rates }) = price.fast
                {
                    rates.long_context.or(price.long_context)
                } else {
                    price.long_context
                }
            })
            .is_some_and(|tier| usage.prompt_size > tier.threshold_tokens);
        let price = price.map(|mut price| {
            if usage.speed.as_deref() == Some("fast") {
                match price.fast {
                    Some(FastPrice::Rates { rates }) => {
                        price.input = rates.input;
                        price.output = rates.output;
                        price.cache_read = rates.cache_read;
                        price.cache_write_5m = rates.cache_write_5m;
                        price.cache_write_1h = rates.cache_write_1h;
                        price.long_context = rates.long_context;
                    }
                    Some(FastPrice::Multiplier { multiplier }) => {
                        price.input = price.input.map(|v| v * multiplier);
                        price.output = price.output.map(|v| v * multiplier);
                        price.cache_read = price.cache_read.map(|v| v * multiplier);
                        price.cache_write_5m = price.cache_write_5m.map(|v| v * multiplier);
                        price.cache_write_1h = price.cache_write_1h.map(|v| v * multiplier);
                        price.long_context = price.long_context.map(|mut tier| {
                            tier.input = tier.input.map(|v| v * multiplier);
                            tier.output = tier.output.map(|v| v * multiplier);
                            tier.cache_read = tier.cache_read.map(|v| v * multiplier);
                            tier.cache_write_5m = tier.cache_write_5m.map(|v| v * multiplier);
                            tier.cache_write_1h = tier.cache_write_1h.map(|v| v * multiplier);
                            tier
                        });
                    }
                    None => {
                        price.input = None;
                        price.output = None;
                        price.cache_read = None;
                        price.cache_write_5m = None;
                        price.cache_write_1h = None;
                        price.long_context = None;
                    }
                }
            }
            price
        });
        // An explicit fast table without a matching long-context tier cannot
        // silently use its short-context rates for a long prompt.
        let categories = [
            (
                "input",
                usage.input,
                price.and_then(|p| {
                    select_rate(p.input, p.long_context.and_then(|l| l.input), prompt_long)
                }),
            ),
            (
                "output",
                usage.output,
                price.and_then(|p| {
                    select_rate(p.output, p.long_context.and_then(|l| l.output), prompt_long)
                }),
            ),
            (
                "cache_read",
                usage.cache_read,
                price.and_then(|p| {
                    select_rate(
                        p.cache_read,
                        p.long_context.and_then(|l| l.cache_read),
                        prompt_long,
                    )
                }),
            ),
            (
                "cache_write_5m",
                usage.cache_write_5m,
                price.and_then(|p| {
                    select_rate(
                        p.cache_write_5m,
                        p.long_context.and_then(|l| l.cache_write_5m),
                        prompt_long,
                    )
                }),
            ),
            (
                "cache_write_1h",
                usage.cache_write_1h,
                price.and_then(|p| {
                    select_rate(
                        p.cache_write_1h,
                        p.long_context.and_then(|l| l.cache_write_1h),
                        prompt_long,
                    )
                }),
            ),
        ];
        let mut entry_usd = 0.0;
        let has_rate = categories.iter().any(|(_, _, rate)| rate.is_some())
            || price.and_then(|p| p.web_search_per_1k).is_some();
        let mut has_unpriced = !has_rate || timestamp.is_none();
        let model_cost = self.models.entry(model.to_owned()).or_default();
        for (kind, tokens, rate) in categories {
            add_tokens(&mut model_cost.tokens, kind, tokens);
            if tokens == 0 {
                continue;
            }
            let amount = rate
                .map(|rate| tokens as f64 * rate / 1_000_000.0)
                .filter(|v| v.is_finite());
            if let Some(amount) = amount {
                self.priced_tokens += tokens;
                *model_cost.usd_by_kind.entry(kind).or_default() += amount;
                model_cost.usd += amount;
                entry_usd += amount;
            } else {
                self.unpriced_tokens += tokens;
                has_unpriced = true;
            }
        }
        if usage.web_search_requests > 0 {
            let amount = price
                .and_then(|price| price.web_search_per_1k)
                .map(|rate| usage.web_search_requests as f64 * rate / 1_000.0);
            if let Some(amount) = amount {
                *model_cost.usd_by_kind.entry("web_search").or_default() += amount;
                model_cost.usd += amount;
                entry_usd += amount;
            } else {
                has_unpriced = true;
            }
        }
        if split_unknown {
            self.split_unknown_messages += 1;
        }
        if has_unpriced {
            model_cost.unpriced = true;
            self.has_unpriced = true;
            self.unpriced_models.insert(model.to_owned());
        }
        self.usd += entry_usd;
        if let Some(timestamp) = timestamp {
            *self.by_day.entry(utc_day(timestamp)).or_default() += entry_usd;
        }
    }

    /// Finish a single native usage fact. Each token component is priced
    /// independently, before `finish` fills absent categories with zero for
    /// presentation: a missing output rate makes list cost unknown while a
    /// priced input or cache-read component stays known. A component with no
    /// tokens is a known zero. An unknown cache breakdown invalidates the
    /// whole list-price estimate, including the component amounts.
    pub fn finish_step(self) -> StepCost {
        if self.cache_unknown {
            return StepCost::default();
        }
        let empty = ModelCostBuild::default();
        let model = self.models.values().next().unwrap_or(&empty);
        let tokens = &model.tokens;
        let component = |parts: &[(&str, u64)]| {
            parts.iter().try_fold(0.0, |sum, (kind, tokens)| {
                if *tokens == 0 {
                    Some(sum)
                } else {
                    model.usd_by_kind.get(*kind).map(|usd| sum + usd)
                }
            })
        };
        StepCost {
            fresh_input: component(&[("input", tokens.input)]),
            cache_read: component(&[("cache_read", tokens.cache_read)]),
            cache_write: component(&[
                ("cache_write_5m", tokens.cache_write_5m),
                ("cache_write_1h", tokens.cache_write_1h),
            ]),
            output: component(&[("output", tokens.output)]),
            list: self.finish().usd,
        }
    }

    pub(crate) fn finish(self) -> Cost {
        let has_observations = !self.models.is_empty();
        let by_model = self
            .models
            .into_iter()
            .map(|(model, mut cost)| {
                for kind in KINDS {
                    cost.usd_by_kind.entry(kind).or_default();
                }
                (
                    model,
                    ModelCost {
                        usd: (!cost.unpriced).then_some(cost.usd),
                        tokens: cost.tokens,
                        usd_by_kind: cost.usd_by_kind,
                    },
                )
            })
            .collect();
        Cost {
            pricing_fingerprint: self.pricing_fingerprint,
            usd: (!self.has_unpriced).then_some(self.usd),
            provenance: if self.has_unpriced || !has_observations {
                CostProvenance::Unknown
            } else {
                CostProvenance::ListPriced
            },
            unpriced_models: self.unpriced_models.into_iter().collect(),
            priced_tokens: self.priced_tokens,
            unpriced_tokens: self.unpriced_tokens,
            split_unknown_messages: self.split_unknown_messages,
            by_model,
            by_day: self.by_day,
        }
    }
}

fn select_rate(base: Option<f64>, long: Option<f64>, use_long: bool) -> Option<f64> {
    if use_long { long } else { base }
}

fn add_tokens(tokens: &mut CostTokens, kind: &str, amount: u64) {
    match kind {
        "input" => tokens.input += amount,
        "output" => tokens.output += amount,
        "cache_read" => tokens.cache_read += amount,
        "cache_write_5m" => tokens.cache_write_5m += amount,
        "cache_write_1h" => tokens.cache_write_1h += amount,
        _ => unreachable!("known token category"),
    }
}

pub(crate) fn utc_day(timestamp_ms: i64) -> String {
    let days = timestamp_ms.div_euclid(86_400_000);
    // Howard Hinnant's civil_from_days, with Unix epoch day zero.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}")
}

pub(crate) fn calculate_cost(messages: &[MessageUsage], codex_events: &[CodexUsageEvent]) -> Cost {
    let mut cost = CostBuild::with_table(snapshot());
    for message in messages {
        cost.message(message);
    }
    for event in codex_events {
        cost.codex(event);
    }
    cost.finish()
}

pub(crate) fn codex_files_cost<'a>(
    files: impl IntoIterator<Item = &'a crate::events::FileIndex>,
) -> Cost {
    let mut cost = CostBuild::with_table(snapshot());
    for file in files {
        cost.merge(file.codex_cost());
    }
    cost.finish()
}

#[cfg(test)]
fn calculate_cost_with(
    messages: &[MessageUsage],
    codex_events: &[CodexUsageEvent],
    mut lookup: impl FnMut(&str) -> Option<Price>,
) -> Cost {
    let mut cost = CostBuild::default();
    for message in messages {
        let model = message.model.as_deref().unwrap_or("unknown");
        cost.add(
            model,
            &message.billing,
            message.billing.timestamp,
            message.billing.split_unknown,
            lookup(model),
        );
    }
    for event in codex_events {
        let billing = BillingUsage {
            input: event.tokens.input,
            output: event.tokens.output,
            cache_read: event.tokens.cache_read,
            cache_write_5m: 0,
            cache_write_1h: 0,
            web_search_requests: 0,
            speed: None,
            service_tier: None,
            prompt_size: event.tokens.input + event.tokens.cache_read,
            timestamp: event.timestamp,
            split_unknown: false,
            cache_unknown: false,
        };
        cost.add(
            &event.model,
            &billing,
            event.timestamp,
            false,
            lookup(&event.model),
        );
    }
    cost.finish()
}

pub(crate) fn cost_check_ok(computed: Option<f64>, reported: Option<f64>) -> Option<bool> {
    let (computed, reported) = (computed?, reported?);
    Some((computed - reported).abs() <= reported.abs() * 0.01 + f64::EPSILON)
}

#[cfg(test)]
mod tests {
    use super::{
        Cost, CostBuild, FastPrice, LongContextPrice, Price, calculate_cost_with, cost_check_ok,
        normalize_model_id, price_data, runtime, table,
    };
    use crate::events::{BillingUsage, CodexUsageEvent, MessageUsage, ModelTokens};

    fn usage(
        model: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        write_5m: u64,
        write_1h: u64,
    ) -> MessageUsage {
        MessageUsage {
            offset: 0,
            record_ordinal: None,
            record_ids: Default::default(),
            model: Some(model.to_owned()),
            tokens: crate::Tokens::default(),
            model_tokens: ModelTokens::default(),
            billing: BillingUsage {
                input,
                output,
                cache_read,
                cache_write_5m: write_5m,
                cache_write_1h: write_1h,
                web_search_requests: 0,
                speed: Some("standard".into()),
                service_tier: Some("standard".into()),
                prompt_size: input + cache_read + write_5m + write_1h,
                timestamp: Some(0),
                split_unknown: false,
                cache_unknown: false,
            },
        }
    }

    #[test]
    fn unknown_cache_breakdown_leaves_every_list_price_component_unknown() {
        let rates = std::sync::Arc::new(
            runtime::adapt(include_bytes!("pricing/fixtures/models-dev.json"), 0).unwrap(),
        );
        let mut message = usage("claude-opus-5-5", 100, 20, 0, 0, 0);
        let mut known = CostBuild::with_table(rates.clone());
        known.message(&message);
        assert!(known.finish_step().list.is_some());

        message.billing.cache_unknown = true;
        let mut unknown = CostBuild::with_table(rates);
        unknown.message(&message);
        assert_eq!(unknown.clone().finish_step(), super::StepCost::default());
        let summary = unknown.finish();
        assert_eq!(summary.usd, None);
        assert_eq!(summary.priced_tokens, 0);
        assert_eq!(summary.unpriced_tokens, 120);
    }

    #[test]
    fn routed_models_and_token_coverage() {
        let rates = std::sync::Arc::new(
            runtime::adapt(include_bytes!("pricing/fixtures/models-dev.json"), 0).unwrap(),
        );
        let calculate_cost = |messages: &[MessageUsage], events: &[CodexUsageEvent]| {
            let mut cost = CostBuild::with_table(rates.clone());
            for message in messages {
                cost.message(message)
            }
            for event in events {
                cost.codex(event)
            }
            cost.finish()
        };

        let plain_anthropic = calculate_cost(&[usage("claude-opus-5-5", 100, 20, 0, 0, 0)], &[]);
        for model in [
            "gateway/route/claude-opus-5-5",
            "gateway/route/claude-opus-5-5[1m]",
        ] {
            let routed = calculate_cost(&[usage(model, 100, 20, 0, 0, 0)], &[]);
            assert_eq!(routed.usd, plain_anthropic.usd);
            assert_eq!((routed.priced_tokens, routed.unpriced_tokens), (120, 0));
        }
        let event = CodexUsageEvent {
            model: "gpt-6.1-sol".into(),
            tokens: ModelTokens {
                input: 100,
                output: 20,
                ..Default::default()
            },
            timestamp: Some(0),
        };
        let native = calculate_cost(&[], &[event]);
        let routed = calculate_cost(&[usage("gateway/route/gpt-6.1-sol", 100, 20, 0, 0, 0)], &[]);
        assert_eq!(routed.usd, native.usd);
        assert_eq!((routed.priced_tokens, routed.unpriced_tokens), (120, 0));
        let unknown = calculate_cost(
            &[usage("gateway/route/gpt-6.1-terra", 100, 20, 0, 0, 0)],
            &[],
        );
        assert_eq!(unknown.usd, None);
        assert_eq!((unknown.priced_tokens, unknown.unpriced_tokens), (0, 120));
        assert_eq!(unknown.unpriced_models, ["gateway/route/gpt-6.1-terra"]);
    }

    #[test]
    fn unknown_gateway_models_have_unknown_list_cost() {
        let rates = std::sync::Arc::new(
            runtime::adapt(include_bytes!("pricing/fixtures/models-dev.json"), 0).unwrap(),
        );
        let model = "onsager/codex/unknown-model";
        for (input, output) in [(100, 20), (0, 0)] {
            let mut cost = CostBuild::with_table(rates.clone());
            cost.message(&usage(model, input, output, 0, 0, 0));
            let cost = cost.finish();
            assert_eq!(cost.usd, None);
            assert_eq!(cost.by_model[model].usd, None);
            assert_eq!(cost.unpriced_models, [model]);
            assert_eq!(cost.priced_tokens, 0);
            assert_eq!(cost.unpriced_tokens, input + output);
        }
    }

    #[test]
    fn generated_price_json_parses_and_every_model_has_a_source() {
        let parsed = price_data();
        assert!(!parsed.models.is_empty());
        for (model, row) in &parsed.models {
            assert!(
                !row._source.trim().is_empty(),
                "{model} has no pricing source"
            );
        }
    }

    fn bundled_cost(messages: &[MessageUsage], events: &[CodexUsageEvent]) -> Cost {
        calculate_cost_with(messages, events, super::price_for)
    }

    #[test]
    fn opus_five_prices_match_the_official_cache_rates_and_real_run() {
        let p = super::price_for("claude-opus-5[1m]").unwrap();
        assert_eq!(p.input, Some(5.0));
        assert_eq!(p.output, Some(25.0));
        assert_eq!(p.cache_write_5m, Some(6.25));
        assert_eq!(p.cache_write_1h, Some(10.0));
        assert_eq!(p.cache_read, Some(0.5));
        let mut real = usage("claude-opus-5", 1_034, 2_080, 518_410, 0, 151_872);
        real.billing.prompt_size = 671_316;
        let cost = bundled_cost(&[real], &[]);
        assert!((cost.usd.unwrap() - 1.835095).abs() < 1e-12);
    }

    #[test]
    fn five_minute_and_one_hour_writes_use_their_own_rates() {
        let one_hour = bundled_cost(&[usage("claude-opus-5", 0, 0, 0, 0, 1_000_000)], &[]);
        let five_minutes = bundled_cost(&[usage("claude-opus-5", 0, 0, 0, 1_000_000, 0)], &[]);
        assert_eq!(one_hour.usd, Some(10.0));
        assert_eq!(five_minutes.usd, Some(6.25));
    }

    #[test]
    fn dotted_gpt_version_uses_its_own_price_and_unknown_versions_stay_unpriced() {
        assert_eq!(normalize_model_id("gpt-6.1-sol"), "gpt-6.1-sol");
        assert_eq!(
            super::price_for("gpt-6.1-sol").unwrap().cache_read,
            Some(0.1)
        );
        assert!(super::price_for("gpt-6-sol").is_some());
        assert!(super::price_for("gpt-6.999-sol").is_none());
    }

    #[test]
    fn haiku_five_five_uses_the_standard_rate_at_100k_and_long_rate_above_it() {
        // The prompt threshold includes cached input tokens.
        let at_threshold = usage("claude-haiku-5-5", 90_000, 1_000, 10_000, 0, 0);
        let above_threshold = usage("claude-haiku-5-5", 90_000, 1_000, 10_001, 0, 0);
        assert_eq!(at_threshold.billing.prompt_size, 100_000);
        assert_eq!(above_threshold.billing.prompt_size, 100_001);

        let standard = bundled_cost(&[at_threshold], &[]);
        let long = bundled_cost(&[above_threshold], &[]);
        assert!((standard.usd.unwrap() - 0.0096).abs() < 1e-12);
        assert!((long.usd.unwrap() - 0.04800005).abs() < 1e-12);
    }

    #[test]
    fn haiku_five_five_cache_write_durations_use_their_own_rates() {
        let writes = usage("claude-haiku-5-5", 0, 0, 0, 1_000, 1_000);
        let cost = bundled_cost(&[writes], &[]);
        assert!((cost.usd.unwrap() - 0.000325).abs() < 1e-12);
        assert!(
            (cost.by_model["claude-haiku-5-5"].usd_by_kind["cache_write_5m"] - 0.000125).abs()
                < 1e-12
        );
        assert!(
            (cost.by_model["claude-haiku-5-5"].usd_by_kind["cache_write_1h"] - 0.0002).abs()
                < 1e-12
        );
    }

    #[test]
    fn gpt_six_one_sol_prices_codex_cached_tokens_at_its_catalog_rate() {
        let event = CodexUsageEvent {
            model: "gpt-6.1-sol".into(),
            tokens: ModelTokens {
                input: 100_000,
                output: 100_000,
                cache_write: 0,
                cache_read: 100_000,
            },
            timestamp: Some(0),
        };
        let cost = bundled_cost(&[], &[event]);
        assert!((cost.usd.unwrap() - 1.21).abs() < 1e-12);
        assert_eq!(cost.unpriced_models, Vec::<String>::new());
    }

    #[test]
    fn suffix_maps_to_the_base_price_and_compatibility_shape_stays_stable() {
        assert_eq!(normalize_model_id("claude-opus-5[1m]"), "claude-opus-5");
        let json = serde_json::to_value(table()).unwrap();
        assert_eq!(json["models"]["claude-opus-5"]["cache_write"], 6.25);
        assert!(
            json["models"]["claude-opus-5"]
                .get("cache_write_1h")
                .is_none()
        );
    }

    #[test]
    fn long_context_and_fast_rates_use_only_the_selected_message_facts() {
        let mut p = usage("claude-opus-5", 1, 1, 0, 0, 0);
        p.billing.prompt_size = 101;
        let mut below = p.clone();
        below.billing.prompt_size = 100;
        let tier_price = Price {
            input: Some(3.0),
            output: Some(3.0),
            cache_read: Some(0.1),
            cache_write_5m: Some(1.25),
            cache_write_1h: Some(2.0),
            long_context: Some(LongContextPrice {
                threshold_tokens: 100,
                input: Some(10.0),
                output: Some(20.0),
                cache_read: Some(0.3),
                cache_write_5m: Some(3.75),
                cache_write_1h: Some(6.0),
            }),
            fast: Some(FastPrice::Multiplier { multiplier: 2.0 }),
            web_search_per_1k: None,
        };
        let below_cost = calculate_cost_with(&[below], &[], |_| Some(tier_price));
        let above_cost = calculate_cost_with(&[p.clone()], &[], |_| Some(tier_price));
        assert!((below_cost.usd.unwrap() - 0.000006).abs() < 1e-12);
        assert!((above_cost.usd.unwrap() - 0.00003).abs() < 1e-12);
        let mut fast = p.clone();
        fast.billing.speed = Some("fast".into());
        let fast_cost = bundled_cost(&[fast], &[]);
        assert!((fast_cost.usd.unwrap() - 0.00006).abs() < 1e-12);
        // The official pages do not publish a usable OpenAI long-context
        // threshold, so no such tier is installed in its rows.
        assert!(
            super::price_for("gpt-6-luna")
                .unwrap()
                .long_context
                .is_none()
        );
    }

    #[test]
    fn thinking_is_already_in_output_and_days_sum_to_total() {
        let mut first = usage("claude-opus-5", 1_000_000, 2_000_000, 0, 0, 0);
        first.billing.timestamp = Some(0);
        let mut second = usage("claude-opus-5", 1_000_000, 0, 0, 0, 0);
        second.billing.timestamp = Some(86_400_000);
        let cost = bundled_cost(&[first, second], &[]);
        assert_eq!(cost.usd, Some(60.0));
        assert_eq!(cost.by_day.values().sum::<f64>(), cost.usd.unwrap());
        assert_eq!(
            cost.by_day.keys().cloned().collect::<Vec<_>>(),
            vec!["1970-01-01".to_owned(), "1970-01-02".to_owned()]
        );
    }

    #[test]
    fn cost_check_allows_one_percent_and_flags_larger_gaps() {
        assert_eq!(cost_check_ok(Some(1.009), Some(1.0)), Some(true));
        assert_eq!(cost_check_ok(Some(1.02), Some(1.0)), Some(false));
    }

    #[test]
    fn missing_cache_split_uses_five_minute_rate_and_counts_one_unknown_split() {
        let mut message = usage("claude-opus-5", 0, 0, 0, 1_000_000, 0);
        message.billing.split_unknown = true;
        let cost = bundled_cost(&[message], &[]);
        assert_eq!(cost.usd, Some(6.25));
        assert_eq!(cost.split_unknown_messages, 1);
    }

    #[test]
    fn verified_web_search_charge_is_added_per_thousand_requests() {
        let mut message = usage("claude-opus-5", 0, 0, 0, 0, 0);
        message.billing.web_search_requests = 1;
        let cost = bundled_cost(&[message], &[]);
        assert_eq!(cost.usd, Some(0.01));
    }

    #[test]
    fn codex_token_count_deltas_are_priced_on_their_event_days() {
        let events = [
            CodexUsageEvent {
                model: "gpt-6-luna".into(),
                tokens: ModelTokens {
                    input: 80_000,
                    output: 10_000,
                    cache_write: 0,
                    cache_read: 20_000,
                },
                timestamp: Some(0),
            },
            CodexUsageEvent {
                model: "gpt-6-sol".into(),
                tokens: ModelTokens {
                    input: 70_000,
                    output: 20_000,
                    cache_write: 0,
                    cache_read: 30_000,
                },
                timestamp: Some(86_400_000),
            },
        ];
        let cost = bundled_cost(&[], &events);
        assert!((cost.usd.unwrap() - 0.3592).abs() < 1e-12);
        assert!((cost.by_day["1970-01-01"] - 0.0132).abs() < 1e-12);
        assert!((cost.by_day["1970-01-02"] - 0.346).abs() < 1e-12);
        assert_eq!(cost.by_day.values().sum::<f64>(), cost.usd.unwrap());
    }
}
