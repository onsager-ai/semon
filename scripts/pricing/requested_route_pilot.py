#!/usr/bin/env python3
"""Report verified list pricing and requested-route estimates over published ASI metadata."""

import argparse
from datetime import datetime, timezone
from functools import partial
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
from urllib.parse import unquote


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
TOKEN_COUNTERS = {
    "input": "input_tokens",
    "output": "output_tokens",
    "cache_read": "cache_read_tokens",
    "cache_write5m": "cache_write_5m_tokens",
    "cache_write1h": "cache_write_1h_tokens",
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


def observed_rates(series, execution_ms, prompt_tokens, *, fast=False):
    values = {}
    thresholds = set()
    standard_thresholds = set()
    for entry in series:
        selector = entry["selector"]
        if selector["fast"] and not fast:
            continue
        kind, threshold = selector["kind"], selector["threshold"]
        for interval in entry["intervals"]:
            end = interval["valid_to"]
            if not (interval["valid_from"] <= execution_ms and (end is None or execution_ms < end)):
                continue
            if (interval["source"] not in ("models_dev", "models_dev_v2")
                    or interval["learned_at"] > execution_ms):
                return None
            if selector["fast"] != fast:
                if threshold is not None:
                    standard_thresholds.add(threshold)
                continue
            rate = interval["amount"]
            if (kind, threshold) in values or not math.isfinite(rate) or rate < 0:
                return None
            values[kind, threshold] = rate
            if threshold is not None:
                thresholds.add(threshold)
    thresholds = thresholds or standard_thresholds
    if len(thresholds) > 1:
        return None
    threshold = next(iter(thresholds), None)
    chosen = threshold if threshold is not None and prompt_tokens > threshold else None
    rates = {kind: values.get((kind, chosen)) for kind in TOKEN_COUNTERS}
    rates["web_search"] = values.get(("web_search", None))
    return rates


def estimate_step(step, history):
    label = step["model_key"]
    if label.startswith("onsager/codex/"):
        provider, model = "openai", label.removeprefix("onsager/codex/")
    elif label.startswith("group/auto-claude-"):
        provider, model = "anthropic", label.removeprefix("group/auto-")
    else:
        return None
    if "/" in model or step["speed"] not in (None, "standard") or step["service_tier"] not in (
        None, "standard"
    ):
        return None
    cache_writes = step["cache_write_5m_tokens"] + step["cache_write_1h_tokens"]
    if cache_writes and (step["split_unknown"] or provider == "openai"):
        return None
    # The Codex step projection does not retain write TTLs. Only its measured
    # cache reads and output can be carried to Anthropic without a TTL split.
    if step["harness_key"] == "codex" and provider == "anthropic" and (
        step["input_tokens"] or cache_writes
    ):
        return None
    return value_step(step, history, provider, model, step["execution_ms"])


def value_step(step, history, provider, model, execution_ms, *, fast=False):
    series = history.get(provider, {}).get(model, [])
    rates = observed_rates(series, execution_ms, step["prompt_size_tokens"], fast=fast)
    if rates is None:
        return None
    terms = []
    for kind, counter in TOKEN_COUNTERS.items():
        if step[counter]:
            rate = rates[kind]
            if rate is None:
                return None
            terms.append(step[counter] * rate / 1_000_000)
    if step["web_search_requests"]:
        rate = rates["web_search"]
        if rate is None:
            return None
        terms.append(step["web_search_requests"] * rate / 1_000)
    return math.fsum(terms)


def fixed_response_candidate(step):
    if not step["model_key"].startswith("onsager/codex/gpt-6"):
        return None
    prefix = step["session_uid"] + "/s/"
    path = step["step_uid"]
    if not path.startswith(prefix):
        return None
    harness, *identity = path.removeprefix(prefix).split("/")
    if (harness, len(identity)) not in (("codex", 4), ("claude", 1)):
        return None
    try:
        return {**step, "identity": [unquote(part, errors="strict") for part in identity]}
    except UnicodeDecodeError:
        return None


def read_fixed_evidence(semon, cache, mapping, credential, snapshot, candidates):
    command = [
        semon, "analytics", "fixed-route-evidence",
        "--magpie-map", mapping, "--magpie-credential-file", credential,
    ]
    if cache is not None:
        command.extend(["--cache", cache])
    result = subprocess.run(
        command, capture_output=True, text=True, timeout=110,
        input=json.dumps({
            "snapshot": snapshot,
            "candidates": [fixed_response_candidate(step) for step in candidates],
        }),
    )
    if result.returncode:
        raise ValueError(result.stderr.strip() or "fixed-route evidence unavailable")
    return json.loads(result.stdout)


def summarize(response, rate_path, read_evidence=None):
    summary = None
    candidates = []
    for kind, payload in response["rows"]:
        if kind == "summary":
            summary = json.loads(payload)
        elif kind == "candidate":
            candidates.append(json.loads(payload))
    if summary is None:
        raise ValueError("ASI result did not include the cohort summary")
    feed = read_evidence(response["snapshot"], candidates) if read_evidence is not None else None
    matched = feed.pop("matched") if feed is not None else {}
    incremental = []
    fixed_verified = []
    rate_cache = None
    if candidates:
        rate_cache = read_history(rate_path)
        for ordinal, candidate in enumerate(candidates):
            if execution := matched.get(str(ordinal)):
                model = candidate["model_key"].removeprefix("onsager/codex/")
                amount = value_step(
                    candidate, rate_cache["history"], "openai", model, execution["execution_ms"],
                    fast=execution["tier"] == "priority",
                )
                if amount is not None:
                    fixed_verified.append((candidate["tokens"], amount))
                continue
            amount = estimate_step(candidate, rate_cache["history"])
            if amount is not None:
                incremental.append((candidate["tokens"], amount))
    total = summary["eligible_tokens"]
    scenario_tokens = sum(tokens for tokens, _ in incremental)
    fixed_tokens = sum(tokens for tokens, _ in fixed_verified)
    verified_tokens = summary["verified_tokens"] + fixed_tokens
    union_tokens = verified_tokens + scenario_tokens
    return {
        "asi_snapshot": response["snapshot"],
        **summary,
        "verified_native_tokens": summary["verified_tokens"],
        "verified_fixed_gateway_steps": len(fixed_verified),
        "verified_fixed_gateway_tokens": fixed_tokens,
        "verified_fixed_gateway_list_usd": (
            math.fsum(amount for _, amount in fixed_verified) if fixed_verified else None
        ),
        "verified_tokens": verified_tokens,
        "verified_token_coverage_pct": 100 * verified_tokens / total if total else None,
        "requested_route_standard_list_scenario_usd": (
            math.fsum(amount for _, amount in incremental) if incremental else None
        ),
        "requested_route_scenario_candidate_steps": len(candidates) - len(matched),
        "incremental_scenario_steps": len(incremental),
        "incremental_scenario_tokens": scenario_tokens,
        "verified_or_scenario_tokens": union_tokens,
        "verified_or_scenario_token_coverage_pct": 100 * union_tokens / total if total else None,
        "scenario_rate_history_fingerprint": rate_cache["fingerprint"] if rate_cache else None,
        "fixed_gateway_feed": feed,
        "billing_mode": "unknown_at_step_grain",
        "reported_usd": None,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--semon", default="semon", help="ASI-query-capable executable")
    parser.add_argument("--cache", help="origin-local ASI cache passed to semon query sql")
    parser.add_argument("--rates", type=Path, default=RATE_CACHE, help="local models.dev rate history")
    parser.add_argument("--magpie-map", type=Path, help="reviewed Magpie deployment map")
    parser.add_argument("--magpie-credential-file", type=Path, help="owner-only Magpie read header file")
    parser.add_argument("--since", type=utc_timestamp, default=CUTOVER, help="inclusive UTC start")
    parser.add_argument("--until", type=utc_timestamp, help="exclusive UTC end; default is now")
    args = parser.parse_args()
    if (args.magpie_map is None) != (args.magpie_credential_file is None):
        parser.error("provide both --magpie-map and --magpie-credential-file for fixed-route verification")
    now = datetime.now(timezone.utc)
    until = args.until if args.until is not None else now
    if not CUTOVER <= args.since < until <= now:
        parser.error("use a nonempty window starting at or after 2026-12-01 01:25:00 UTC and ending by now")
    try:
        response = read_query(args.semon, args.cache, args.since, until)
        read_evidence = None
        if args.magpie_map is not None:
            read_evidence = partial(
                read_fixed_evidence, args.semon, args.cache, args.magpie_map, args.magpie_credential_file,
            )
        report = summarize(response, args.rates, read_evidence)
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
