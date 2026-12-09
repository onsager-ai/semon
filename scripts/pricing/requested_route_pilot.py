#!/usr/bin/env python3
"""Evaluate a standard-list requested-model scenario over published ASI metadata."""

import argparse
from collections import Counter
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess


CUTOVER = datetime(2026, 12, 1, 1, 25, tzinfo=timezone.utc)
QUERY = Path(__file__).with_name("requested-route-pilot.sql")
RATE_CACHE = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state") / (
    "semon/models-dev-rate-history.json"
)
RATE_CACHE_LIMIT = 8 * 1024 * 1024
# Keep the sealed payload in sync with pricing::runtime::EffectiveTable::seal.
RATE_LOOKUP_RULES = 6
RATE_CACHE_HEADER = re.compile(
    r'\{"version":2,"fetched_at":[0-9]+,"fingerprint":"([0-9a-f]{64})","history":'
)
V2_FETCH_METADATA = re.compile(r',"v2_fetched_at":[0-9]+(?=\})')
PLAIN_CODEX_MODEL = re.compile(r"gpt-6(?:\.[0-9]+)?-(?:sol|astra|luna)")
PLAIN_CODEX_ESTIMATE_LABEL = "estimate: requested-model list rate, served model unverified"
TOKEN_COUNTERS = {
    "input": "input_tokens",
    "output": "output_tokens",
    "cache_read": "cache_read_tokens",
    "cache_write5m": "cache_write_5m_tokens",
    "cache_write1h": "cache_write_1h_tokens",
}
UNSUPPORTED_CAUSES = {
    "cache_unknown",
    "codex_cache_write_counter_unavailable",
    "incompatible_cache_write_ttl",
    "unknown_cache_write_ttl",
    "unsupported_route_namespace",
    "unsupported_speed_or_service_tier",
    "observed_tier_missing_required_rate",
    "missing_fast_cache_write_rate",
}


def utc_timestamp(value):
    timestamp = datetime.fromisoformat(value)
    if timestamp.utcoffset() is None:
        raise argparse.ArgumentTypeError("use an ISO 8601 timestamp with a timezone")
    return timestamp.astimezone(timezone.utc)


def read_query(semon, cache, since, until):
    command = [
        semon, "query", "sql", QUERY.read_text(),
        "--timeout-ms", "2000", "--limit", "10000",
        "--params", json.dumps([since.isoformat(), until.isoformat()]),
    ]
    if cache is not None:
        command.extend(["--cache", cache])
    result = subprocess.run(command, capture_output=True, text=True, timeout=5)
    response = json.loads(result.stdout)
    if result.returncode or "error" in response:
        raise ValueError(response.get("error", "ASI query failed"))
    if response["truncated"]:
        raise ValueError("ASI query truncated the cohort; report a shorter time window")
    return response


def read_history(path):
    with path.open("rb") as handle:
        raw = handle.read(RATE_CACHE_LIMIT + 1)
    if len(raw) > RATE_CACHE_LIMIT:
        raise ValueError("local models.dev rate history exceeds the pilot read limit")
    document = raw.decode("utf-8")
    header = RATE_CACHE_HEADER.match(document)
    if header is None:
        raise ValueError("expected the compact Semon v2 rate history")
    decoder = json.JSONDecoder()
    history, history_end = decoder.raw_decode(document, header.end())
    separator = ',"providers":'
    if not document.startswith(separator, history_end):
        raise ValueError("expected providers in the Semon rate history")
    providers_start = history_end + len(separator)
    _, providers_end = decoder.raw_decode(document, providers_start)
    if document[providers_end:] != "}":
        raise ValueError("unexpected fields after providers in the Semon rate history")

    # Preserve serde's original field order and numeric spelling when rebuilding
    # the sealed tuple. The last v2 fetch timestamp is outside the fingerprint.
    providers = V2_FETCH_METADATA.sub("", document[providers_start:providers_end])
    sealed = f"[{RATE_LOOKUP_RULES},{providers},{document[header.end():history_end]}]"
    fingerprint = hashlib.sha256(sealed.encode("utf-8")).hexdigest()
    if fingerprint != header[1]:
        raise ValueError("local models.dev rate history fingerprint mismatch")
    return {"history": history, "fingerprint": fingerprint}


def list_value(step, series, *, scenario):
    """Select one observed rate per used category and value a whole step."""
    speed = step["speed"]
    if speed not in (None, "standard", "fast") or step["service_tier"] not in (None, "standard"):
        return "unsupported_speed_or_service_tier", None

    execution_ms = step["execution_ms"]
    values = {}
    thresholds = {False: set(), True: set()}
    for entry in series:
        selector = entry["selector"]
        fast = selector["fast"]
        kind, threshold = selector["kind"], selector["threshold"]
        for interval in entry["intervals"]:
            end = interval["valid_to"]
            if not (interval["valid_from"] <= execution_ms and interval["learned_at"] <= execution_ms
                    and (end is None or execution_ms < end)):
                continue
            key = fast, threshold, kind
            rate = interval["amount"]
            if (interval["source"] not in ("models_dev", "models_dev_v2") or key in values
                    or not math.isfinite(rate) or rate < 0):
                return "invalid_observed_rate", None
            values[key] = rate
            if threshold is not None:
                thresholds[fast].add(threshold)
    if not scenario and speed is None and any(fast for fast, _, _ in values):
        return "missing_speed_evidence", None

    fast = speed == "fast"
    possible_thresholds = thresholds[fast] or thresholds[False]
    if len(possible_thresholds) > 1:
        return "invalid_observed_rate", None
    boundary = next(iter(possible_thresholds), None)
    tier = boundary if boundary is not None and step["prompt_size_tokens"] > boundary else None
    if not scenario and fast and any(
        step[TOKEN_COUNTERS[kind]] and (fast, tier, kind) not in values
        for kind in ("cache_write5m", "cache_write1h")
    ):
        return "missing_fast_cache_write_rate", None
    terms = []
    for kind, counter in TOKEN_COUNTERS.items():
        if step[counter]:
            rate = values.get((fast, tier, kind))
            if rate is None:
                if tier is not None or (fast and thresholds[True]):
                    return "observed_tier_missing_required_rate", None
                return "missing_observed_rate", None
            terms.append(step[counter] * rate / 1_000_000)
    if step["web_search_requests"]:
        rate = values.get((False, None, "web_search"))
        if rate is None:
            return "missing_observed_rate", None
        terms.append(step["web_search_requests"] * rate / 1_000)
    if scenario and fast:
        return "speed_outside_standard_scenario", None
    return None, math.fsum(terms)


def classify_step(step, history):
    if step.get("cache_unknown", False):
        return "cache_unknown", None
    label = step["model_key"]
    codex = step["harness_key"] == "codex"
    plain_codex = codex and PLAIN_CODEX_MODEL.fullmatch(label) is not None
    auto_route = label.startswith("group/auto-claude-")
    if label.startswith("onsager/codex/"):
        provider, model = "openai", label.removeprefix("onsager/codex/")
        scenario = True
    elif step["harness_key"] == "claude" and label == "codex/gpt-6.2-sol":
        provider, model = "openai", label.removeprefix("codex/")
        scenario = True
    elif auto_route:
        provider, model = "anthropic", label.removeprefix("group/auto-")
        scenario = True
    elif plain_codex:
        provider, model = "openai", label
        scenario = True
    elif step["harness_key"] == "claude" and label.startswith("claude-") and "/" not in label:
        provider, model = "anthropic", label
        scenario = False
    elif step["harness_key"] == "claude" and label.startswith("codex/"):
        return "unsupported_route_namespace", None
    elif codex and "/" not in label:
        return "missing_response_model_evidence", None
    else:
        return "model_or_route_outside_pilot", None

    series = history.get(provider, {}).get(model)
    if not model or "/" in model or not series:
        return "missing_exact_catalog_model", None
    # Codex's published step has no independent cache-write counter. A zero in
    # the two Anthropic TTL columns does not establish zero native writes.
    # The normalized rate history does not preserve OpenAI's write TTL prices,
    # so an absent write selector does not establish that a model charges none.
    # The plain-label scenario separately values only measured categories.
    if codex and not plain_codex:
        return "codex_cache_write_counter_unavailable", None
    cache_writes = step["cache_write_5m_tokens"] + step["cache_write_1h_tokens"]
    if cache_writes and provider == "openai":
        return "incompatible_cache_write_ttl", None
    if cache_writes and step["split_unknown"]:
        return "unknown_cache_write_ttl", None
    reason, amount = list_value(step, series, scenario=scenario)
    if auto_route and reason in ("observed_tier_missing_required_rate", "missing_observed_rate"):
        return "missing_auto_route_scenario_rate", None
    if plain_codex and reason == "observed_tier_missing_required_rate":
        return "missing_observed_rate", None
    if reason:
        return reason, None
    if scenario:
        return ("plain_codex_estimate" if plain_codex else "scenario"), amount
    recorded = step["usd_est"]
    if recorded is None or re.fullmatch(r"[0-9a-f]{64}", step["price_version"]) is None:
        return "missing_recorded_native_estimate", None
    if not math.isclose(recorded, amount, rel_tol=1e-12, abs_tol=1e-12):
        return "recorded_native_estimate_mismatch", None
    return "verified", recorded


def summarize(response, rate_path):
    rows = response["rows"]
    rate_cache = read_history(rate_path) if rows else None
    amounts = {"verified": [], "scenario": [], "plain_codex_estimate": []}
    tokens = Counter()
    counts = Counter()
    for (payload,) in rows:
        step = json.loads(payload)
        category, amount = classify_step(step, rate_cache["history"])
        tokens[category] += step["tokens"]
        counts[category] += 1
        if amount is not None:
            amounts[category].append(amount)

    total = sum(tokens.values())
    unsupported = sum(tokens[cause] for cause in UNSUPPORTED_CAUSES)
    supported = total - unsupported
    verified = tokens["verified"]
    union = verified + tokens["scenario"] + tokens["plain_codex_estimate"]
    residual = {
        cause: {"tokens": tokens[cause], "steps": counts[cause], "supported": cause not in UNSUPPORTED_CAUSES}
        for cause in sorted(counts) if cause not in amounts
    }
    return {
        "asi_snapshot": response["snapshot"],
        "eligible_steps": len(rows),
        "eligible_tokens": total,
        "supported_tokens": supported,
        "unsupported_tokens": unsupported,
        "unsupported_token_share_pct": 100 * unsupported / total if total else None,
        "supported_unpriced_tokens": supported - union,
        "verified_tokens": verified,
        "verified_native_list_usd": math.fsum(amounts["verified"]) if amounts["verified"] else None,
        "verified_token_coverage_pct": 100 * verified / supported if supported else None,
        "raw_verified_token_coverage_pct": 100 * verified / total if total else None,
        "requested_route_standard_list_scenario_usd": math.fsum(amounts["scenario"]) if amounts["scenario"] else None,
        "incremental_scenario_steps": counts["scenario"],
        "incremental_scenario_tokens": tokens["scenario"],
        "plain_codex_estimate_label": PLAIN_CODEX_ESTIMATE_LABEL,
        "plain_codex_estimate_usd": (math.fsum(amounts["plain_codex_estimate"])
                                     if amounts["plain_codex_estimate"] else None),
        "plain_codex_estimate_steps": counts["plain_codex_estimate"],
        "plain_codex_estimate_tokens": tokens["plain_codex_estimate"],
        "verified_or_scenario_tokens": union,
        "verified_or_scenario_token_coverage_pct": 100 * union / supported if supported else None,
        "verified_or_scenario_95_pct_gate_met": union * 100 >= supported * 95 if supported else None,
        "raw_verified_or_scenario_token_coverage_pct": 100 * union / total if total else None,
        "unvalued_tokens_by_cause": residual,
        "rate_history_fingerprint": rate_cache["fingerprint"] if rate_cache else None,
        "billing_mode": "unknown_at_step_grain",
        "reported_usd": None,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--semon", default="semon", help="ASI-query-capable executable")
    parser.add_argument("--cache", help="origin-local ASI cache passed to semon query sql")
    parser.add_argument("--rates", type=Path, default=RATE_CACHE, help="local models.dev rate history")
    parser.add_argument("--since", type=utc_timestamp, default=CUTOVER, help="inclusive UTC start")
    parser.add_argument("--until", type=utc_timestamp, help="exclusive UTC end; default is now")
    args = parser.parse_args()
    now = datetime.now(timezone.utc)
    until = args.until if args.until is not None else now
    if not CUTOVER <= args.since < until <= now:
        parser.error("use a nonempty window starting at or after 2026-12-01 01:25:00 UTC and ending by now")
    try:
        response = read_query(args.semon, args.cache, args.since, until)
        report = summarize(response, args.rates)
    except (KeyError, OSError, TypeError, ValueError, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"Requested-route pilot unavailable: {error}\n")
    print(json.dumps({
        "cohort": "exclusive measured Codex and Claude Code steps in the local ASI snapshot",
        "scenario": "requested model at observed standard-list rates",
        "since_utc": args.since.isoformat(),
        "until_utc": until.isoformat(),
        **report,
    }, indent=2))


if __name__ == "__main__":
    main()
