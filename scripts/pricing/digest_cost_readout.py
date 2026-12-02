#!/usr/bin/env python3
"""Read a compact, privacy-safe ASI token and cost digest."""

import argparse
from collections import defaultdict
from datetime import date, datetime, timedelta, timezone
import json
import subprocess


SQL = r"""
WITH period_steps AS (
 SELECT f.date_key, f.repo_key, s.harness_key, f.model_key, f.cache_unknown,
        f.usd_est IS NOT NULL is_priced,
        f.model_key = 'claude-haiku-5-5' AND f.prompt_size_tokens > 100000
          AND NOT f.cache_unknown AND f.usd_est IS NULL AS haiku_long_context,
        f.input_tokens, f.output_tokens, f.cache_read_tokens,
        f.cache_write_5m_tokens + f.cache_write_1h_tokens AS cache_write_tokens,
        f.usd_est
 FROM fact_step f JOIN dim_session s USING (session_uid)
 WHERE f.usage_owner = 'exclusive' AND s.harness_key IN ('claude', 'codex')
   AND f.date_key BETWEEN CAST(? AS INTEGER) AND CAST(? AS INTEGER)
), step_groups AS (
 SELECT date_key, repo_key, harness_key, model_key, cache_unknown, is_priced, haiku_long_context,
        sum(input_tokens) input_tokens, sum(output_tokens) output_tokens,
        sum(cache_read_tokens) cache_read_tokens, sum(cache_write_tokens) cache_write_tokens,
        sum(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens) total_tokens,
        sum(usd_est) usd_est
 FROM period_steps GROUP BY ALL
), anti_turns AS (
 SELECT CAST(strftime(t.started_at, '%Y%m%d') AS INTEGER) AS date_key,
        s.repo_key, coalesce(t.executed_model, t.selected_model, 'unknown') AS model_key,
        greatest(0, coalesce(t.input_tokens, 0) - coalesce(t.cached_input_tokens, 0)
                    - coalesce(t.cache_creation_tokens, 0)) AS input_tokens,
        coalesce(t.output_tokens, 0) AS output_tokens,
        coalesce(t.cached_input_tokens, 0) AS cache_read_tokens,
        coalesce(t.cache_creation_tokens, 0) AS cache_write_tokens
 FROM fact_turn t JOIN dim_session s USING (session_uid)
 WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
   AND t.started_at >= CAST(? AS TIMESTAMPTZ) AND t.started_at < CAST(? AS TIMESTAMPTZ)
), anti_groups AS (
 SELECT date_key, repo_key, model_key,
        sum(input_tokens) input_tokens, sum(output_tokens) output_tokens,
        sum(cache_read_tokens) cache_read_tokens, sum(cache_write_tokens) cache_write_tokens,
        sum(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens) total_tokens
 FROM anti_turns GROUP BY ALL
)
SELECT 'step' kind, CAST(to_json(g) AS VARCHAR) payload FROM step_groups g
UNION ALL
SELECT 'antigravity' kind, CAST(to_json(a) AS VARCHAR) payload FROM anti_groups a
"""

META_SQL = r"""
WITH today_steps AS (
 SELECT f.repo_key, f.input_tokens + f.output_tokens + f.cache_read_tokens
        + f.cache_write_5m_tokens + f.cache_write_1h_tokens AS tokens
 FROM fact_step f
 WHERE f.usage_owner = 'exclusive' AND f.date_key = CAST(? AS INTEGER)
)
SELECT CAST((SELECT max(ts) FROM fact_step WHERE usage_owner = 'exclusive') AS VARCHAR)
         AS fact_step_max_ts_utc,
       CAST((SELECT max(t.started_at) FROM fact_turn t JOIN dim_session s USING (session_uid)
             WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL) AS VARCHAR)
         AS antigravity_max_ts_utc,
       -- Share of today's exclusive step tokens whose repo is known.
       100.0 * coalesce(sum(CASE WHEN repo_key <> 'unknown' THEN tokens ELSE 0 END), 0)
         / greatest(1, coalesce(sum(tokens), 0)) AS dim_repo_known_pct
FROM today_steps
"""


def query(semon, sql, params, *, cache=None):
    command = [semon, "query", "sql", sql, "--timeout-ms", "5000", "--limit", "10000",
               "--params", json.dumps(list(params))]
    if cache is not None:
        command.extend(["--cache", cache])
    result = subprocess.run(command, capture_output=True, text=True, timeout=10)
    if result.returncode:
        raise ValueError(result.stderr.strip() or f"ASI query exited with code {result.returncode}")
    data = json.loads(result.stdout)
    if "error" in data:
        raise ValueError(data["error"])
    if data.get("truncated"):
        raise ValueError("ASI query result was truncated")
    return data


def date_key(day):
    return int(day.strftime("%Y%m%d"))


def lane(repo_key):
    if repo_key == "unknown":
        return "unknown"
    for owner in ("github.com/onsager-ai/", "github.com/tikazyq/"):
        if repo_key.startswith(owner):
            slug = repo_key[len(owner):].strip("/")
            return slug.split("/")[-1] if slug else "unknown"
    return "unknown"


def cause(row):
    if row["kind"] == "antigravity":
        return "antigravity_unpriced"
    model = row["model_key"]
    harness = row["harness_key"]
    if row.get("cache_unknown"):
        return "cache_unknown"
    if row.get("haiku_long_context"):
        return "haiku_long_context"
    if model.startswith("group/auto-") or model.startswith("onsager/auto/"):
        return "alias"
    if model.startswith("onsager/") or (harness == "claude" and model.startswith("gpt-")):
        return "unmatched_gateway_id"
    return "missing_rate"


def cost_readout(groups, meta_row, today, *, snapshot, generated=None):
    generated = generated or datetime.now(timezone.utc)
    start = today - timedelta(days=7)
    end = today - timedelta(days=1)
    today_key, start_key, end_key = date_key(today), date_key(start), date_key(end)
    rows = []
    for item in groups:
        row = json.loads(item[1])
        row["kind"] = item[0]
        if row["kind"] == "antigravity":
            row.update(harness_key="antigravity", is_priced=False, usd_est=None)
        rows.append(row)
    today_steps = [r for r in rows if r.get("kind") == "step" and r["date_key"] == today_key]
    week_steps = [r for r in rows if r.get("kind") == "step" and start_key <= r["date_key"] <= end_key]
    today_anti = [r for r in rows if r.get("kind") == "antigravity" and r["date_key"] == today_key]
    week_anti = [r for r in rows if r.get("kind") == "antigravity" and start_key <= r["date_key"] <= end_key]

    def token_sum(items):
        return sum(r["total_tokens"] for r in items)

    def cost_sum(items):
        values = [r["usd_est"] for r in items if r.get("usd_est") is not None]
        return sum(values) if values else None

    lane_today, lane_week = defaultdict(list), defaultdict(list)
    model_today, model_week = defaultdict(list), defaultdict(list)
    for r in today_steps + today_anti:
        lane_today[lane(r["repo_key"])].append(r)
        model_today[(r["harness_key"], r["model_key"], bool(r.get("cache_unknown")))].append(r)
    for r in week_steps + week_anti:
        lane_week[lane(r["repo_key"])].append(r)
        model_week[(r["harness_key"], r["model_key"], bool(r.get("cache_unknown")))].append(r)

    def token_fields(items):
        fields = ("input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens")
        result = {f: sum(r.get(f, 0) or 0 for r in items) for f in fields}
        result["total_tokens"] = sum(result.values())
        return result

    by_lane = []
    for key in sorted(lane_today.keys() | lane_week.keys()):
        current, prior = lane_today.get(key, []), lane_week.get(key, [])
        row = {"lane": key, **token_fields(current), "usd_est": cost_sum(current),
               "prev_7d_daily_avg": {"tokens": token_sum(prior) / 7.0,
                                     "usd_est": (cost_sum(prior) / 7.0 if cost_sum(prior) is not None else None)}}
        by_lane.append(row)
    by_model = []
    for key in sorted(model_today.keys() | model_week.keys()):
        harness, model, unknown_cache = key
        current, prior = model_today.get(key, []), model_week.get(key, [])
        fields = token_fields(current)
        priced = sum(r["total_tokens"] for r in current if r.get("is_priced"))
        by_model.append({"harness": harness, "model": model, "cache_unknown": unknown_cache,
                         **fields, "priced_tokens": priced,
                         "usd_est": cost_sum(current),
                         "prev_7d_daily_avg": {"tokens": token_sum(prior) / 7.0,
                                               "usd_est": (cost_sum(prior) / 7.0 if cost_sum(prior) is not None else None)}})

    all_today = today_steps + today_anti
    causes = dict.fromkeys(("unmatched_gateway_id", "alias", "cache_unknown", "missing_rate",
                            "haiku_long_context", "antigravity_unpriced"), 0)
    for r in all_today:
        if not r.get("is_priced"):
            causes[cause(r)] += r["total_tokens"]
    priced_tokens = sum(r["total_tokens"] for r in all_today if r.get("is_priced"))
    total_tokens = token_sum(all_today)
    week_priced = sum(r["total_tokens"] for r in week_steps if r.get("is_priced"))
    week_total = token_sum(week_steps) + token_sum(week_anti)
    fact_total = token_sum(today_steps)
    fact_priced = priced_tokens
    week_fact_total = token_sum(week_steps)
    week_fact_priced = week_priced

    top = []
    aggregate = defaultdict(list)
    for r in all_today:
        aggregate[(lane(r["repo_key"]), r["harness_key"], r["model_key"])].append(r)
    for (ln, harness, model), items in aggregate.items():
        amount = cost_sum(items)
        unpriced_by_cause = defaultdict(int)
        for r in items:
            if not r.get("is_priced"):
                unpriced_by_cause[cause(r)] += r["total_tokens"]
        unpriced_tokens = sum(unpriced_by_cause.values())
        tokens = token_sum(items)
        if amount is None:
            driver_cause = max(unpriced_by_cause, key=unpriced_by_cause.get)
        else:
            driver_cause = "partially_priced" if unpriced_tokens else "priced"
        top.append({"label": f"{harness} / {model}",
                    "lane": ln, "harness": harness, "model": model,
                    "tokens": tokens, "usd_est": amount,
                    "priced_tokens": tokens - unpriced_tokens,
                    "unpriced_by_cause": dict(unpriced_by_cause),
                    "cause": driver_cause})
    top.sort(key=lambda r: (r["usd_est"] is not None, r["usd_est"] or 0, r["tokens"]), reverse=True)

    fact_ts, anti_ts, repo_known_pct = meta_row

    def lag(ts):
        if not ts:
            return None
        parsed = datetime.fromisoformat(ts.replace("Z", "+00:00"))
        return max(0.0, (generated - parsed).total_seconds() / 60.0)
    return {
        "schema": "semon-digest-cost/v1", "generated_at_utc": generated.isoformat().replace("+00:00", "Z"),
        "date_utc": today.isoformat(), "prev_7d_start_utc": start.isoformat(), "prev_7d_end_utc": end.isoformat(),
        "freshness": {"snapshot": snapshot, "fact_step_max_ts_utc": fact_ts,
                      "fact_step_lag_minutes": lag(fact_ts), "antigravity_max_ts_utc": anti_ts,
                      "dim_repo_known_pct": repo_known_pct},
        "by_lane": by_lane, "by_harness_model": by_model,
        "pricing_coverage": {"priced_pct": 100 * priced_tokens / total_tokens if total_tokens else 0.0,
                             "priced_tokens": priced_tokens, "total_tokens": total_tokens,
                             "fact_step_priced_pct": 100 * fact_priced / fact_total if fact_total else 0.0,
                             "unpriced_by_cause": causes,
                             "prev_7d_priced_pct": 100 * week_priced / week_total if week_total else 0.0,
                             "prev_7d_fact_step_priced_pct": 100 * week_fact_priced / week_fact_total if week_fact_total else 0.0},
        "top_drivers_today": top[:3],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--semon", "--semon-bin", default="semon")
    parser.add_argument("--cache", help="origin-local ASI cache passed to semon query sql")
    parser.add_argument("--date", type=date.fromisoformat, default=datetime.now(timezone.utc).date())
    parser.add_argument("--format", choices=("json", "markdown"), default="json")
    args = parser.parse_args()
    today = args.date
    beginning = today - timedelta(days=7)
    params = (date_key(beginning), date_key(today), beginning.isoformat() + "T00:00:00Z",
              (today + timedelta(days=1)).isoformat() + "T00:00:00Z")
    try:
        response = query(args.semon, SQL, params, cache=args.cache)
        meta_response = query(args.semon, META_SQL, (date_key(today),), cache=args.cache)
        report = cost_readout(response["rows"], meta_response["rows"][0], today,
                              snapshot=response.get("snapshot"))
    except (OSError, ValueError, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"Semon cost digest unavailable: {error}\n")
    if args.format == "json":
        print(json.dumps(report, separators=(",", ":"), allow_nan=False))
    else:
        coverage = report["pricing_coverage"]
        print(f"Semon cost digest {report['date_utc']} (snapshot {report['freshness']['snapshot']})")
        print(f"Tokens: {coverage['total_tokens']:,}; priced {coverage['priced_pct']:.1f}% ({coverage['priced_tokens']:,})")
        drivers = []
        for row in report["top_drivers_today"]:
            estimate = (f"${row['usd_est']:.4f}" if row["usd_est"] is not None else "unpriced")
            if row["cause"] == "partially_priced":
                estimate += f" ({row['priced_tokens']:,}/{row['tokens']:,} tokens priced)"
            drivers.append(f"{row['label']} · {estimate}")
        print("Top drivers: " + ("; ".join(drivers) or "none"))
        print(f"Previous 7-day daily average: {sum(r['prev_7d_daily_avg']['tokens'] for r in report['by_lane']):,.0f} tokens")


if __name__ == "__main__":
    main()
