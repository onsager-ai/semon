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
            date.offset().local_minus_utc() != 0
                || date.timestamp_subsec_nanos() != 0
                || date.timestamp_millis() != self.valid_from
        }) {
            return Err(invalid(format!(
                "{}: invalid effective_date_source",
                context()
            )));
        }
        Ok(())
    }
}

/// Summary of a proposed or applied history import.
#[derive(Debug, Serialize)]
pub struct BackfillStats {
    intervals_added: usize,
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
    if !dry_run && stats.intervals_added > 0 {
        persist(path, &table)?;
    } else if dry_run && stats.intervals_added > 0 {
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
                    Ok(n) if matches_seed(&intervals[n], entry, end) => continue,
                    Ok(_) => {
                        return Err(invalid(format!(
                            "provider {provider} model {model}: conflicting interval for {selector:?}"
                        )));
                    }
                    Err(n) => intervals.insert(
                        n,
                        Interval {
                            valid_from: entry.valid_from,
                            valid_to: Some(end),
                            learned_at,
                            effective_date_source: Some(entry.effective_date_source.clone()),
                            amount: entry.amount,
                            source: entry.source.clone(),
                        },
                    ),
                }
                stats.intervals_added += 1;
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

fn matches_seed(interval: &Interval, seed: &SeedInterval, end: i64) -> bool {
    interval.valid_from < interval.learned_at
        && interval.valid_to == Some(end)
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
