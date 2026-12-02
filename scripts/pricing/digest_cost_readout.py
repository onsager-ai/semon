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
        f.input_tokens, f.output_tokens, f.cache_read_tokens,
        f.cache_write_5m_tokens + f.cache_write_1h_tokens AS cache_write_tokens,
        f.usd_est, f.ts, f.session_uid
 FROM fact_step f JOIN dim_session s USING (session_uid)
 LEFT JOIN dim_repo d USING (repo_key)
 WHERE f.usage_owner = 'exclusive' AND s.harness_key IN ('claude', 'codex')
   AND f.date_key BETWEEN CAST(? AS INTEGER) AND CAST(? AS INTEGER)
), step_groups AS (
 SELECT date_key, repo_key, harness_key, model_key, cache_unknown, is_priced,
        sum(input_tokens) input_tokens, sum(output_tokens) output_tokens,
        sum(cache_read_tokens) cache_read_tokens, sum(cache_write_tokens) cache_write_tokens,
        sum(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens) total_tokens,
        sum(usd_est) usd_est,
        max(ts) max_ts
 FROM period_steps GROUP BY ALL
), anti_groups AS (
 SELECT CAST(strftime(started_at, '%Y%m%d') AS INTEGER) date_key,
        selected_model model_key,
        sum(greatest(0, input_tokens - cached_input_tokens)) input_tokens,
        sum(output_tokens) output_tokens, sum(cached_input_tokens) cache_read_tokens,
        sum(coalesce(cache_creation_tokens, 0)) cache_write_tokens,
        sum(greatest(0, input_tokens - cached_input_tokens) + output_tokens +
            cached_input_tokens + coalesce(cache_creation_tokens, 0)) total_tokens,
        max(started_at) max_ts
 FROM fact_turn JOIN dim_session USING (session_uid)
 WHERE harness_key = 'antigravity' AND run_id IS NOT NULL AND started_at IS NOT NULL
   AND started_at >= CAST(? AS TIMESTAMPTZ) AND started_at < CAST(? AS TIMESTAMPTZ)
 GROUP BY ALL
)
SELECT 'step' kind, CAST(to_json(g) AS VARCHAR) payload FROM step_groups g
UNION ALL
SELECT 'antigravity' kind, CAST(to_json(a) AS VARCHAR) payload FROM anti_groups a
"""

META_SQL = r"""
SELECT CAST((SELECT max(materialized_at) FROM dim_t3_source) AS VARCHAR) snapshot,
       CAST((SELECT max(ts) FROM fact_step WHERE usage_owner='exclusive') AS VARCHAR) fact_step_max_ts_utc,
       CAST((SELECT max(started_at) FROM fact_turn WHERE run_id IS NOT NULL) AS VARCHAR) antigravity_max_ts_utc,
       100.0 * (SELECT count(*) FROM dim_repo WHERE repo_key <> 'unknown') /
         greatest(1, (SELECT count(*) FROM dim_repo)) dim_repo_known_pct
"""


def query(semon, sql, params=()):
    result = subprocess.run(
        [semon, "query", "sql", sql, "--timeout-ms", "5000", "--limit", "10000",
         "--params", json.dumps(list(params))], capture_output=True, text=True, timeout=10,
    )
    data = json.loads(result.stdout)
    if result.returncode or "error" in data:
        raise ValueError(data.get("error", "ASI query failed"))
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
    model = row["model_key"]
    harness = row["harness_key"]
    if row.get("cache_unknown"):
        return "cache_unknown"
    if model.startswith("group/auto-") or model.startswith("onsager/auto/"):
        return "alias"
    if model.startswith("onsager/") or (harness == "claude" and model.startswith("gpt-")):
        return "unmatched_gateway_id"
    return "missing_rate"


def cost_readout(groups, meta, today, generated=None):
    generated = generated or datetime.now(timezone.utc)
    start = today - timedelta(days=7)
    end = today - timedelta(days=1)
    today_key, start_key, end_key = date_key(today), date_key(start), date_key(end)
    rows = []
    for item in groups:
        row = json.loads(item[1])
        row["kind"] = item[0]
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
    for r in today_steps:
        lane_today[lane(r["repo_key"])].append(r)
        model_today[(r["harness_key"], r["model_key"], bool(r.get("cache_unknown")))].append(r)
    for r in week_steps:
        lane_week[lane(r["repo_key"])].append(r)
        model_week[(r["harness_key"], r["model_key"], bool(r.get("cache_unknown")))].append(r)
    for r in today_anti:
        model_today[("antigravity", r.get("model_key") or "unknown", False)].append(r)
    for r in week_anti:
        model_week[("antigravity", r.get("model_key") or "unknown", False)].append(r)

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

    all_today = today_steps
    causes = {name: 0 for name in ("unmatched_gateway_id", "alias", "cache_unknown", "missing_rate", "antigravity_unpriced", "other")}
    for r in all_today:
        if not r.get("is_priced"):
            causes[cause(r)] += r["total_tokens"]
    causes["antigravity_unpriced"] = token_sum(today_anti)
    priced_tokens = sum(r["total_tokens"] for r in all_today if r.get("is_priced"))
    total_tokens = token_sum(all_today) + token_sum(today_anti)
    week_priced = sum(r["total_tokens"] for r in week_steps if r.get("is_priced"))
    week_total = token_sum(week_steps) + token_sum(week_anti)
    fact_total = token_sum(all_today)
    fact_priced = priced_tokens
    week_fact_total = token_sum(week_steps)
    week_fact_priced = week_priced

    top = []
    aggregate = defaultdict(list)
    for r in today_steps:
        aggregate[(lane(r["repo_key"]), r["harness_key"], r["model_key"])].append(r)
    for (ln, harness, model), items in aggregate.items():
        amount = cost_sum(items)
        unpriced = [r for r in items if not r.get("is_priced")]
        top.append({"label": f"{harness} / {model}",
                    "lane": ln, "harness": harness, "model": model,
                    "tokens": token_sum(items), "usd_est": amount,
                    "cause": "priced" if amount is not None else cause(max(unpriced, key=lambda r: r["total_tokens"]))})
    top.sort(key=lambda r: (r["usd_est"] is not None, r["usd_est"] or 0, r["tokens"]), reverse=True)

    meta_row = meta[0] if meta else []
    snapshot_row = (meta_row if isinstance(meta_row, dict) else {
        "snapshot": meta_row[0] if len(meta_row) > 0 else None,
        "fact_step_max_ts_utc": meta_row[1] if len(meta_row) > 1 else None,
        "antigravity_max_ts_utc": meta_row[2] if len(meta_row) > 2 else None,
        "dim_repo_known_pct": meta_row[3] if len(meta_row) > 3 else None,
    })
    fact_ts = snapshot_row.get("fact_step_max_ts_utc")
    anti_ts = snapshot_row.get("antigravity_max_ts_utc")
    def lag(ts):
        if not ts:
            return None
        parsed = datetime.fromisoformat(ts.replace("Z", "+00:00"))
        return max(0.0, (generated - parsed).total_seconds() / 60.0)
    snapshot = snapshot_row.get("snapshot")
    return {
        "schema": "semon-digest-cost/v1", "generated_at_utc": generated.isoformat().replace("+00:00", "Z"),
        "date_utc": today.isoformat(), "prev_7d_start_utc": start.isoformat(), "prev_7d_end_utc": end.isoformat(),
        "freshness": {"snapshot": snapshot, "fact_step_max_ts_utc": fact_ts,
                      "fact_step_lag_minutes": lag(fact_ts), "antigravity_max_ts_utc": anti_ts,
                      "dim_repo_known_pct": snapshot_row.get("dim_repo_known_pct")},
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
    parser.add_argument("--semon-bin", default="semon")
    parser.add_argument("--date", type=date.fromisoformat, default=datetime.now(timezone.utc).date())
    parser.add_argument("--format", choices=("json", "markdown"), default="json")
    args = parser.parse_args()
    today = args.date
    beginning = today - timedelta(days=7)
    response = query(args.semon_bin, SQL, (date_key(beginning), date_key(today),
                  beginning.isoformat() + "T00:00:00Z", (today + timedelta(days=1)).isoformat() + "T00:00:00Z"))
    meta_response = query(args.semon_bin, META_SQL)
    report = cost_readout(response.get("rows", []), meta_response.get("rows", []), today)
    if args.format == "json":
        print(json.dumps(report, separators=(",", ":"), allow_nan=False))
    else:
        coverage = report["pricing_coverage"]
        print(f"Semon cost digest {report['date_utc']} (snapshot {report['freshness']['snapshot']})")
        print(f"Tokens: {coverage['total_tokens']:,}; priced {coverage['priced_pct']:.1f}% ({coverage['priced_tokens']:,})")
        print("Top drivers: " + ("; ".join(f"{r['label']} · ${r['usd_est']:.4f}" if r['usd_est'] is not None else f"{r['label']} · unpriced" for r in report["top_drivers_today"]) or "none") )
        print(f"Previous 7-day daily average: {sum(r['prev_7d_daily_avg']['tokens'] for r in report['by_lane']):,.0f} tokens")


if __name__ == "__main__":
    main()
