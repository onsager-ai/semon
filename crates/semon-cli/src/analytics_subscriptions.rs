//! Allowlisted subscription metadata from the published Spend report and
//! existing gateway cache. Account and usage rows never enter the projection.
use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::{
    analytics_magpie::{Billing, Overlay, number},
    analytics_snapshots::millis,
    analytics_spend_window::timestamp,
};

const ANTIGRAVITY_ID: &str = "8b19e193-bf52-44b6-a39d-96dbec4303dc";
const ANTIGRAVITY_PLAN_ID: &str = "google_ai_ultra";
const ANTIGRAVITY_STALE_MS: i64 = 3_600_000;

pub(crate) fn project(
    now: i64,
    as_of: &Value,
    snapshot_stale: bool,
    antigravity: &Value,
    headline: &Value,
    today: &Value,
    overlay: Option<(&Billing, Overlay)>,
) -> Result<Value, &'static str> {
    let (quotas, quota_reason) =
        antigravity_quotas(now, antigravity).ok_or("invalid_antigravity_quota_evidence")?;
    let overlay_status = overlay.map_or(Overlay::Absent("no_cached_overlay"), |(_, status)| status);
    let (overlay_at, overlay_reason) = overlay_status.fields();
    let gateway_quotas = bounded_rows(
        overlay.into_iter().flat_map(|(billing, _)| &billing.quota),
        4,
        gateway_quota,
    )
    .ok_or("invalid_magpie_quota_evidence")?;
    let plans = headline["subscription_plans"]
        .as_array()
        .and_then(|rows| bounded_rows(rows, 4, plan_price))
        .ok_or("invalid_subscription_plan_evidence")?;
    let list_equivalent = headline["subscription_list_equivalent"]
        .as_array()
        .and_then(|rows| bounded_rows(rows, 4, list_equivalent))
        .ok_or("invalid_subscription_list_price_evidence")?;

    Ok(json!({
        "schema": "semon-analytics-subscriptions/v1",
        "evaluated_at": timestamp(now),
        "spend_snapshot": { "as_of": as_of, "stale": snapshot_stale },
        "subscriptions": [{
            "subscription_id": ANTIGRAVITY_ID,
            "provider": "google",
            "plan_id": ANTIGRAVITY_PLAN_ID,
            "plan_label": "Google AI Ultra",
            "lane_slugs": [],
            "lane_assignment": "unassigned",
            "lane_unknown_reason": "no_verified_subscription_lane_mapping",
            "quota_unknown_reason": quota_reason,
            "quotas": quotas,
        }],
        "gateway_overlay": {
            "fetched_at": overlay_at,
            "stale": overlay_status.stale_at(now),
            "unknown_reason": overlay_reason,
            "unassigned_quotas": gateway_quotas,
        },
        "billing": {
            "window": {
                "start": utc(&today["window"]["start"]),
                "end": utc(&today["window"]["end"]),
            },
            "exact_billed_usd": null,
            "exact_billed_unknown_reason": "no_verified_billing_total",
            "verified_metered_usd": number(&today["verified_usd"]),
            "subscription_list_equivalent": list_equivalent,
            "recorded_plan_prices": plans,
        },
    }))
}

// Only emit one row per canonical key and reject the entire feed if it
// exceeds its producer's cardinality or contains a malformed row.
fn bounded_rows<'a>(
    rows: impl IntoIterator<Item = &'a Value>,
    max: usize,
    mut project: impl FnMut(&Value) -> Option<(&'static str, Value)>,
) -> Option<Vec<Value>> {
    let mut seen = HashSet::new();
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            if index >= max {
                return None;
            }
            let (key, projected) = project(row)?;
            seen.insert(key).then_some(projected)
        })
        .collect()
}

fn utc(value: &Value) -> Option<String> {
    let time = DateTime::parse_from_rfc3339(value.as_str()?).ok()?.to_utc();
    Some(time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

fn antigravity_quotas(now: i64, quota: &Value) -> Option<(Vec<Value>, Option<&'static str>)> {
    let groups = quota["groups"].as_array()?;
    match quota["source"].as_str()? {
        "unavailable" if groups.is_empty() => {
            return Some((Vec::new(), Some("no_published_provider_reading")));
        }
        "cache" => {}
        _ => return None,
    }
    let observed_at = utc(&quota["fetched_at_utc"])?;
    let observed_ms = millis(&observed_at)?;
    let stale = quota["stale"].as_bool()? || now.saturating_sub(observed_ms) > ANTIGRAVITY_STALE_MS;
    let groups = groups
        .iter()
        .map(|group| group["buckets"].as_array())
        .collect::<Option<Vec<_>>>()?;
    let mut buckets = Vec::new();
    let mut seen = HashSet::new();
    for bucket in groups.into_iter().flatten() {
        let id = bucket["id"].as_str().filter(|id| !id.is_empty())?;
        let window = bucket["window"]
            .as_str()
            .filter(|window| !window.is_empty())?;
        let fraction = number(&bucket["remaining_fraction"]).filter(|n| *n <= 1.0)?;
        let (label, expected_window) = match id {
            "gemini-5h" => ("Gemini", "5h"),
            "gemini-weekly" => ("Gemini", "weekly"),
            "3p-weekly" => ("Claude and GPT models", "weekly"),
            _ => continue,
        };
        if window != expected_window || buckets.len() >= 3 || !seen.insert(id) {
            return None;
        }
        let remaining = (fraction * 1000.0).round() / 10.0;
        let used = ((1.0 - fraction) * 1000.0).round() / 10.0;
        let reset = utc(&bucket["reset_time"]).filter(|s| millis(s).is_some_and(|ms| ms > 0));
        let reason = match reset.as_deref().and_then(millis) {
            None if bucket["reset_time"].is_null() => Some("quota_reset_missing"),
            None => Some("quota_reset_invalid"),
            Some(ms) if ms <= now => Some("quota_reset_elapsed"),
            Some(_) if observed_ms > now => Some("observation_in_future"),
            Some(_) if stale => Some("provider_reading_stale"),
            Some(_) => None,
        };
        let current = reason.is_none();
        buckets.push(json!({
            "bucket_id": id, "label": label, "unit": "percent", "window": expected_window,
            "used": current.then_some(used), "remaining": current.then_some(remaining),
            "limit": 100.0, "reset_at": reset,
            "observation": {
                "source": "antigravity_quota_cache", "observed_at": observed_at, "stale": stale,
                "used": used, "remaining": remaining, "limit": 100.0,
            },
            "current_unknown_reason": reason,
            "observed_burn_per_hour": null, "burn_lookback_seconds": null,
            "time_to_exhaustion_seconds": null, "burn_unknown_reason": "no_comparable_reading_pair",
        }));
    }
    let reason = buckets.is_empty().then_some("no_recognized_quota_bucket");
    Some((buckets, reason))
}

fn gateway_quota(row: &Value) -> Option<(&'static str, Value)> {
    let (provider, label) = match row["provider"].as_str()? {
        "copilot" => ("copilot", "Copilot"),
        "kiro" => ("kiro", "Kiro"),
        "codex" => ("codex", "Codex"),
        "grok" => ("grok", "Grok"),
        _ => return None,
    };
    let credits = number(&row["credits_used"]).zip(number(&row["credits_limit"]));
    let (unit, used, remaining, limit) = if let Some((used, limit)) = credits {
        ("credits", Some(used), None, Some(limit))
    } else {
        let percent = |key| number(&row[key]).filter(|n| *n <= 100.0);
        (
            "percent",
            percent("used_pct"),
            percent("remaining_pct"),
            Some(100.0),
        )
    };
    if used.is_none() && remaining.is_none() {
        return None;
    }
    Some((
        provider,
        json!({
            "provider": provider, "label": label,
            "bucket_id": null,
            "subscription_id": null, "lane_slugs": [], "lane_assignment": "unassigned",
            "assignment_unknown_reason": "no_verified_subscription_identity_or_lane",
            "unit": unit, "window": null, "window_unknown_reason": "window_not_in_sanitized_overlay",
            "used": null, "remaining": null, "limit": (unit == "percent").then_some(100.0),
            "reset_at": utc(&row["reset_at_utc"]),
            "observation": { "source": "magpie_quota_cache", "observed_at": null, "stale": null, "used": used, "remaining": remaining, "limit": limit },
            "current_unknown_reason": "provider_observation_time_unavailable",
            "observed_burn_per_hour": null, "burn_lookback_seconds": null,
            "time_to_exhaustion_seconds": null, "burn_unknown_reason": "no_comparable_reading_pair",
        }),
    ))
}

fn list_equivalent(row: &Value) -> Option<(&'static str, Value)> {
    let (provider, route) = match row["route"].as_str()? {
        "antigravity" => ("google", "antigravity"),
        "codex" => ("codex", "codex"),
        "copilot" => ("copilot", "copilot"),
        "kiro" => ("kiro", "kiro"),
        _ => return None,
    };
    let (kind, point, range) = match row["kind"].as_str()? {
        "point" => ("point", optional_amount(&row["today_usd"])?, None),
        "range" => {
            let low = optional_amount(&row["today_usd_min"])?;
            let high = optional_amount(&row["today_usd_max"])?;
            let range = match (low, high) {
                (Some(low), Some(high)) if low <= high => Some((low, high)),
                (None, None) => None,
                _ => return None,
            };
            ("range", None, range)
        }
        _ => return None,
    };
    Some((
        route,
        json!({
            "provider": provider, "route": route, "kind": kind, "today_usd": point,
            "today_usd_range": range, "unknown_reason":
                (point.is_none() && range.is_none()).then_some("list_price_evidence_unavailable"),
        }),
    ))
}

fn optional_amount(value: &Value) -> Option<Option<f64>> {
    if value.is_null() {
        Some(None)
    } else {
        number(value).map(Some)
    }
}

fn plan_price(row: &Value) -> Option<(&'static str, Value)> {
    let (provider, label, plan_id) = match row["provider"].as_str()? {
        ANTIGRAVITY_PLAN_ID => ("google", "Google AI Ultra", Some(ANTIGRAVITY_PLAN_ID)),
        "codex" => ("codex", "Codex", None),
        "copilot" => ("copilot", "Copilot", None),
        "kiro" => ("kiro", "Kiro", None),
        _ => return None,
    };
    let monthly = optional_amount(&row["monthly_usd"])?;
    let daily = optional_amount(&row["daily_amortized_usd"])?;
    Some((
        provider,
        json!({
            "provider": provider,
            "plan_id": plan_id,
            "label": label,
            "monthly_usd": monthly,
            "daily_amortized_usd": daily,
            "unknown_reason": monthly.is_none().then_some("price_not_recorded"),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_only_supported_subscription_evidence() {
        let spend: Value = serde_json::from_str(include_str!(
            "../../../docs/reference/fixtures/spend-v2/today-utc.json"
        ))
        .unwrap();
        let payload = &spend["payload"];
        let mut quota = payload["antigravity_quota"].clone();
        quota["source"] = json!("cache");
        quota["fetched_at_utc"] = json!("2026-12-03T01:30:00Z");
        quota["groups"] = json!([
            {
                "name": "fixture-private-label",
                "buckets": [
                    {"id":"gemini-5h", "window":"5h", "remaining_fraction":0.75,
                     "reset_time":"2026-12-03T06:00:00Z", "private_id":"fixture-native-id"},
                ],
            },
            {"buckets": [{"id":"fixture-other-model", "window":"daily", "remaining_fraction":0.4}]},
            {"buckets": [{"id":"fixture-other-region", "window":"monthly", "remaining_fraction":0.5}]},
            {"buckets": [{"id":"fixture-other-plan", "window":"hourly", "remaining_fraction":0.6}]},
        ]);
        let mut headline = payload["billing_headline"].clone();
        headline["metered_cash"]["today_usd"] = json!(99999.0);
        let billing = Billing {
            quota: vec![json!({
                "provider": "kiro", "label": "fixture-account-alias", "credits_used": 5.0,
                "credits_limit": 25.0, "reset_at_utc": "2026-12-04T00:00:00Z",
            })],
            ..Billing::default()
        };
        let overlay = Overlay::Applied(
            DateTime::parse_from_rfc3339("2026-12-03T02:28:00Z")
                .unwrap()
                .to_utc(),
        );
        let projection = |now, quota: &Value| {
            project(
                millis(now).unwrap(),
                &payload["as_of"],
                true,
                quota,
                &headline,
                &payload["totals"]["today"],
                Some((&billing, overlay)),
            )
            .unwrap()
        };
        let response = projection("2026-12-03T02:30:01Z", &quota);
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/reference/fixtures/subscriptions-v1/today-utc.json"
        ))
        .unwrap();
        assert_eq!(response, fixture);
        let schema: Value = serde_json::from_str(include_str!(
            "../../../docs/reference/schemas/analytics-subscriptions-v1.schema.json"
        ))
        .unwrap();
        assert!(crate::test_json_schema::matches_schema(
            &response, &schema, &schema
        ));

        let fresh = projection("2026-12-03T02:30:00Z", &quota);
        let fresh = &fresh["subscriptions"][0]["quotas"][0];
        assert_eq!(fresh["observation"]["stale"], false);
        assert_eq!(fresh["used"], 25.0);
        assert_eq!(fresh["remaining"], 75.0);
        assert!(fresh["current_unknown_reason"].is_null());
        assert!(fresh["time_to_exhaustion_seconds"].is_null());

        quota["groups"][0]["buckets"][0]["reset_time"] = json!("2026-12-03T02:30:00Z");
        let after_reset = projection("2026-12-03T02:30:00Z", &quota);
        let after_reset = &after_reset["subscriptions"][0]["quotas"][0];
        assert!(after_reset["remaining"].is_null());
        assert_eq!(after_reset["current_unknown_reason"], "quota_reset_elapsed");

        quota["stale"] = json!(true);
        let published_stale = projection("2026-12-03T02:30:00Z", &quota);
        let reading = &published_stale["subscriptions"][0]["quotas"][0];
        assert_eq!(reading["observation"]["stale"], true);
        assert_eq!(reading["current_unknown_reason"], "quota_reset_elapsed");
        quota["groups"][0]["buckets"][0]["reset_time"] = json!("2026-12-03T06:00:00Z");
        let published_stale = projection("2026-12-03T02:00:00Z", &quota);
        assert_eq!(
            published_stale["subscriptions"][0]["quotas"][0]["current_unknown_reason"],
            "provider_reading_stale"
        );
        let unavailable = projection("2026-12-03T02:00:00Z", &payload["antigravity_quota"]);
        assert_eq!(unavailable["subscriptions"][0]["quotas"], json!([]));
        assert_eq!(
            unavailable["subscriptions"][0]["quota_unknown_reason"],
            "no_published_provider_reading"
        );
    }

    #[test]
    fn missing_or_invalid_resets_preserve_measurements_at_any_age() {
        let mut quota = json!({
            "source": "cache", "fetched_at_utc": "2026-12-03T01:30:00Z", "stale": false,
            "groups": [{"buckets": [{
                "id": "gemini-5h", "window": "5h", "remaining_fraction": 0.75
            }]}]
        });
        for (reset, reason) in [
            (None, "quota_reset_missing"),
            (Some(Value::Null), "quota_reset_missing"),
            (Some(json!("invalid")), "quota_reset_invalid"),
            (Some(json!("1970-01-01T00:00:00Z")), "quota_reset_invalid"),
        ] {
            if let Some(reset) = reset {
                quota["groups"][0]["buckets"][0]["reset_time"] = reset;
            }
            for now in ["2026-12-03T02:00:00Z", "2026-12-03T03:00:00Z"] {
                let (rows, _) = antigravity_quotas(millis(now).unwrap(), &quota).unwrap();
                let row = &rows[0];
                assert_eq!(row["current_unknown_reason"], reason);
                assert!(row["used"].is_null());
                assert!(row["remaining"].is_null());
                assert!(row["reset_at"].is_null());
                assert_eq!(row["observation"]["used"], 25.0);
                assert_eq!(row["observation"]["remaining"], 75.0);
            }
        }
    }

    #[test]
    fn rejects_malformed_duplicate_and_over_limit_quota_evidence() {
        let now = millis("2026-12-03T02:00:00Z").unwrap();
        let mut quota = json!({
            "source": "cache", "fetched_at_utc": "2026-12-03T01:30:00Z", "stale": false,
            "groups": [
                {"buckets": [
                    {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.75},
                    {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.4}
                ]},
                {"buckets": [{"id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.5}]}
            ]
        });
        assert_eq!(antigravity_quotas(now, &quota).unwrap().0.len(), 3);
        let mut malformed = quota.clone();
        malformed["groups"][1]["buckets"][0] =
            json!({"id": "fixture-other-model", "window": "daily", "remaining_fraction": 1.5});
        assert!(antigravity_quotas(now, &malformed).is_none());
        let first = quota["groups"][0]["buckets"][0].clone();
        quota["groups"][1]["buckets"][0]["window"] = json!("5h");
        assert!(antigravity_quotas(now, &quota).is_none());
        quota["groups"][1]["buckets"][0] = first.clone();
        assert!(antigravity_quotas(now, &quota).is_none());
        quota["groups"][1]["buckets"] = json!([
            {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.5},
            first,
        ]);
        assert!(antigravity_quotas(now, &quota).is_none());
    }
}
