//! Render the spend API from one snapshot's grouped ASI rows and one Magpie lookup.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    sync::LazyLock,
};

use chrono::{DateTime, Datelike, Days, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    analytics_magpie::Billing,
    analytics_spend_window::{DAY_MS, HOUR_MS, Window, timestamp},
};

const CAUSES: [&str; 6] = [
    "unmatched_gateway_id",
    "alias",
    "cache_unknown",
    "missing_rate",
    "haiku_long_context",
    "antigravity_unpriced",
];

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Cost {
    pub(crate) exact_usd: Option<f64>,
    metered: Option<f64>,
    listed: Option<f64>,
    combined: Option<f64>,
    tokens: u64,
    unpriced: u64,
    priced_steps: u64,
    unpriced_steps: u64,
    usd_est: Option<f64>,
    cache_low: Option<f64>,
    cache_high: Option<f64>,
    cache_tokens: u64,
    cache_steps: u64,
    #[serde(default)]
    pub(crate) calls: u64,
    #[serde(default)]
    pub(crate) latest_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "CacheValuation::is_empty")]
    cache_valuation: CacheValuation,
}

pub(crate) fn sum(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        _ => a.or(b),
    }
}

fn amount(value: Option<f64>) -> Option<f64> {
    value
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| if v == 0.0 { 0.0 } else { v })
}

fn round(value: f64) -> f64 {
    (value * 1e12).round() / 1e12
}

// The positional representation is shared with the spend SQL payloads.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct CacheValuation {
    usd: Option<f64>,
    estimated_steps: u64,
    estimated_tokens: u64,
    range_only_steps: u64,
    range_only_tokens: u64,
}

impl CacheValuation {
    fn is_empty(&self) -> bool {
        self.usd.is_none() && self.range_only_steps == 0
    }

    fn merge(&mut self, other: &Self) {
        self.usd = sum(self.usd, other.usd);
        self.estimated_steps += other.estimated_steps;
        self.estimated_tokens += other.estimated_tokens;
        self.range_only_steps += other.range_only_steps;
        self.range_only_tokens += other.range_only_tokens;
    }

    fn render(&self, row: &mut Value, cache_steps: u64) {
        if cache_steps == 0 {
            return;
        }
        if let Some(point) = amount(self.usd.map(round)) {
            row["cache_estimated_usd"] = json!(point);
            row["usd_estimated"] = json!(true);
        }
        row["cache_estimated_steps"] = json!(self.estimated_steps);
        row["cache_estimated_tokens"] = json!(self.estimated_tokens);
        row["cache_range_only_steps"] = json!(self.range_only_steps);
        row["cache_range_only_tokens"] = json!(self.range_only_tokens);
    }
}

impl Cost {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.exact_usd = sum(self.exact_usd, other.exact_usd);
        self.metered = sum(self.metered, other.metered);
        self.listed = sum(self.listed, other.listed);
        self.combined = sum(self.combined, other.combined);
        self.usd_est = sum(self.usd_est, other.usd_est);
        self.cache_low = sum(self.cache_low, other.cache_low);
        self.cache_high = sum(self.cache_high, other.cache_high);
        self.cache_tokens += other.cache_tokens;
        self.cache_steps += other.cache_steps;
        self.cache_valuation.merge(&other.cache_valuation);
        self.tokens += other.tokens;
        self.unpriced += other.unpriced;
        self.priced_steps += other.priced_steps;
        self.unpriced_steps += other.unpriced_steps;
        self.calls += other.calls;
        self.latest_ms = self.latest_ms.max(other.latest_ms);
    }

    pub(crate) fn lane_daily(&self, proxy: Option<f64>, plan: Option<f64>) -> LaneDailyCost {
        let rounded = |value: Option<f64>| amount(value.map(round));
        LaneDailyCost {
            verified_metered_usd: rounded(self.exact_usd),
            metered_proxy_usd: rounded(proxy),
            subscription_list_usd: rounded(plan),
            cache_unknown_usd_range: self.bounds(1.0),
            usd_est: self.estimate(1.0),
            total_tokens: self.tokens,
            unpriced_tokens: self.unpriced,
            priced_steps: self.priced_steps,
            unpriced_steps: self.unpriced_steps,
            cache_unknown_tokens: self.cache_tokens,
            cache_unknown_steps: self.cache_steps,
            usage_rows: self.calls,
        }
    }

    fn driver_order(&self, other: &Self) -> std::cmp::Ordering {
        let current = sum(self.usd_est, self.cache_valuation.usd);
        let other_point = sum(other.usd_est, other.cache_valuation.usd);
        other_point
            .is_some()
            .cmp(&current.is_some())
            .then_with(|| {
                other_point
                    .unwrap_or(0.0)
                    .total_cmp(&current.unwrap_or(0.0))
            })
            .then_with(|| {
                other
                    .cache_high
                    .unwrap_or(0.0)
                    .total_cmp(&self.cache_high.unwrap_or(0.0))
            })
            .then_with(|| other.tokens.cmp(&self.tokens))
    }

    pub(crate) fn totals(&self) -> Value {
        let exact = self.exact_usd.unwrap_or(0.0);
        let listed = self.listed.unwrap_or(0.0);
        self.with_band(json!({
            "exact_usd": exact,
            "metered_exact_usd": exact,
            "metered_exact_plus_proxy_usd": self.metered.unwrap_or(0.0),
            "antigravity_list_usd": listed,
            "exact_plus_proxy_usd": self.combined.unwrap_or(0.0),
            "total_tokens": self.tokens, "unpriced_tokens": self.unpriced,
            "priced_steps": self.priced_steps, "unpriced_steps": self.unpriced_steps,
        }))
    }

    fn estimate(&self, divisor: f64) -> Option<f64> {
        amount(self.usd_est.map(|usd| round(usd) / divisor))
    }

    fn bounds(&self, divisor: f64) -> Option<[f64; 2]> {
        let (low, high) = (self.cache_low?, self.cache_high?);
        if high < low {
            return None;
        }
        Some([
            amount(Some(round(low) / divisor))?,
            amount(Some(round(high) / divisor))?,
        ])
    }

    fn with_band(&self, mut row: Value) -> Value {
        row["cache_unknown_usd_range"] = json!(self.bounds(1.0));
        row["cache_unknown_tokens"] = json!(self.cache_tokens);
        row["cache_unknown_steps"] = json!(self.cache_steps);
        self.cache_valuation.render(&mut row, self.cache_steps);
        row
    }

    fn estimates(&self) -> Value {
        self.with_band(json!({"usd_est": self.estimate(1.0), "usd_range": self.bounds(1.0)}))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaneDailyCost {
    verified_metered_usd: Option<f64>,
    metered_proxy_usd: Option<f64>,
    subscription_list_usd: Option<f64>,
    cache_unknown_usd_range: Option<[f64; 2]>,
    usd_est: Option<f64>,
    total_tokens: u64,
    unpriced_tokens: u64,
    priced_steps: u64,
    unpriced_steps: u64,
    cache_unknown_tokens: u64,
    cache_unknown_steps: u64,
    usage_rows: u64,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Detail {
    period: String,
    pub(crate) kind: String,
    #[serde(rename = "harness")]
    pub(crate) label: String,
    model: String,
    cache_unknown: bool,
    method: String,
    cause: String,
    pub(crate) cost: Cost,
}

// These types decode the positional records in analytics_spend_breakdowns.sql.
pub(crate) type NativeSession = (String, String, String);

#[derive(Deserialize)]
pub(crate) struct ScopeBatch {
    host: Option<String>,
    workspace: Option<String>,
    repo: Option<String>,
    machine: Option<String>,
    harness: Option<String>,
    rows: Vec<ScopeRecord>,
}

impl ScopeBatch {
    pub(crate) fn into_rows(self) -> impl Iterator<Item = ScopeDetail> {
        self.rows.into_iter().map(move |mut costs| ScopeDetail {
            facts: Scope {
                host: self.host.clone(),
                workspace: self.workspace.clone(),
                repo: self.repo.clone(),
                thread_id: costs.thread_id.take(),
                lane: None,
            },
            native: self
                .machine
                .clone()
                .zip(self.harness.clone())
                .zip(costs.session.take())
                .map(|((machine, harness), session)| (machine, harness, session)),
            costs: ScopeCosts {
                models: costs.models.map(|models| {
                    models
                        .into_iter()
                        .map(|(harness, model, cost)| (harness, model, cost.into()))
                        .collect()
                }),
                current: costs.current.map(Into::into),
                prior: costs.prior,
                week: costs.week,
                baseline: costs.baseline,
            },
        })
    }
}

pub(crate) struct ScopeDetail {
    facts: Scope,
    pub(crate) native: Option<NativeSession>,
    costs: ScopeCosts,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
struct Scope {
    host: Option<String>,
    workspace: Option<String>,
    repo: Option<String>,
    thread_id: Option<String>,
    #[serde(skip)]
    lane: Option<String>,
}

#[derive(Deserialize)]
struct ScopeRecord {
    thread_id: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    models: Option<Vec<(String, String, ScopeCost)>>,
    #[serde(default)]
    current: Option<ScopeCost>,
    #[serde(default)]
    prior: Option<f64>,
    #[serde(default)]
    week: Option<[Option<f64>; 1]>,
    #[serde(default)]
    baseline: Option<[Option<f64>; 1]>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ScopeCost {
    Exact(f64, u64, u64),
    Full(Box<Cost>),
}

impl From<ScopeCost> for Cost {
    fn from(cost: ScopeCost) -> Self {
        match cost {
            ScopeCost::Exact(usd, tokens, priced_steps) => Self {
                exact_usd: Some(usd),
                metered: Some(usd),
                combined: Some(usd),
                usd_est: Some(usd),
                tokens,
                priced_steps,
                ..Self::default()
            },
            ScopeCost::Full(cost) => *cost,
        }
    }
}

struct ScopeCosts {
    models: Option<Vec<(String, String, Cost)>>,
    current: Option<Cost>,
    prior: Option<f64>,
    week: Option<[Option<f64>; 1]>,
    baseline: Option<[Option<f64>; 1]>,
}

impl ScopeDetail {
    pub(crate) fn resolve_lane(&mut self, lanes: &crate::analytics_t3_snapshots::LaneMap) {
        let scope = &mut self.facts;
        let lane = lanes.lane_for_scope(
            scope.host.as_deref().unwrap_or_default(),
            scope.thread_id.as_deref().unwrap_or_default(),
            scope.thread_id.as_deref(),
            scope.workspace.as_deref(),
            scope.repo.as_deref(),
        );
        scope.lane = (lane != "unattributed").then(|| lane.to_owned());
    }

    pub(crate) fn workspace_input(&mut self) -> Option<(NativeSession, &mut Option<String>)> {
        Some((self.native.take()?, &mut self.facts.workspace))
    }
}

#[derive(Default)]
struct ScopeTotals<'a> {
    models: BTreeMap<(&'a str, &'a str), Cost>,
    current: Cost,
    prior: Option<f64>,
    week: Cost,
    baseline: Cost,
    in_window: bool,
    in_utc: bool,
}

fn scope_row(scope: &Scope, cost: &Cost, prior: Option<f64>, week: &Cost) -> Value {
    let mut row = with_estimates(cost.totals(), cost, prior, week);
    row.as_object_mut()
        .expect("cost object")
        .extend(json!(scope).as_object().expect("scope object").clone());
    row["lane"] = json!(scope.lane);
    row
}

fn render_scopes(report: &mut Value, rows: &[ScopeDetail]) {
    let mut scopes: BTreeMap<&Scope, ScopeTotals<'_>> = BTreeMap::new();
    for row in rows {
        let totals = scopes.entry(&row.facts).or_default();
        for (harness, model, cost) in row.costs.models.iter().flatten() {
            totals
                .models
                .entry((harness, model))
                .or_default()
                .merge(cost);
        }
        if let Some(cost) = &row.costs.current {
            totals.current.merge(cost);
        }
        totals.prior = sum(totals.prior, row.costs.prior);
        totals.week.usd_est = sum(totals.week.usd_est, row.costs.week.and_then(|[cost]| cost));
        totals.baseline.usd_est = sum(
            totals.baseline.usd_est,
            row.costs.baseline.and_then(|[cost]| cost),
        );
        totals.in_window |= row.costs.current.is_some()
            || row.costs.prior.is_some()
            || row.costs.baseline.is_some();
        totals.in_utc |= row.costs.models.is_some() || row.costs.week.is_some();
    }

    let mut today = Vec::new();
    let mut window = Vec::new();
    let mut models = Vec::new();
    for (scope, totals) in scopes {
        if totals.in_utc {
            let mut cost = Cost::default();
            for ((harness, model), model_cost) in totals.models {
                cost.merge(&model_cost);
                models.push((scope, harness, model, model_cost));
            }
            today.push(scope_row(scope, &cost, None, &totals.week));
        }
        if totals.in_window {
            window.push(scope_row(
                scope,
                &totals.current,
                Some(totals.prior.unwrap_or(0.0)),
                &totals.baseline,
            ));
        }
    }
    models.sort_by(
        |(a_scope, a_harness, a_model, a), (b_scope, b_harness, b_model, b)| {
            a.driver_order(b)
                .then_with(|| (a_scope, a_harness, a_model).cmp(&(b_scope, b_harness, b_model)))
        },
    );
    report["by_scope"] = json!(today);
    report["window"]["by_scope"] = json!(window);
    report["by_scope_model"] = Value::Array(
        models
            .into_iter()
            .map(|(scope, harness, model, cost)| {
                let mut row = json!(scope);
                row["harness"] = json!(harness);
                row["model"] = json!(model);
                row["exact_usd"] = json!(cost.exact_usd.unwrap_or(0.0));
                row["total_tokens"] = json!(cost.tokens);
                row["unpriced_tokens"] = json!(cost.unpriced);
                row["priced_steps"] = json!(cost.priced_steps);
                row["unpriced_steps"] = json!(cost.unpriced_steps);
                row["usd_est"] = json!(cost.estimate(1.0));
                row["usd_range"] = json!(cost.bounds(1.0));
                cost.with_band(row)
            })
            .collect(),
    );
}

#[derive(Default)]
struct Period<'a> {
    models: BTreeMap<(&'a str, &'a str), Cost>,
    buckets: BTreeMap<&'a str, Cost>,
    methods: Vec<&'a Detail>,
    kiro: BTreeMap<&'a str, Cost>,
    total: Cost,
}

fn periods(rows: &[Detail]) -> BTreeMap<&str, Period<'_>> {
    let mut periods: BTreeMap<_, Period<'_>> = BTreeMap::new();
    for row in rows {
        let period = periods.entry(row.period.as_str()).or_default();
        match row.kind.as_str() {
            "model" => period
                .models
                .entry((&row.label, &row.model))
                .or_default()
                .merge(&row.cost),
            "bucket" => period
                .buckets
                .entry(&row.label)
                .or_default()
                .merge(&row.cost),
            "method" => period.methods.push(row),
            "kiro" => period.kiro.entry(&row.label).or_default().merge(&row.cost),
            _ => period.total.merge(&row.cost),
        }
    }
    periods
}

fn with_estimates(mut row: Value, now: &Cost, prior: Option<f64>, week: &Cost) -> Value {
    if let Some(prior) = prior {
        row["prior_exact_usd"] = json!(prior);
    }
    row["prev_7d_daily_avg_usd"] = json!(week.estimate(7.0));
    row["usd_est"] = json!(now.estimate(1.0));
    row["usd_range"] = json!(now.bounds(1.0));
    row
}

fn by_model(current: &Period<'_>, prior: Option<&Period<'_>>, week: &Period<'_>) -> Vec<Value> {
    let keys: BTreeSet<_> = current
        .models
        .keys()
        .chain(prior.into_iter().flat_map(|period| period.models.keys()))
        .chain(week.models.keys())
        .collect();
    let empty = Cost::default();
    keys.into_iter()
        .filter_map(|key| {
            let cost = current.models.get(key).unwrap_or(&empty);
            let (harness, model) = *key;
            let week = week.models.get(key).unwrap_or(&empty);
            let prior_exact = prior.map(|period| {
                period
                    .models
                    .get(key)
                    .and_then(|cost| cost.exact_usd)
                    .unwrap_or(0.0)
            });
            if cost.tokens == 0
                && cost.priced_steps == 0
                && cost.unpriced_steps == 0
                && cost.cache_steps == 0
                && cost.cache_tokens == 0
                && cost.estimate(1.0).is_none()
                && cost.bounds(1.0).is_none()
                && week.estimate(7.0).is_none()
                && prior_exact.is_none_or(|usd| usd == 0.0)
            {
                return None;
            }
            let mut row = with_estimates(cost.totals(), cost, prior_exact, week);
            row["harness"] = json!(harness);
            row["model"] = json!(model);
            row["cache_unknown"] = json!(cost.cache_steps > 0);
            Some(row)
        })
        .collect()
}

fn coverage(period: &Period<'_>) -> Value {
    let mut types = BTreeMap::from([("exact", 0), ("proxy", 0), ("range", 0), ("unpriced", 0)]);
    let mut methods: BTreeMap<&str, Cost> = BTreeMap::new();
    let mut causes: BTreeMap<_, _> = CAUSES.into_iter().map(|cause| (cause, 0)).collect();
    for row in &period.methods {
        *types
            .entry(row.method.split(':').next().unwrap_or("unpriced"))
            .or_default() += row.cost.tokens;
        if row.method == "unpriced" {
            *causes.entry(row.cause.as_str()).or_default() += row.cost.tokens;
        }
        methods.entry(&row.method).or_default().merge(&row.cost);
    }
    let total = period.total.tokens;
    types.insert("priced", total.saturating_sub(types["unpriced"]));
    let mut result = json!({"total_tokens": total, "by_method": methods_json(methods), "unpriced_by_cause": causes});
    let cohorts = cache_estimations(period);
    if !cohorts.is_empty() {
        result["cache_estimation"] = json!(cohorts);
    }
    for (kind, tokens) in types {
        result[format!("{kind}_tokens")] = json!(tokens);
        result[format!("{kind}_pct")] = json!(if total == 0 {
            0.0
        } else {
            100.0 * tokens as f64 / total as f64
        });
    }
    result
}

fn cache_estimations(period: &Period<'_>) -> Vec<Value> {
    let mut cohorts = BTreeMap::<(&str, &str, &str), Cost>::new();
    for row in &period.methods {
        if let Some(donor) = row.method.strip_prefix("cache_estimated:") {
            cohorts
                .entry((&row.label, &row.model, donor))
                .or_default()
                .merge(&row.cost);
        }
    }
    cohorts
        .into_iter()
        .map(|((harness, model, donor), cost)| cache_estimation(harness, model, donor, &cost))
        .collect()
}

fn cache_estimation(harness: &str, model: &str, donor: &str, cost: &Cost) -> Value {
    static PROFILES: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(semon_asi::read_pricing::SPEND_CACHE_PROFILES).expect("cache profiles")
    });
    let profile = &PROFILES[donor];
    let native = model
        .strip_prefix("onsager/codex/")
        .or_else(|| model.strip_prefix("onsager/auto/"))
        .or_else(|| model.strip_prefix("group/auto-"))
        .or_else(|| model.strip_prefix("codex/"))
        .unwrap_or(model);
    let mut row = cost.with_band(json!({
        "harness": harness, "model": model, "donor_model": donor,
        "basis": if native == donor { "direct_model" } else { "same_family" },
        "method": "token_weighted_known_split",
        "training_start_utc": profile["training_start_utc"],
        "training_end_utc_exclusive": profile["training_end_utc_exclusive"],
    }));
    if native == donor
        && let Some(error) = profile.get("historical_error")
    {
        row["historical_error"] = error.clone();
    }
    row
}

fn methods_json(methods: BTreeMap<&str, Cost>) -> Value {
    Value::Object(
        methods
            .into_iter()
            .filter(|(_, cost)| {
                cost.tokens != 0
                    || cost.usd_est.unwrap_or(0.0) != 0.0
                    || cost.cache_valuation.range_only_steps != 0
            })
            .map(|(method, cost)| {
                let mut value = cost.estimates();
                value["tokens"] = json!(cost.tokens);
                (method.to_owned(), value)
            })
            .collect(),
    )
}

#[derive(Deserialize, Serialize)]
struct RouteStep {
    response: String,
    method: String,
    estimate: Option<f64>,
    tokens: Option<u64>,
    cache_band: Option<[Option<f64>; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_estimated_usd: Option<f64>,
}

#[derive(Deserialize, Serialize)]
struct RouteSession(Option<String>, String, Vec<RouteStep>);

#[derive(Deserialize, Serialize)]
pub(crate) struct RoutePayload {
    sessions: Option<Vec<RouteSession>>,
    step_count: usize,
}

#[derive(Default)]
struct RouteCost<'a> {
    cost: Cost,
    methods: BTreeMap<&'a str, Cost>,
}

impl<'a> RouteCost<'a> {
    fn add(&mut self, method: &'a str, cost: &Cost) {
        self.cost.merge(cost);
        self.methods.entry(method).or_default().merge(cost);
    }

    fn json(self, route: String, access: &str) -> Value {
        let mut row = self.cost.estimates();
        row["route"] = json!(route);
        row["access"] = json!(access);
        row["calls"] = json!(self.cost.calls);
        row["tokens"] = json!(self.cost.tokens);
        row["by_method"] = methods_json(self.methods);
        row
    }
}

fn decode_response(input: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(input.len());
    let mut bytes = input.as_bytes().iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = (bytes.next()? as char).to_digit(16)?;
            let low = (bytes.next()? as char).to_digit(16)?;
            decoded.push((16 * high + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

fn routes(
    today: &Period<'_>,
    payload: Option<&RoutePayload>,
    magpie: &Billing,
) -> (Vec<Value>, Option<BTreeSet<String>>) {
    let mut routes: BTreeMap<(String, &str), RouteCost<'_>> = BTreeMap::new();
    let mut api = None;
    let payload = payload.filter(|payload| payload.step_count == 0 || payload.sessions.is_some());
    let Some(payload) = payload else {
        for row in &today.methods {
            let key = if row.label == "antigravity" {
                ("google_ultra".into(), "subscription")
            } else {
                (format!("unmatched:{}", row.label), "unknown")
            };
            routes.entry(key).or_default().add(&row.method, &row.cost);
        }
        return (sorted_routes(routes), None);
    };
    let steps: Vec<_> = payload
        .sessions
        .iter()
        .flatten()
        .flat_map(|RouteSession(session, harness, steps)| {
            steps.iter().map(move |step| (session, harness, step))
        })
        .collect();
    let mut native = BTreeMap::new();
    let mut alternate = BTreeMap::new();
    let mut calls = Vec::new();
    let mut gateway_harnesses = BTreeSet::new();
    let mut unjoinable = BTreeSet::new();
    if let Some(observed) = magpie.today.as_ref() {
        let api_routes = api.insert(BTreeSet::new());
        for call in observed.iter().filter(|call| call.is_harness()) {
            let i = calls.len();
            calls.push(call);
            for harness in call.harness.map_or(&["claude", "codex"][..], |h| {
                if h == "codex" {
                    &["codex"]
                } else {
                    &["claude"]
                }
            }) {
                gateway_harnesses.insert(*harness);
                if call.response.is_none()
                    || (call.native_session.is_none() && call.session.is_none())
                {
                    unjoinable.insert(*harness);
                }
            }
            if call.access == "api" {
                api_routes.insert(format!("magpie:{}", call.provider));
            }
            if let Some(response) = call.response.as_deref() {
                for (index, session) in [
                    (&mut native, &call.native_session),
                    (&mut alternate, &call.session),
                ] {
                    if let Some(session) = session.as_deref() {
                        index
                            .entry((session, response))
                            .and_modify(|slot| *slot = None)
                            .or_insert(Some(i));
                    }
                }
            }
        }
    }
    let responses: Vec<_> = steps
        .iter()
        .map(|(_, _, step)| decode_response(&step.response))
        .collect();
    let mut usage = vec![0u64; calls.len()];
    let candidates: Vec<_> = steps
        .iter()
        .zip(&responses)
        .map(|((session, _, _), response)| {
            let key = session.as_deref().zip(response.as_deref());
            let hit = key.and_then(|key| native.get(&key).or_else(|| alternate.get(&key)));
            if let Some(Some(i)) = hit {
                usage[*i] += 1;
            }
            hit.copied()
        })
        .collect();
    for (((session, harness, step), hit), response) in
        steps.into_iter().zip(candidates).zip(responses)
    {
        let (route, access) = match hit {
            Some(Some(i)) if usage[i] == 1 => {
                (format!("magpie:{}", calls[i].provider), calls[i].access)
            }
            _ => {
                let unknown = api.is_none()
                    || hit.is_some()
                    || unjoinable.contains(harness.as_str())
                    || (gateway_harnesses.contains(harness.as_str())
                        && (session.as_ref().is_none_or(String::is_empty)
                            || response.as_ref().is_none_or(String::is_empty)));
                let prefix = if unknown { "unmatched" } else { "direct" };
                (format!("{prefix}:{harness}"), "unknown")
            }
        };
        let tokens = step.tokens.unwrap_or(0);
        let [cache_low, cache_high] = step.cache_band.unwrap_or_default();
        let estimated = step.cache_estimated_usd.is_some();
        let range_only = cache_low.is_some() && cache_high.is_some() && !estimated;
        let cost = Cost {
            usd_est: step.estimate,
            calls: 1,
            tokens,
            cache_low,
            cache_high,
            cache_tokens: if step.cache_band.is_some() { tokens } else { 0 },
            cache_steps: u64::from(step.cache_band.is_some()),
            cache_valuation: CacheValuation {
                usd: step.cache_estimated_usd,
                estimated_steps: u64::from(estimated),
                estimated_tokens: if estimated { tokens } else { 0 },
                range_only_steps: u64::from(range_only),
                range_only_tokens: if range_only { tokens } else { 0 },
            },
            ..Cost::default()
        };
        routes
            .entry((route, access))
            .or_default()
            .add(&step.method, &cost);
    }
    for row in &today.methods {
        let key = match row.label.as_str() {
            "antigravity" => ("google_ultra".into(), "subscription"),
            "codex" | "claude" => continue,
            other => (format!("unmatched:{other}"), "unknown"),
        };
        routes.entry(key).or_default().add(&row.method, &row.cost);
    }
    (sorted_routes(routes), api)
}

fn sorted_routes(routes: BTreeMap<(String, &str), RouteCost<'_>>) -> Vec<Value> {
    let mut rows: Vec<_> = routes.into_iter().collect();
    rows.sort_by(|(_, a), (_, b)| a.cost.driver_order(&b.cost));
    rows.into_iter()
        .map(|((route, access), cost)| cost.json(route, access))
        .collect()
}

fn kiro_report(today: &Period<'_>, week: &Period<'_>) -> Value {
    let summarize = |period: &Period<'_>| {
        let mut result = Cost::default();
        for cost in period.kiro.values() {
            result.merge(cost);
        }
        result
    };
    let current = summarize(today);
    let previous = summarize(week);
    let range = |cost: &Cost, divisor| {
        if cost.cache_steps == 0 {
            Some([0.0, 0.0])
        } else {
            cost.bounds(divisor)
        }
    };
    let days: BTreeMap<_, _> = week
        .kiro
        .iter()
        .chain(today.kiro.iter())
        .map(|(date, cost)| (*date, cost.estimates()))
        .collect();
    json!({
        "today_tokens": current.tokens, "today_usd_range": range(&current, 1.0),
        "prev_7d_daily_tokens": previous.tokens as f64 / 7.0,
        "prev_7d_daily_usd_range": range(&previous, 7.0), "by_day": days, "excluded_from_ratio": true,
    })
}

fn subscription(period: &Period<'_>, provider: &str, divisor: f64) -> Option<f64> {
    let (mut saw_usage, mut cost) = (false, None);
    for row in &period.methods {
        let harness = row.label.as_str();
        let route = if harness == "antigravity" {
            "antigravity"
        } else if harness == "codex" || row.model.contains("codex/") {
            "codex"
        } else {
            "copilot"
        };
        if route == provider
            && !row.cache_unknown
            && matches!(harness, "antigravity" | "codex" | "claude")
        {
            saw_usage = true;
            cost = sum(cost, row.cost.usd_est);
        }
    }
    if saw_usage {
        amount(cost.map(|cost| round(cost) / divisor))
    } else {
        Some(0.0)
    }
}

fn billing_headline(
    today: &Period<'_>,
    week: &Period<'_>,
    routes: &[Value],
    api_routes: Option<BTreeSet<String>>,
    magpie: &Billing,
) -> Value {
    let mut api: BTreeMap<_, Option<f64>> = api_routes
        .iter()
        .flatten()
        .map(|route| (route.as_str(), None))
        .collect();
    let mut subscriptions = BTreeMap::new();
    for row in routes {
        let route = row["route"].as_str().unwrap_or_default();
        match row["access"].as_str() {
            Some("api") => {
                api.insert(route, row["usd_est"].as_f64());
            }
            Some("subscription") => {
                subscriptions.insert(route, row);
            }
            _ => {}
        }
    }
    let today_cash = api_routes
        .as_ref()
        .and_then(|_| api.values().try_fold(0.0, |sum, cost| Some(sum + (*cost)?)));
    let week_cash = magpie.openrouter_week.map(|week| week.daily);
    if magpie.openrouter_week.is_some_and(|week| week.observed) {
        api.entry("magpie:openrouter")
            .or_insert_with(|| api_routes.as_ref().map(|_| 0.0));
    }
    let cash_routes: Vec<_> = api.into_iter().map(|(route, today)| json!({
        "route": route, "today_usd": amount(today),
        "prev_7d_daily_avg_usd": if route == "magpie:openrouter" { week_cash } else { None },
    })).collect();
    let point = |route, label, today, previous| {
        json!({
            "route": route, "label": label, "kind": "point", "today_usd": amount(today),
            "prev_7d_daily_avg_usd": amount(previous),
        })
    };
    let mut listed = vec![point(
        "antigravity",
        "Antigravity",
        subscription(today, "antigravity", 1.0),
        subscription(week, "antigravity", 7.0),
    )];
    for (route, label) in [("codex", "Codex"), ("copilot", "Copilot")] {
        let current = if api_routes.is_some() {
            subscriptions
                .get(format!("magpie:{route}").as_str())
                .map_or(Some(0.0), |row| row["usd_est"].as_f64())
        } else {
            subscription(today, route, 1.0)
        };
        listed.push(point(route, label, current, subscription(week, route, 7.0)));
    }
    if let Some(row) = subscriptions.get("magpie:grok")
        && (row["tokens"].as_u64().unwrap_or(0) > 0 || row["usd_est"].as_f64().unwrap_or(0.0) > 0.0)
    {
        listed.push(point("grok", "Grok", row["usd_est"].as_f64(), None));
    }
    json!({
        "metered_cash": {"today_usd": amount(today_cash.map(round)),
                         "prev_7d_daily_avg_usd": week_cash, "routes": cash_routes},
        "subscription_list_equivalent": listed,
    })
}

fn subscription_plans(day: NaiveDate) -> Value {
    let monthly = std::env::var("SEMON_ANTIGRAVITY_PLAN_USD")
        .ok()
        .and_then(|value| amount(value.parse().ok()))
        .unwrap_or(250.0);
    let next_month = day
        .with_day(1)
        .and_then(|day| (day + Days::new(32)).with_day(1))
        .expect("next month");
    let month_days = (next_month - day.with_day(1).expect("month start")).num_days();
    let plans = [
        json!({"provider": "google_ai_ultra", "label": "Google AI Ultra", "monthly_usd": monthly,
               "daily_amortized_usd": monthly / month_days as f64, "status": "recorded"}),
        missing_plan("copilot", "Copilot"),
        missing_plan("kiro", "Kiro"),
        missing_plan("codex", "Codex"),
    ];
    json!(plans)
}

fn missing_plan(provider: &str, label: &str) -> Value {
    json!({"provider": provider, "label": label, "monthly_usd": null,
           "daily_amortized_usd": null, "status": "price_not_recorded"})
}

fn projection_note(today: &Period<'_>, week: &Period<'_>) -> String {
    let latest = today
        .methods
        .iter()
        .filter(|row| row.label != "antigravity")
        .filter_map(|row| row.cost.latest_ms)
        .max()
        .or(today.total.latest_ms);
    let Some((stamp, fraction)) = latest
        .and_then(|ms| {
            let elapsed = ms.rem_euclid(DAY_MS);
            (elapsed >= 600_000).then(|| {
                (
                    DateTime::from_timestamp_millis(ms),
                    elapsed as f64 / DAY_MS as f64,
                )
            })
        })
        .and_then(|(stamp, fraction)| Some((stamp?, fraction)))
    else {
        return "End-of-day projection needs activity (step or Antigravity turn) at or after 00:10 UTC on the target date.".into();
    };
    let total = |period: &Period<'_>, pick: fn(&Detail) -> bool| {
        period
            .methods
            .iter()
            .filter(|row| !row.cache_unknown && pick(row))
            .fold(None, |total, row| sum(total, row.cost.usd_est))
            .map(round)
    };
    let exact = |row: &Detail| row.label != "antigravity" && row.method == "exact";
    let metered = |row: &Detail| row.label != "antigravity";
    let segment = |pred: fn(&Detail) -> bool| {
        let projected = total(today, pred).map(|n| n / fraction);
        let baseline = total(week, pred).map(|n| n / 7.0);
        let ratio = projected
            .zip(baseline)
            .filter(|(_, b)| *b > 0.0)
            .map_or_else(String::new, |(p, b)| format!(" ({:.2}×)", p / b));
        format!("{} vs {}/day{ratio}", usd(projected), usd(baseline))
    };
    format!(
        "At {}Z ({:.1}% of day), steps with exact prices project to {} · All non-Kiro steps incl. gateway proxies {} · Combined non-Kiro list-equivalent {}.",
        stamp.format("%H:%M"),
        100.0 * fraction,
        segment(exact),
        segment(metered),
        usd(total(today, |_| true).map(|n| n / fraction)),
    )
}

fn usd(amount: Option<f64>) -> String {
    amount.map_or_else(|| "unavailable".into(), |amount| format!("${amount:.2}"))
}

fn value_usd(value: &Value) -> String {
    usd(value.as_f64())
}

fn cash_usd(value: &Value) -> String {
    match value.as_f64() {
        Some(amount) if amount > 0.0 && amount < 0.01 => format!("${amount:.8}"),
        value => usd(value),
    }
}

fn markdown(report: &Value, note: &str) -> Vec<String> {
    let coverage = &report["pricing_coverage"];
    let mut lines = Vec::new();
    for (label, period) in [
        ("Today", &coverage["today"]),
        ("Previous 7 days", &coverage["prev_7d"]),
    ] {
        lines.push(format!(
            "{label} · {} tokens · {:.2}% priced ({:.2}% exact, {:.2}% proxy, {:.2}% cache-estimated, {:.2}% range only)",
            period["total_tokens"],
            period["priced_pct"].as_f64().unwrap_or(0.0),
            period["exact_pct"].as_f64().unwrap_or(0.0),
            period["proxy_pct"].as_f64().unwrap_or(0.0),
            period["cache_estimated_pct"].as_f64().unwrap_or(0.0),
            period["range_pct"].as_f64().unwrap_or(0.0)
        ));
    }
    let billing = &report["billing_headline"];
    let cash = &billing["metered_cash"];
    let previous = &cash["prev_7d_daily_avg_usd"];
    let baseline = if previous.is_null() {
        "unavailable".into()
    } else {
        format!("{}/day", cash_usd(previous))
    };
    lines.push(format!(
        "Metered cash (access=api): today {} · prev 7d {baseline}",
        cash_usd(&cash["today_usd"])
    ));
    let plan = &billing["subscription_plans"][0];
    lines.push(format!("Subscription plan cost: Google AI Ultra {}/day ({}/mo) · Copilot, Kiro, Codex: price not recorded",
        value_usd(&plan["daily_amortized_usd"]), value_usd(&plan["monthly_usd"])));
    let listed: Vec<_> = billing["subscription_list_equivalent"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let label = row["label"].as_str().unwrap_or_default();
            let value = value_usd(&row["today_usd"]);
            format!("{label} {value}")
        })
        .collect();
    lines.push(format!(
        "Subscription usage (list-equivalent): {}",
        listed.join(" · ")
    ));
    let quotas: Vec<_> = report["quota_headroom"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(format!(
                "{} {}",
                row["label"].as_str()?,
                row["summary"].as_str()?
            ))
        })
        .collect();
    lines.push(format!(
        "Quota headroom: {}",
        if quotas.is_empty() {
            "unavailable".into()
        } else {
            quotas.join(" · ")
        }
    ));
    lines.push(note.to_owned());
    let cache_point = |period: &str| report["totals"][period]["cache_estimated_usd"].as_f64();
    lines.push(format!(
        "Estimated (cache split from backtest): today {} · prev 7d {}/day.",
        usd(cache_point("today")),
        usd(cache_point("prev_7d").map(|point| point / 7.0))
    ));
    let drivers: Vec<_> = report["by_scope_model"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .filter_map(|row| {
            let point = row["usd_est"].as_f64().map(|value| usd(Some(value)));
            let cache_point = row["cache_estimated_usd"]
                .as_f64()
                .map(|value| format!("{} estimated from cache split", usd(Some(value))));
            let price = match (point, cache_point) {
                (Some(point), Some(cache_point)) => format!("{point} · {cache_point}"),
                (Some(price), None) | (None, Some(price)) => price,
                (None, None) => "unavailable".into(),
            };
            let model = format!("{}/{}", row["harness"].as_str()?, row["model"].as_str()?);
            let scope = ["repo", "workspace", "host"]
                .into_iter()
                .find_map(|key| row[key].as_str());
            let label = scope.map_or_else(|| model.clone(), |scope| format!("{scope} / {model}"));
            Some(format!("{label} · {price}"))
        })
        .collect();
    lines.push(format!(
        "Top drivers: {}",
        if drivers.is_empty() {
            "none".into()
        } else {
            drivers.join("; ")
        }
    ));
    lines
}

pub(crate) fn declare_totals(
    report: &mut Value,
    as_of: i64,
    evaluated_at: i64,
    estimates: &BTreeMap<String, (f64, f64)>,
) -> Option<()> {
    let today = evaluated_at.div_euclid(DAY_MS) * DAY_MS;
    let stamp = timestamp(as_of)?;
    report["as_of"] = json!(stamp);
    report["generated_at_utc"] = json!(stamp);
    let totals = &mut report["totals"];
    for (key, kind, start, end) in [
        ("today", "calendar", today, as_of),
        ("prev_7d", "calendar", today - 7 * DAY_MS, today),
        ("24h", "rolling", as_of - DAY_MS, as_of),
        ("7d", "rolling", as_of - 7 * DAY_MS, as_of),
        ("30d", "rolling", as_of - 30 * DAY_MS, as_of),
        (
            "same_time_yesterday",
            "calendar",
            today - DAY_MS,
            as_of - DAY_MS,
        ),
    ] {
        let total = &mut totals[key];
        let verified = total["metered_exact_usd"].as_f64()?;
        let &(proxy, subscription) = estimates.get(key)?;
        let estimate = proxy + subscription;
        total["window"] = json!({
            "kind": kind, "tz": "UTC", "start": timestamp(start)?, "end": timestamp(end)?,
            "as_of": stamp,
        });
        total["verified_usd"] = json!(verified);
        total["estimate_components"] = json!({
            "metered_proxy_usd": proxy, "subscription_list_usd": subscription,
        });
        total["estimate_usd"] = json!(estimate);
        total["combined_usd"] = json!(verified + estimate);
    }
    let previous = &mut totals["prev_7d"];
    previous["days"] = json!(7);
    let mut average = serde_json::Map::new();
    for key in [
        "verified_usd",
        "estimate_usd",
        "combined_usd",
        "metered_exact_plus_proxy_usd",
        "exact_plus_proxy_usd",
    ] {
        average.insert(key.to_owned(), json!(previous[key].as_f64()? / 7.0));
    }
    if let Some(point) = previous["cache_estimated_usd"].as_f64() {
        average.insert("cache_estimated_usd".into(), json!(point / 7.0));
    }
    previous["daily_avg"] = Value::Object(average);
    Some(())
}

#[derive(Default)]
pub(crate) struct Hours(BTreeMap<i64, Hour>);

#[derive(Default)]
struct Hour {
    total: AttributionCost,
    scopes: Vec<(u8, ScopeAttribution)>,
}

#[derive(Default, Deserialize)]
struct AttributionCost {
    verified: f64,
    proxy: f64,
    subscription: f64,
    low: Option<f64>,
    high: Option<f64>,
    tokens: u64,
    unpriced: u64,
    priced: u64,
    missing: u64,
    cache_steps: u64,
    cache_tokens: u64,
    valuation: CacheValuation,
}

impl AttributionCost {
    fn render(&self) -> Value {
        let estimate = self.proxy + self.subscription;
        let range = self.low.zip(self.high).and_then(|(low, high)| {
            if !low.is_finite() || !high.is_finite() || low < 0.0 || high < low {
                return None;
            }
            Some([round(low), round(high)])
        });
        let mut row = json!({
            "verified_usd": self.verified, "estimate_usd": estimate,
            "combined_usd": self.verified + estimate,
            "estimate_components": {
                "metered_proxy_usd": self.proxy, "subscription_list_usd": self.subscription,
            },
            "cache_unknown_usd_range": range,
            "total_tokens": self.tokens, "unpriced_tokens": self.unpriced,
            "priced_steps": self.priced, "unpriced_steps": self.missing,
        });
        if self.cache_steps > 0 {
            row["cache_unknown_steps"] = json!(self.cache_steps);
            row["cache_unknown_tokens"] = json!(self.cache_tokens);
            self.valuation.render(&mut row, self.cache_steps);
        }
        row
    }
}

#[derive(Deserialize)]
struct AttributionScope {
    host: Option<String>,
    workspace: Option<String>,
    repo: Option<String>,
    thread_id: Option<String>,
    harness: String,
    model: String,
}

#[derive(Deserialize)]
pub(crate) struct HourRecord(i64, u8, Option<AttributionScope>, AttributionCost);

struct ScopeAttribution {
    scope: AttributionScope,
    cost: AttributionCost,
}

impl FromIterator<HourRecord> for Hours {
    fn from_iter<T: IntoIterator<Item = HourRecord>>(records: T) -> Self {
        let mut hours = Self::default();
        for HourRecord(hour, rank, scope, cost) in records {
            let hour = hours.0.entry(hour).or_default();
            if let Some(scope) = scope {
                hour.scopes.push((rank, ScopeAttribution { scope, cost }));
            } else {
                hour.total = cost;
            }
        }
        for hour in hours.0.values_mut() {
            hour.scopes.sort_by_key(|(rank, _)| *rank);
        }
        hours
    }
}

impl Hours {
    pub(crate) fn render(&self, as_of: i64, evaluated_at: i64) -> Option<Value> {
        let today = evaluated_at.div_euclid(DAY_MS) * DAY_MS;
        let empty = Hour::default();
        let mut rows = Vec::new();
        for start in (today..as_of).step_by(HOUR_MS as usize) {
            let end = (start + HOUR_MS).min(as_of);
            let hour = self.0.get(&start).unwrap_or(&empty);
            let mut row = hour.total.render();
            let scopes: Vec<_> = hour
                .scopes
                .iter()
                .map(|(_, row)| {
                    let mut value = row.cost.render();
                    value["host"] = json!(row.scope.host);
                    value["workspace"] = json!(row.scope.workspace);
                    value["repo"] = json!(row.scope.repo);
                    value["thread_id"] = json!(row.scope.thread_id);
                    value["harness"] = json!(row.scope.harness);
                    value["model"] = json!(row.scope.model);
                    value
                })
                .collect();
            row["bucket"] = json!(timestamp(start)?);
            row["start"] = row["bucket"].clone();
            row["end"] = json!(timestamp(end)?);
            row["partial"] = json!(end - start < HOUR_MS);
            row["top_scopes"] = json!(scopes);
            rows.push(row);
        }
        Some(json!(rows))
    }
}

pub(crate) fn enrich(
    report: &mut Value,
    window: &Window,
    now: i64,
    rows: &[Detail],
    scopes: &[ScopeDetail],
    route_steps: Option<&RoutePayload>,
    magpie: &Billing,
) -> Option<()> {
    let all = periods(rows);
    let empty = Period::default();
    let get = |key| all.get(key).unwrap_or(&empty);
    let (today, week) = (get("today"), get("week"));
    let (current, prior, baseline) = (get("w_current"), get("w_prior"), get("w_baseline"));
    let mut positions = BTreeMap::new();
    let mut buckets = Vec::new();
    let zero = Cost::default();
    for bucket in window
        .buckets
        .iter()
        .filter(|bucket| bucket.period == "current" && bucket.start < now)
    {
        let position = *positions.entry(&bucket.label).or_insert_with(|| {
            let cost = current.buckets.get(bucket.label.as_str()).unwrap_or(&zero);
            let position = buckets.len();
            let (exact, listed) = (cost.exact_usd.unwrap_or(0.0), cost.listed.unwrap_or(0.0));
            buckets.push(cost.with_band(json!({
                "bucket": bucket.label, "exact_usd": exact,
                "metered_exact_plus_proxy_usd": cost.metered.unwrap_or(0.0), "antigravity_list_usd": listed,
                "exact_plus_proxy_usd": cost.combined.unwrap_or(0.0), "total_tokens": cost.tokens, "partial": false,
            })));
            position
        });
        if now < bucket.end {
            buckets[position]["partial"] = json!(true);
        }
    }
    let (start, end) = window.bounds(now)?;
    report["window"] = json!({
        "kind": "calendar", "start": start, "end": end, "as_of": timestamp(now)?,
        "range": window.range, "from_date": window.from.to_string(), "to_date": window.to.to_string(),
        "granularity": window.granularity(), "tz": window.tz,
        "current": current.total.totals(), "prior_comparable": prior.total.totals(),
        "buckets": buckets,
        "by_harness_model": by_model(current, Some(prior), baseline),
    });
    let cohorts = cache_estimations(current);
    if !cohorts.is_empty() {
        report["window"]["cache_estimation"] = json!(cohorts);
    }
    report["by_harness_model"] = json!(by_model(today, None, week));
    report["pricing_coverage"] = json!({"today": coverage(today), "prev_7d": coverage(week)});
    let (routes, api_routes) = routes(today, route_steps, magpie);
    let kiro = kiro_report(today, week);
    let date = NaiveDate::parse_from_str(report["date_utc"].as_str()?, "%Y-%m-%d").ok()?;
    report["billing_headline"] = billing_headline(today, week, &routes, api_routes, magpie);
    report["billing_headline"]["subscription_plans"] = subscription_plans(date);
    report["by_route"] = json!(routes);
    report["quota_headroom"] = json!(magpie.quota);
    render_scopes(report, scopes);
    let note = projection_note(today, week);
    report["digest"] =
        json!({"kiro_range": kiro, "eod_note": note, "markdown_lines": markdown(report, &note)});
    Some(())
}

/// The compact today and completed-week evidence needed to apply external billing.
#[derive(Deserialize, Serialize)]
pub(crate) struct RouteInputs {
    route_steps: RoutePayload,
    today: Vec<Detail>,
    prev_7d: Vec<Detail>,
}

impl RouteInputs {
    pub(crate) fn new(route_steps: RoutePayload) -> Self {
        Self {
            route_steps,
            today: Vec::new(),
            prev_7d: Vec::new(),
        }
    }

    pub(crate) fn summarize(&mut self, rows: &[Detail]) {
        let methods = |period| {
            rows.iter()
                .filter(|row| row.period == period && row.kind == "method")
                .cloned()
                .collect()
        };
        self.today = methods("today");
        self.prev_7d = methods("week");
    }

    pub(crate) fn steps(&self) -> &RoutePayload {
        &self.route_steps
    }

    pub(crate) fn apply(&self, report: &mut Value, magpie: &Billing) {
        let today = Period {
            methods: self.today.iter().collect(),
            ..Period::default()
        };
        let week = Period {
            methods: self.prev_7d.iter().collect(),
            ..Period::default()
        };
        let (routes, api_routes) = routes(&today, Some(&self.route_steps), magpie);
        let headline = billing_headline(&today, &week, &routes, api_routes, magpie);
        for key in ["metered_cash", "subscription_list_equivalent"] {
            report["billing_headline"][key] = headline[key].clone();
        }
        report["by_route"] = json!(routes);
        report["quota_headroom"] = json!(magpie.quota);
        let note = report["digest"]["eod_note"].as_str().unwrap_or_default();
        report["digest"]["markdown_lines"] = json!(markdown(report, note));
    }
}

pub(crate) fn peer_lanes(path: Option<&Path>) -> io::Result<Value> {
    let Some(path) = path else {
        return Ok(Value::Null);
    };
    match crate::analytics_api::read_regular_file(path, super::analytics_api::CONFIG_LIMIT) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(|text| parse_peer_lanes(&text))
            .map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error),
    }
}

fn parse_peer_lanes(text: &str) -> Value {
    let mut projects = BTreeMap::new();
    let mut repos: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    let mut chief_threads = BTreeSet::new();
    for line in text.lines().filter(|line| line.starts_with('|')) {
        let fields: Vec<_> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if !(5..=7).contains(&fields.len())
            || fields[4] != "active"
            || fields[0].is_empty()
            || fields[1].is_empty()
        {
            continue;
        }
        if fields[0] == "Coase · Chief of Staff"
            && semon_asi::projection::t3::valid_token(fields[3])
        {
            chief_threads.insert(fields[3]);
        }
        let lane = match fields[0] {
            "AWB · Harness" => "agent-workbench",
            "Crawlab · Commercial" => "crawlab",
            "Deming · Fleet" => "infra",
            "Duhem · QA" => "duhem",
            "Hayek · Research" => "hayek",
            "Kirzner · Growth" => "kirzner",
            "Ostrom · Control Plane" => "ostrom",
            "Perrow · Infra Operator" => "perrow",
            "Semon · Telemetry" => "semon",
            "Tolmap · Code Maps" => "tolmap",
            name => name,
        };
        if let Some(paths) = fields.get(5) {
            let unique: BTreeSet<_> = paths
                .split(';')
                .map(str::trim)
                .filter(|path| path.starts_with('/'))
                .collect();
            for path in unique {
                projects
                    .entry(format!("{}:{path}", fields[1].to_ascii_lowercase()))
                    .and_modify(|value| *value = "unattributed")
                    .or_insert(lane);
            }
        }
        if let Some(origins) = fields.get(6) {
            for origin in origins.split(';') {
                let repo = origin
                    .trim()
                    .split_once(" (")
                    .map_or(origin.trim(), |(repo, _)| repo);
                let valid = |part: &str| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                };
                if let Some((owner, name)) = repo.split_once('/')
                    && valid(owner)
                    && valid(name)
                    && !repo.eq_ignore_ascii_case("onsager-ai/agent-workbench")
                {
                    repos
                        .entry(format!("github.com/{}", repo.to_ascii_lowercase()))
                        .or_default()
                        .insert(lane);
                }
            }
        }
    }
    let repos: BTreeMap<_, _> = repos
        .into_iter()
        .filter(|(_, lanes)| lanes.len() == 1)
        .filter_map(|(key, lanes)| Some((key, lanes.into_iter().next()?)))
        .collect();
    let chief = chief_threads.first().filter(|_| chief_threads.len() == 1);
    json!({"source": "peers", "projects": projects, "repos": repos, "peer_chief_thread": chief})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_rows_resolve_peers_and_leave_unattributed_lanes_null() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.md");
        std::fs::write(
            &path,
            "| Fixture lane | host-a | env | thread | active | /work/project | example-org/project |\n",
        ).unwrap();
        let lanes = crate::analytics_t3_snapshots::LaneMap::load(None, Some(&path)).unwrap();
        let mut rows = Vec::new();
        for (host, workspace, repo) in [
            ("host-a", Some("/work/project"), None),
            ("host-b", None, Some("github.com/example-org/project")),
            ("host-c", None, None),
        ] {
            let batch: ScopeBatch = serde_json::from_value(json!({
                "host": host, "workspace": workspace, "repo": repo,
                "rows": [{"models": [["claude", "example", [1.0, 2, 1]]], "current": [1.0, 2, 1]}],
            }))
            .unwrap();
            rows.extend(batch.into_rows());
        }
        for row in &mut rows {
            row.resolve_lane(&lanes);
        }
        let mut report = json!({"window": {}});
        render_scopes(&mut report, &rows);
        for scopes in [&report["by_scope"], &report["window"]["by_scope"]] {
            let scopes = scopes.as_array().unwrap();
            assert_eq!(scopes.len(), 3);
            assert_eq!(scopes[0]["lane"], "Fixture lane");
            assert_eq!(scopes[1]["lane"], "Fixture lane");
            assert!(scopes[2].get("lane").unwrap().is_null());
        }
        let model = &report["by_scope_model"][0];
        assert_eq!(model["exact_usd"], 1.0);
        assert_eq!(model["priced_steps"], 1);
        assert_eq!(model["unpriced_steps"], 0);
    }

    #[test]
    fn model_rows_prune_empty_comparison_keys_and_keep_usage_or_estimates() {
        let key = ("claude", "claude-haiku-5-5");
        let mut prior = Period::default();
        prior.models.insert(
            key,
            Cost {
                cache_tokens: 100,
                ..Cost::default()
            },
        );
        let empty = Period::default();
        assert!(by_model(&empty, Some(&prior), &empty).is_empty());
        prior.models.get_mut(&key).unwrap().exact_usd = Some(1.0);
        let rows = by_model(&empty, Some(&prior), &empty);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["prior_exact_usd"], 1.0);
        assert_eq!(rows[0]["exact_usd"], 0.0);
        assert_eq!(rows[0]["total_tokens"], 0);
        prior.models.get_mut(&key).unwrap().exact_usd = Some(0.0);
        assert!(by_model(&empty, Some(&prior), &empty).is_empty());
        prior.models.get_mut(&key).unwrap().exact_usd = None;
        assert!(by_model(&empty, Some(&prior), &empty).is_empty());
        let mut current = Period::default();
        current.models.insert(
            key,
            Cost {
                tokens: 1,
                ..Cost::default()
            },
        );
        let rows = by_model(&current, Some(&prior), &empty);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["prior_exact_usd"], 0.0);
        let mut week = Period::default();
        week.models.insert(
            key,
            Cost {
                tokens: 100,
                ..Cost::default()
            },
        );
        assert!(by_model(&empty, None, &week).is_empty());
        week.models.get_mut(&key).unwrap().usd_est = Some(0.0);
        let rows = by_model(&empty, None, &week);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["prev_7d_daily_avg_usd"], 0.0);
        for cost in [
            Cost {
                tokens: 1,
                ..Cost::default()
            },
            Cost {
                priced_steps: 1,
                ..Cost::default()
            },
            Cost {
                unpriced_steps: 1,
                ..Cost::default()
            },
            Cost {
                cache_steps: 1,
                ..Cost::default()
            },
            Cost {
                cache_tokens: 1,
                ..Cost::default()
            },
            Cost {
                usd_est: Some(0.0),
                ..Cost::default()
            },
            Cost {
                cache_low: Some(0.0),
                cache_high: Some(1.0),
                ..Cost::default()
            },
        ] {
            let mut current = Period::default();
            current.models.insert(key, cost);
            assert_eq!(by_model(&current, Some(&prior), &empty).len(), 1);
        }
    }

    #[test]
    fn model_rows_merge_priced_and_cache_unknown_usage_once() {
        let rows = [
            Detail {
                period: "today".into(),
                kind: "model".into(),
                label: "claude".into(),
                model: "claude-opus-4-5".into(),
                cache_unknown: false,
                method: "exact".into(),
                cause: String::new(),
                cost: Cost {
                    exact_usd: Some(3.0),
                    metered: Some(3.0),
                    combined: Some(3.0),
                    usd_est: Some(3.0),
                    tokens: 100,
                    priced_steps: 1,
                    ..Cost::default()
                },
            },
            Detail {
                period: "today".into(),
                kind: "model".into(),
                label: "claude".into(),
                model: "claude-opus-4-5".into(),
                cache_unknown: true,
                method: "range".into(),
                cause: String::new(),
                cost: Cost {
                    tokens: 50,
                    cache_tokens: 50,
                    cache_steps: 1,
                    cache_low: Some(0.5),
                    cache_high: Some(2.0),
                    ..Cost::default()
                },
            },
            Detail {
                period: "today".into(),
                kind: "model".into(),
                label: "claude".into(),
                model: "claude-opus-4-5".into(),
                cache_unknown: false,
                method: "unpriced".into(),
                cause: "missing_rate".into(),
                cost: Cost {
                    tokens: 20,
                    unpriced: 20,
                    unpriced_steps: 1,
                    ..Cost::default()
                },
            },
        ];
        let mut rows = rows.to_vec();
        for (cache_unknown, usd) in [(false, 7.0), (true, 14.0)] {
            rows.push(Detail {
                period: "week".into(),
                kind: "model".into(),
                label: "claude".into(),
                model: "claude-opus-4-5".into(),
                cache_unknown,
                method: "exact".into(),
                cause: String::new(),
                cost: Cost {
                    exact_usd: Some(usd),
                    usd_est: Some(usd),
                    ..Cost::default()
                },
            });
        }
        let periods = periods(&rows);
        let today = periods.get("today").unwrap();
        let week = periods.get("week").unwrap();
        let models = by_model(today, None, week);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["harness"], "claude");
        assert_eq!(models[0]["model"], "claude-opus-4-5");
        assert_eq!(models[0]["cache_unknown"], true);
        assert_eq!(models[0]["exact_usd"], 3.0);
        assert_eq!(models[0]["cache_unknown_usd_range"], json!([0.5, 2.0]));
        assert_eq!(models[0]["cache_unknown_steps"], 1);
        assert_eq!(models[0]["unpriced_steps"], 1);
        assert_eq!(models[0]["unpriced_tokens"], 20);
        assert_eq!(models[0]["total_tokens"], 170);
        assert_eq!(models[0]["prev_7d_daily_avg_usd"], 3.0);
    }

    #[test]
    fn model_rows_keep_distinct_harness_and_model_identities() {
        let rows = ["claude", "codex"]
            .into_iter()
            .map(|harness| Detail {
                period: "today".into(),
                kind: "model".into(),
                label: harness.into(),
                model: "opus".into(),
                cache_unknown: false,
                method: "exact".into(),
                cause: String::new(),
                cost: Cost {
                    exact_usd: Some(1.0),
                    usd_est: Some(1.0),
                    tokens: 1,
                    ..Cost::default()
                },
            })
            .collect::<Vec<_>>();
        let periods = periods(&rows);
        let today = periods.get("today").unwrap();
        assert_eq!(by_model(today, None, &Period::default()).len(), 2);
    }

    #[test]
    fn reads_optional_operator_peer_registry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.md");
        assert_eq!(peer_lanes(None).unwrap(), Value::Null);
        assert_eq!(peer_lanes(Some(&path)).unwrap(), Value::Null);

        std::fs::write(
            &path,
            "| Fixture lane | host-a | env | thread | active | /work/project | example-org/project |\n",
        )
        .unwrap();
        assert_eq!(
            peer_lanes(Some(&path)).unwrap(),
            json!({
                "source": "peers",
                "peer_chief_thread": null,
                "projects": {"host-a:/work/project": "Fixture lane"},
                "repos": {"github.com/example-org/project": "Fixture lane"},
            }),
        );
    }

    #[test]
    fn merging_costs_adds_each_band_endpoint_and_preserves_the_point_estimate() {
        let mut cost = Cost {
            exact_usd: Some(10.0),
            metered: Some(12.0),
            listed: Some(3.0),
            combined: Some(15.0),
            usd_est: Some(15.0),
            ..Cost::default()
        };
        let cache = Cost {
            cache_low: Some(1.25),
            cache_high: Some(4.0),
            cache_tokens: 100,
            cache_steps: 2,
            cache_valuation: CacheValuation {
                range_only_steps: 2,
                range_only_tokens: 100,
                ..CacheValuation::default()
            },
            ..Cost::default()
        };
        assert_eq!(cost.driver_order(&cache), std::cmp::Ordering::Less);
        assert_eq!(
            cache.driver_order(&Cost::default()),
            std::cmp::Ordering::Less
        );
        cost.merge(&cache);
        cost.merge(&cache);
        assert_eq!(cost.totals()["metered_exact_plus_proxy_usd"], 12.0);
        assert_eq!(cost.totals()["exact_plus_proxy_usd"], 15.0);
        assert_eq!(
            cost.estimates(),
            json!({
                "usd_est": 15.0, "usd_range": [2.5, 8.0], "cache_unknown_usd_range": [2.5, 8.0],
                "cache_unknown_tokens": 200, "cache_unknown_steps": 4,
                "cache_estimated_steps": 0, "cache_estimated_tokens": 0,
                "cache_range_only_steps": 4, "cache_range_only_tokens": 200,
            })
        );
    }
}
