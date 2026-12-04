use super::{
    CACHE_FILE, EffectiveTable, GOOGLE, REQUIRED_PROVIDERS, invalid, lock_cache, persist,
    read_cache, read_pricing_file, validate_rate,
};
use crate::pricing::history::{Interval, Kind, Selector, Series};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedInterval {
    provider: String,
    model: String,
    selector: Selector,
    valid_from: i64,
    valid_to: i64,
    effective_date_source: String,
    amount: f64,
    source: String,
}

impl SeedInterval {
    fn model_key(&self) -> (&str, &str) {
        (&self.provider, &self.model)
    }

    fn validate(&self, learned_at: i64) -> io::Result<()> {
        self.validate_date(learned_at, false)
    }

    fn validate_date(&self, learned_at: i64, published_utc_day: bool) -> io::Result<()> {
        let (provider, model) = self.model_key();
        let context = || format!("provider {provider} model {model} at {}", self.valid_from);
        if (provider != GOOGLE && !REQUIRED_PROVIDERS.contains(&provider))
            || model.len() > 512
            || model.split('/').any(|part| {
                part.is_empty()
                    || matches!(part, "." | "..")
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
        {
            return Err(invalid(format!("{}: invalid provider or model", context())));
        }
        if self.valid_from <= 0 || self.valid_from >= learned_at || self.valid_to <= self.valid_from
        {
            return Err(invalid(format!("{}: invalid seed interval", context())));
        }
        let Selector {
            fast,
            threshold,
            kind,
        } = self.selector;
        let ttl = matches!(kind, Kind::CacheWrite5m | Kind::CacheWrite1h);
        validate_rate(self.amount)?;
        if !matches!(self.source.as_str(), "models_dev" | "models_dev_v2")
            || (self.source == "models_dev_v2" && (!ttl || fast))
            || (ttl && provider != "anthropic")
            || (fast && provider == GOOGLE)
            || threshold.is_some_and(|size| size == 0 || size >= 1 << 53)
            || (kind == Kind::Boundary && threshold.is_none_or(|size| self.amount != size as f64))
            || kind == Kind::WebSearch
        {
            return Err(invalid(format!(
                "{}: invalid rate selector or source",
                context()
            )));
        }
        let citation = self
            .effective_date_source
            .strip_prefix("https://github.com/anomalyco/models.dev/blob/")
            .and_then(|rest| rest.split_once('/'))
            .and_then(|(sha, rest)| {
                (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(rest)
            })
            .and_then(|rest| {
                rest.strip_prefix(&format!("providers/{provider}/models/{model}.toml@"))
            })
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok());
        if citation.is_none_or(|date| {
            let at = date.timestamp_millis();
            date.offset().local_minus_utc() != 0
                || date.timestamp_subsec_nanos() != 0
                || (at != self.valid_from
                    && !(published_utc_day && at - at.rem_euclid(86_400_000) == self.valid_from))
        }) {
            return Err(invalid(format!(
                "{}: invalid effective_date_source",
                context()
            )));
        }
        Ok(())
    }
}

const BUNDLED_AT: i64 = 1_796_169_600_000; // 2026-12-02T00:00:00Z

pub(super) fn is_bundled_google(interval: &Interval) -> bool {
    interval.learned_at == BUNDLED_AT && interval.effective_date_source.is_some()
}

/// Add reviewed published prices to the effective catalog. A later runtime
/// observation can supersede the latest published interval. Keep the raw
/// observation cache intact, including observations before published coverage.
pub(super) fn add_bundled_google_history(table: &mut EffectiveTable) {
    static SEED: std::sync::OnceLock<Vec<SeedInterval>> = std::sync::OnceLock::new();
    let seed = SEED.get_or_init(|| {
        let mut rows: Vec<SeedInterval> =
            serde_json::from_str(include_str!("google-history.json")).expect("bundled Google seed");
        for row in &rows {
            row.validate_date(BUNDLED_AT, true)
                .expect("valid bundled Google rate and citation");
        }
        rows.sort_by(|a, b| {
            (a.model_key(), a.selector, a.valid_from).cmp(&(
                b.model_key(),
                b.selector,
                b.valid_from,
            ))
        });
        rows
    });
    let models = table.history.entry(GOOGLE.into()).or_default();
    for group in seed.chunk_by(|a, b| a.model == b.model && a.selector == b.selector) {
        let first = &group[0];
        let latest = &group[group.len() - 1];
        let series = models.entry(first.model.clone()).or_default();
        let index = series
            .iter()
            .position(|s| s.selector == first.selector)
            .unwrap_or_else(|| {
                series.push(Series {
                    selector: first.selector,
                    intervals: Vec::new(),
                });
                series.len() - 1
            });
        let intervals = &mut series[index].intervals;
        let start = intervals.partition_point(|i| i.valid_from < first.valid_from);
        let end = intervals.partition_point(|i| i.valid_from < latest.valid_from);
        let cutoff = intervals.get(end).map_or(i64::MAX, |i| i.valid_from);
        if let Some(prior) = intervals[..start].last_mut()
            && prior.valid_to.is_none_or(|to| to > first.valid_from)
        {
            prior.valid_to = Some(first.valid_from);
        }
        intervals.splice(
            start..end,
            group.iter().filter_map(|entry| {
                let to = entry.valid_to.min(cutoff);
                (entry.valid_from < to).then(|| Interval {
                    valid_from: entry.valid_from,
                    valid_to: (to != i64::MAX).then_some(to),
                    learned_at: BUNDLED_AT,
                    effective_date_source: Some(entry.effective_date_source.clone()),
                    amount: entry.amount,
                    source: entry.source.clone(),
                })
            }),
        );
    }
    table.validate().expect("valid bundled Google rate history");
    table
        .seal()
        .expect("bundled Google rate history serializes");
}

/// Summary of a proposed or applied history import.
#[derive(Debug, Serialize)]
pub struct BackfillStats {
    intervals_added: usize,
    intervals_extended: usize,
    selectors_touched: usize,
    old_valuation_fingerprint: String,
    new_valuation_fingerprint: String,
    unchanged_live_observations: usize,
}

/// Import a reviewed models.dev seed into the existing XDG pricing history.
/// Dry runs acquire the same lock and validate the proposed table in memory.
pub fn backfill_history(input: &Path, dry_run: bool) -> io::Result<BackfillStats> {
    backfill_at(&crate::state_dir().join(CACHE_FILE), input, dry_run)
}

pub(crate) fn backfill_at(path: &Path, input: &Path, dry_run: bool) -> io::Result<BackfillStats> {
    let seed = read_pricing_file(input)?;
    let _lock = lock_cache(path)?;
    let mut table = read_cache(path)?;
    let learned_at = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis(),
    )
    .map_err(|_| invalid("invalid backfill observation time"))?;
    let stats = merge(&mut table, seed, learned_at)?;
    if !dry_run && stats.selectors_touched > 0 {
        persist(path, &table)?;
    } else if dry_run && stats.selectors_touched > 0 {
        super::encode_cache(&table)?;
    }
    Ok(stats)
}

fn merge(
    table: &mut EffectiveTable,
    mut seed: Vec<SeedInterval>,
    learned_at: i64,
) -> io::Result<BackfillStats> {
    let mut stats = BackfillStats {
        intervals_added: 0,
        intervals_extended: 0,
        selectors_touched: 0,
        old_valuation_fingerprint: table.fingerprint.clone(),
        new_valuation_fingerprint: String::new(),
        unchanged_live_observations: table
            .history
            .values()
            .flat_map(|models| models.values())
            .flatten()
            .flat_map(|series| &series.intervals)
            .filter(|i| i.valid_from == i.learned_at)
            .count(),
    };
    let fetched_at =
        i64::try_from(table.fetched_at).map_err(|_| invalid("invalid observation time"))?;
    for interval in &seed {
        interval.validate(learned_at)?;
    }
    seed.sort_by(|a, b| {
        (a.model_key(), a.selector, a.valid_from).cmp(&(b.model_key(), b.selector, b.valid_from))
    });
    for model_seed in seed.chunk_by(|a, b| a.model_key() == b.model_key()) {
        let (provider, model) = model_seed[0].model_key();
        let series = table
            .history
            .entry(provider.into())
            .or_default()
            .entry(model.into())
            .or_default();
        for group in model_seed.chunk_by(|a, b| a.selector == b.selector) {
            let selector = group[0].selector;
            if group
                .windows(2)
                .any(|pair| pair[0].valid_to > pair[1].valid_from)
            {
                return Err(invalid(format!(
                    "provider {provider} model {model}: overlapping seed intervals for {selector:?}"
                )));
            }
            let index = series
                .iter()
                .position(|s| s.selector == selector)
                .unwrap_or_else(|| {
                    series.push(Series {
                        selector,
                        intervals: Vec::new(),
                    });
                    series.len() - 1
                });
            let intervals = &mut series[index].intervals;
            let cutoff = intervals
                .iter()
                .find(|i| i.valid_from == i.learned_at)
                .map_or(fetched_at, |i| i.valid_from);
            let mut touched = false;
            for entry in group {
                let end = entry.valid_to.min(cutoff);
                if end <= entry.valid_from {
                    return Err(invalid(format!(
                        "provider {provider} model {model}: seed starts at or after observation cutoff for {selector:?}"
                    )));
                }
                match intervals.binary_search_by_key(&entry.valid_from, |i| i.valid_from) {
                    Ok(n) if matches_seed(&intervals[n], entry) => {
                        let interval = &intervals[n];
                        if interval.valid_to == Some(end) {
                            continue;
                        }
                        if interval.valid_to.is_none_or(|old_end| old_end > end)
                            || intervals
                                .get(n + 1)
                                .is_some_and(|next| end > next.valid_from)
                        {
                            return Err(invalid(format!(
                                "provider {provider} model {model}: conflicting interval for {selector:?}"
                            )));
                        }
                        let interval = &mut intervals[n];
                        interval.valid_to = Some(end);
                        interval.learned_at = learned_at;
                        stats.intervals_extended += 1;
                    }
                    Ok(_) => {
                        return Err(invalid(format!(
                            "provider {provider} model {model}: conflicting interval for {selector:?}"
                        )));
                    }
                    Err(n) => {
                        intervals.insert(
                            n,
                            Interval {
                                valid_from: entry.valid_from,
                                valid_to: Some(end),
                                learned_at,
                                effective_date_source: Some(entry.effective_date_source.clone()),
                                amount: entry.amount,
                                source: entry.source.clone(),
                            },
                        );
                        stats.intervals_added += 1;
                    }
                }
                touched = true;
            }
            if touched {
                stats.selectors_touched += 1;
            }
        }
        validate_context(series)
            .map_err(|error| invalid(format!("provider {provider} model {model}: {error}")))?;
    }
    table.validate()?;
    table.seal()?;
    stats
        .new_valuation_fingerprint
        .clone_from(&table.fingerprint);
    Ok(stats)
}

fn matches_seed(interval: &Interval, seed: &SeedInterval) -> bool {
    interval.valid_from < interval.learned_at
        && interval.amount == seed.amount
        && interval.source == seed.source
        && interval.effective_date_source.as_deref() == Some(seed.effective_date_source.as_str())
}

fn validate_context(series: &[Series]) -> io::Result<()> {
    // A context rate itself selects a tier, even if its boundary series is
    // absent. Reject simultaneous thresholds that lookup cannot represent.
    for fast in [false, true] {
        let mut ranges: Vec<_> = series
            .iter()
            .filter(|s| s.selector.fast == fast)
            .filter_map(|s| Some((s.selector.threshold?, &s.intervals)))
            .flat_map(|(size, intervals)| {
                intervals
                    .iter()
                    .map(move |i| (i.valid_from, i.valid_to.unwrap_or(i64::MAX), size))
            })
            .collect();
        ranges.sort_unstable();
        let (mut active_end, mut active_size) = (i64::MIN, 0);
        for (start, end, size) in ranges {
            if start < active_end && size != active_size {
                return Err(invalid("overlapping context thresholds"));
            }
            if end > active_end {
                (active_end, active_size) = (end, size);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::runtime::{adapt, recorded_rates, recorded_snapshot};
    use serde_json::{Value, json};
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const START: i64 = 1_792_713_600_000;
    const OBSERVED: i64 = START + 60_000;
    const FETCHED: i64 = OBSERVED + 60_000;
    const MODEL: &str = "claude-sonnet-4-5";
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn live_table() -> EffectiveTable {
        let body = include_bytes!("../fixtures/models-dev.json");
        let first = adapt(body, OBSERVED as u64).unwrap();
        let mut later = adapt(body, FETCHED as u64).unwrap();
        later.observe_rates(Some(&first)).unwrap();
        later
    }

    fn seed() -> Value {
        json!({
            "provider": "anthropic",
            "model": MODEL,
            "selector": {"fast": false, "threshold": null, "kind": "input"},
            "valid_from": START,
            "valid_to": FETCHED,
            "effective_date_source": "https://github.com/anomalyco/models.dev/blob/0123456789abcdef0123456789abcdef01234567/providers/anthropic/models/claude-sonnet-4-5.toml@2026-10-23T00:00:00Z",
            "source": "models_dev",
            "amount": 2,
        })
    }

    fn typed(rows: Value) -> Vec<SeedInterval> {
        serde_json::from_value(rows).unwrap()
    }

    #[test]
    fn bundled_argon_cutover_applies_with_a_saved_promo_observation() {
        let id = "gemini-4-argon";
        let cutover = 1_796_083_200_000_i64;
        let mut catalog: Value =
            serde_json::from_slice(include_bytes!("../fixtures/models-dev.json")).unwrap();
        catalog[GOOGLE] = json!({
            "id": GOOGLE,
            "models": { (id): {"id": id, "cost": {"input": 2, "cache_read": 0.10, "output": 10}} }
        });
        let observe =
            |at, catalog: &Value| adapt(&serde_json::to_vec(catalog).unwrap(), at as u64).unwrap();
        let promo = observe(cutover - 100, &catalog);
        let mut effective = promo.clone();
        add_bundled_google_history(&mut effective);
        let input =
            |table: &EffectiveTable, at| table.execution_price(GOOGLE, id, at).unwrap().input;
        assert_eq!(input(&effective, cutover - 101), Some(2.0));
        assert_eq!(input(&effective, cutover - 1), Some(2.0));
        assert_eq!(input(&effective, cutover), Some(4.0));

        catalog[GOOGLE]["models"][id]["cost"]["input"] = json!(5);
        let mut later = observe(cutover + 100, &catalog);
        later.observe_rates(Some(&promo)).unwrap();
        add_bundled_google_history(&mut later);
        assert_eq!(input(&later, cutover - 1), Some(2.0));
        assert_eq!(input(&later, cutover + 99), Some(4.0));
        assert_eq!(input(&later, cutover + 100), Some(5.0));
        assert!(recorded_rates(&recorded_snapshot(&later), &later.fingerprint).is_ok());
    }

    #[test]
    fn backfill_clamps_to_first_observation_and_is_idempotent() {
        let mut table = live_table();
        let observed_history = table.history.clone();
        let previous = recorded_rates(&recorded_snapshot(&table), &table.fingerprint).unwrap();
        let open_rates = serde_json::to_value(&table.providers).unwrap();
        let before = table.fingerprint.clone();
        let stats = merge(&mut table, typed(json!([seed()])), FETCHED + 1).unwrap();
        assert_eq!(stats.intervals_added, 1);
        assert_eq!(stats.selectors_touched, 1);
        assert_eq!(stats.old_valuation_fingerprint, before);
        assert_ne!(stats.new_valuation_fingerprint, before);
        table.validate().unwrap();
        table.seal().unwrap();
        assert_eq!(table.fingerprint, stats.new_valuation_fingerprint);
        assert_eq!(table.fetched_at, FETCHED as u64);
        assert_eq!(serde_json::to_value(&table.providers).unwrap(), open_rates);
        assert_eq!(table.execution_price("anthropic", MODEL, START - 1), None);
        assert_eq!(
            table
                .execution_price("anthropic", MODEL, START)
                .unwrap()
                .input,
            Some(2.0)
        );
        assert_eq!(
            table
                .execution_price("anthropic", MODEL, OBSERVED)
                .unwrap()
                .input,
            Some(3.0)
        );
        let after = recorded_rates(&recorded_snapshot(&table), &table.fingerprint).unwrap();
        let added = after.iter().find(|r| r.valid_from == START).unwrap();
        assert_eq!(added.valid_to, Some(OBSERVED));
        assert_eq!(added.learned_at, FETCHED + 1);
        let mut observed_count = 0;
        for (provider, models) in observed_history {
            for (model, series) in models {
                for old in series {
                    let new = table.history[&provider][&model]
                        .iter()
                        .find(|series| series.selector == old.selector)
                        .unwrap();
                    let observed: Vec<_> = new
                        .intervals
                        .iter()
                        .filter(|i| i.valid_from == i.learned_at)
                        .collect();
                    assert_eq!(
                        serde_json::to_value(&old.intervals).unwrap(),
                        serde_json::to_value(&observed).unwrap()
                    );
                    observed_count += observed.len();
                }
            }
        }
        assert_eq!(observed_count, stats.unchanged_live_observations);
        for mut rate in previous {
            rate.fingerprint.clone_from(&table.fingerprint);
            assert!(after.contains(&rate));
        }

        let repeated = merge(&mut table, typed(json!([seed()])), FETCHED + 2).unwrap();
        assert_eq!(repeated.intervals_added, 0);
        assert_eq!(repeated.selectors_touched, 0);
        assert_eq!(
            repeated.old_valuation_fingerprint,
            repeated.new_valuation_fingerprint
        );
    }

    #[test]
    fn backfill_admits_explicit_anthropic_ttls_before_cache_cutoff() {
        let mut table = live_table();
        let rows = [("cache_write5m", 2.5), ("cache_write1h", 4.0)].map(|(kind, amount)| {
            let mut ttl = seed();
            ttl["selector"]["kind"] = json!(kind);
            ttl["source"] = json!("models_dev_v2");
            ttl["amount"] = json!(amount);
            ttl["valid_to"] = json!(FETCHED + 2);
            ttl
        });
        let stats = merge(&mut table, typed(json!(rows)), FETCHED + 1).unwrap();
        assert_eq!(stats.intervals_added, 2);
        let backfilled = table.execution_price("anthropic", MODEL, START).unwrap();
        assert_eq!(backfilled.cache_write_5m, Some(2.5));
        assert_eq!(backfilled.cache_write_1h, Some(4.0));
        let observed = table.execution_price("anthropic", MODEL, FETCHED).unwrap();
        assert_eq!(observed.cache_write_5m, None);
        assert_eq!(observed.cache_write_1h, None);
    }

    #[test]
    fn backfill_extends_dated_long_context_cache_rates_to_first_live_observation() {
        let mut table = live_table();
        let ranges = [
            ("cache_write5m", Kind::CacheWrite5m, 0.625),
            ("cache_write1h", Kind::CacheWrite1h, 1.0),
        ];
        let mut rates = crate::pricing::history::Rates::new();
        let seeds: Vec<_> = ranges
            .iter()
            .map(|&(name, kind, amount)| {
                rates.insert(
                    Selector {
                        fast: false,
                        threshold: Some(100_000),
                        kind,
                    },
                    (amount, "models_dev_v2".into()),
                );
                let mut row = seed();
                row["selector"] = json!({"fast": false, "threshold": 100_000, "kind": name});
                row["amount"] = json!(amount);
                row["source"] = json!("models_dev_v2");
                row["valid_to"] = json!(OBSERVED);
                row
            })
            .collect();
        let series = table
            .history
            .get_mut("anthropic")
            .unwrap()
            .get_mut(MODEL)
            .unwrap();
        let mut boundary = Vec::new();
        crate::pricing::history::observe(
            &mut boundary,
            [(
                Selector {
                    fast: false,
                    threshold: Some(100_000),
                    kind: Kind::Boundary,
                },
                (100_000.0, "models_dev".into()),
            )]
            .into(),
            OBSERVED,
        );
        let mut ttls = Vec::new();
        crate::pricing::history::observe(&mut ttls, rates, FETCHED);
        series.extend(boundary);
        series.extend(ttls);
        merge(&mut table, typed(json!(seeds)), FETCHED + 1).unwrap();

        let cost = |table: EffectiveTable, at| {
            let mut cost = crate::pricing::CostBuild::with_table(std::sync::Arc::new(table));
            cost.observe(
                "anthropic",
                Some(MODEL),
                &crate::events::BillingUsage {
                    cache_write_5m: 100_001,
                    cache_write_1h: 1,
                    prompt_size: 100_002,
                    timestamp: Some(at),
                    ..Default::default()
                },
            );
            cost.finish_step().list
        };
        assert_eq!(cost(table.clone(), OBSERVED), None);
        let expected = cost(table.clone(), FETCHED).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "semon-backfill-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let path = dir.join(CACHE_FILE);
        let input = dir.join("seed.json");
        persist(&path, &table).unwrap();
        let before = fs::read(&path).unwrap();
        let extended: Vec<_> = seeds
            .into_iter()
            .map(|mut row| {
                row["valid_to"] = json!(FETCHED + 1);
                row
            })
            .collect();
        fs::write(&input, json!(extended).to_string()).unwrap();
        let preview = backfill_at(&path, &input, true).unwrap();
        assert_eq!(preview.intervals_extended, 2);
        assert_eq!(fs::read(&path).unwrap(), before);

        let applied = backfill_at(&path, &input, false).unwrap();
        assert_eq!(applied.intervals_added, 0);
        assert_eq!(applied.intervals_extended, 2);
        assert_ne!(
            applied.old_valuation_fingerprint,
            applied.new_valuation_fingerprint
        );
        let saved = read_cache(&path).unwrap();
        assert_eq!(cost(saved.clone(), OBSERVED), Some(expected));
        assert_eq!(cost(saved, FETCHED), Some(expected));
        assert_eq!(
            backfill_at(&path, &input, false)
                .unwrap()
                .intervals_extended,
            0
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backfill_rejects_uncited_unsupported_and_conflicting_rates() {
        let learned_at = FETCHED + 1;
        let mut missing = seed();
        missing
            .as_object_mut()
            .unwrap()
            .remove("effective_date_source");
        assert!(serde_json::from_value::<SeedInterval>(missing).is_err());
        for (field, value, error) in [
            (
                "effective_date_source",
                json!(" "),
                "invalid effective_date_source",
            ),
            (
                "source",
                json!("bundled"),
                "invalid rate selector or source",
            ),
            (
                "source",
                json!("models_dev_v2"),
                "invalid rate selector or source",
            ),
            ("provider", json!("gateway"), "invalid provider or model"),
        ] {
            let mut invalid = seed();
            invalid[field] = value;
            let result = merge(&mut live_table(), typed(json!([invalid])), learned_at);
            assert!(result.unwrap_err().to_string().contains(error));
        }

        let mut at_observation = seed();
        at_observation["valid_from"] = json!(OBSERVED);
        at_observation["effective_date_source"] = seed()["effective_date_source"]
            .as_str()
            .unwrap()
            .replace("00:00:00Z", "00:01:00Z")
            .into();
        let result = merge(
            &mut live_table(),
            typed(json!([at_observation])),
            learned_at,
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("observation cutoff")
        );

        let mut table = live_table();
        merge(&mut table, typed(json!([seed()])), learned_at).unwrap();
        let mut different = seed();
        different["amount"] = json!(5);
        let result = merge(&mut table, typed(json!([different])), learned_at);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("conflicting interval")
        );

        let mut tier = seed();
        tier["selector"]["threshold"] = json!(272_000);
        let mut other = tier.clone();
        other["selector"]["threshold"] = json!(200_000);
        let result = merge(&mut live_table(), typed(json!([tier, other])), learned_at);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("overlapping context thresholds")
        );
    }

    #[test]
    fn backfill_dry_run_and_rejection_leave_cache_bytes_untouched() {
        let dir = std::env::temp_dir().join(format!(
            "semon-backfill-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let path = dir.join(CACHE_FILE);
        let input = dir.join("seed.json");
        let table = live_table();
        persist(&path, &table).unwrap();
        fs::write(&input, json!([seed()]).to_string()).unwrap();
        let previous = fs::read(&path).unwrap();
        let preview = backfill_at(&path, &input, true).unwrap();
        assert_eq!(preview.intervals_added, 1);
        assert_eq!(fs::read(&path).unwrap(), previous);

        let applied = backfill_at(&path, &input, false).unwrap();
        let saved = read_cache(&path).unwrap();
        assert_eq!(saved.fingerprint, applied.new_valuation_fingerprint);
        assert_ne!(saved.fingerprint, table.fingerprint);
        let bytes = fs::read(&path).unwrap();
        let repeated = backfill_at(&path, &input, false).unwrap();
        assert_eq!(repeated.intervals_added, 0);
        assert_eq!(fs::read(&path).unwrap(), bytes);

        let mut invalid = seed();
        invalid["effective_date_source"] = json!("");
        fs::write(&input, json!([invalid]).to_string()).unwrap();
        assert!(backfill_at(&path, &input, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }
}
