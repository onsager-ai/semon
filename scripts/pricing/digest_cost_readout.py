#!/usr/bin/env python3
"""Read a compact, privacy-safe ASI token and cost digest."""

import argparse
from calendar import monthrange
from collections import defaultdict
from contextlib import closing
from datetime import date, datetime, timedelta, timezone
from glob import iglob
import hashlib
import http.client
from itertools import chain
import json
import math
import os
from pathlib import Path
import re
import shutil
import socket
import sqlite3
import ssl
import stat
import subprocess
import sys
import tempfile
import unicodedata
from urllib.parse import unquote, urlencode, urlsplit
import zlib


# USD per million tokens, in input, cache read, 5m write, 1h write, output order.
# OpenAI uses 30m/12h write rates. ASI's 5m/1h counters describe Anthropic TTLs.
MODELS_DEV_COMMIT = "a12a641a9ac6d05316962d69b8e034e93af7e650"
MODELS_DEV_DATE = "2026-12-01"

# Catalog snapshot for step proxies and ranges, and dated Gemini turn rates.
RATE_SOURCES = {
    "claude-haiku-5-5": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (0.10, 0.01, 0.125, 0.20, 0.50)),
    "claude-haiku-5-5>100000": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (0.50, 0.05, 0.625, 1, 2.50)),
    "claude-opus-5-5": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (4, 0.20, 5, 8, 20)),
    "claude-sonnet-5-5": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (2, 0.10, 2.50, 4, 10)),
    "gpt-5.6-terra": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (2, 0.20, 0, 0, 12)),
    "gpt-6-luna": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (0.10, 0.01, 0, 0, 0.50)),
    "gpt-6.1-sol": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (2, 0.10, 0, 0, 10)),
    "gpt-6.1-terra": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (1, 0.05, 0, 0, 5)),
    "gpt-6.2-sol": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (2, 0.10, 0, 0, 10)),
    "gpt-6.2-astra": (MODELS_DEV_DATE, MODELS_DEV_COMMIT, (8, 0.40, 0, 0, 40)),
    "gemini-4-neon": ("2026-11-18", "af07617a53ad7356cb355ce5a4fcc7e30efffb92", (3, 0.15, 0, 0, 15)),
    "gemini-4-hydrogen": ("2026-11-12", "736acb896c605c1fbafb31f17d40c9dae8c93ebf", (1.50, 0.075, 0, 0, 7.50)),
    "gemini-4-argon-promo": ("2026-10-13", "0da444719383739ca9d06adbcd429b508eac80d3", (2, 0.10, 0, 0, 10)),
    "gemini-4-argon": ("2026-12-01", "413bf5f0046388c007ec969f0a3e2c623153e5ce", (4, 0.20, 0, 0, 20)),
    "gemini-4-carbon": ("2026-12-01", "413bf5f0046388c007ec969f0a3e2c623153e5ce", (4, 0.20, 0, 0, 20)),
}
MILLION = 1_000_000
DEFAULT_PLAN_USD = 250.0
STEP_PAGE_SIZE = 500
AGGREGATE_PAGE_SIZE = 500

# Coase works from an AWB checkout while its Repository entry lists its
# review queue. The Git origin alone cannot distinguish Coase from AWB.
SHARED_REPOS = frozenset({"github.com/onsager-ai/agent-workbench"})
PEER_LANE_KEYS = {
    "AWB · Harness": "agent-workbench",
    "Crawlab · Commercial": "crawlab",
    "Deming · Fleet": "infra",
    "Duhem · QA": "duhem",
    "Hayek · Research": "hayek",
    "Kirzner · Growth": "kirzner",
    "Ostrom · Control Plane": "ostrom",
    "Perrow · Infra Operator": "perrow",
    "Semon · Telemetry": "semon",
    "Tolmap · Code Maps": "tolmap",
}

# Keep the report and the month-to-date denominator on the same token definition.
ANTI_TURNS = r"""
 SELECT CAST(strftime(t.started_at, '%Y%m%d') AS INTEGER) AS date_key,
        t.started_at,
        coalesce(m.display_name, s.machine_key) AS host,
        origin.unique_hostname AS hostname,
        CASE WHEN s.repo_key = 'unknown' THEN coalesce(thread.repo_key, s.repo_key) ELSE s.repo_key END AS repo_key,
        thread.workspace_root,
        coalesce(t.executed_model, t.selected_model, 'unknown') AS model_key,
        t.executed_model IS NOT NULL AS has_executed_model, t.usd_est IS NOT NULL AS is_priced,
        greatest(0, coalesce(t.input_tokens, 0) - coalesce(t.cached_input_tokens, 0)
                    - coalesce(t.cache_creation_tokens, 0)) AS input_tokens,
        coalesce(t.output_tokens, 0) AS output_tokens,
        coalesce(t.cached_input_tokens, 0) AS cache_read_tokens,
        coalesce(t.cache_creation_tokens, 0) AS cache_write_tokens,
        t.usd_est
 FROM v_turn_cost t JOIN dim_session s USING (session_uid)
 LEFT JOIN dim_machine m ON m.machine_key = s.machine_key
 LEFT JOIN origin_hosts origin ON origin.machine_key = s.machine_key
 LEFT JOIN anti_thread_lookup thread ON thread.session_uid = t.session_uid AND thread.run_id = t.run_id
 WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
   AND t.started_at >= {start} AND t.started_at < {end}
"""

THREAD_LOOKUPS = r"""hostnames AS (
 SELECT machine_key, json_extract_string(CAST(? AS VARCHAR), concat('/', machine_key)) AS hostname
 FROM dim_machine
), origin_hosts AS (
 SELECT machine_key,
        CASE WHEN count(*) OVER (PARTITION BY hostname) = 1 THEN hostname END AS unique_hostname
 FROM hostnames
), thread_lookup AS (
 SELECT th.machine_key, th.thread_id, th.root_thread_id, th.repo_key, th.workspace_root
 FROM dim_t3_thread th
), step_thread_lookup AS (
 SELECT r.machine_key, r.native_session_id,
        CASE
          WHEN th.repo_key IS NOT NULL AND th.repo_key <> 'unknown' THEN th.repo_key
          WHEN root.repo_key IS NOT NULL AND root.repo_key <> 'unknown' THEN root.repo_key
          ELSE 'unknown'
        END AS repo_key,
        coalesce(root.workspace_root, th.workspace_root) AS workspace_root
 FROM fact_t3_run r JOIN thread_lookup th ON th.machine_key = r.machine_key AND th.thread_id = r.thread_id
 LEFT JOIN thread_lookup root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
 WHERE r.native_session_id IS NOT NULL
 QUALIFY row_number() OVER (PARTITION BY r.machine_key, r.native_session_id
                            ORDER BY r.completed_at DESC NULLS LAST,
                            r.requested_at DESC, r.run_id) = 1
), anti_thread_lookup AS (
 SELECT a.session_uid, a.run_id,
        CASE
          WHEN th.repo_key IS NOT NULL AND th.repo_key <> 'unknown' THEN th.repo_key
          WHEN root.repo_key IS NOT NULL AND root.repo_key <> 'unknown' THEN root.repo_key
          ELSE 'unknown'
        END AS repo_key,
        coalesce(root.workspace_root, th.workspace_root) AS workspace_root
 FROM fact_antigravity_run a JOIN dim_session s USING (session_uid)
 JOIN origin_hosts origin ON origin.machine_key = s.machine_key
 JOIN thread_lookup th ON th.machine_key = origin.unique_hostname AND th.thread_id = a.thread_id
 LEFT JOIN thread_lookup root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
 QUALIFY row_number() OVER (PARTITION BY a.session_uid, a.run_id
                            ORDER BY a.started_at DESC NULLS LAST, a.thread_id, th.machine_key) = 1
)
"""

STEP_CONTEXT = """CASE
          WHEN f.prompt_size_tokens > 272000 THEN 272000
          WHEN f.prompt_size_tokens > 100000 THEN 100000
          ELSE 0
        END"""

AGGREGATE_SQL = rf"""
period_steps AS (
 SELECT f.date_key,
        m.display_name AS host,
        s.machine_key, origin.unique_hostname AS hostname,
        CASE WHEN f.repo_key = 'unknown' THEN coalesce(thread.repo_key, f.repo_key) ELSE f.repo_key END AS repo_key,
        thread.workspace_root,
        CASE WHEN thread.workspace_root IS NULL THEN s.native_session_id END AS native_session_id,
        s.harness_key, f.model_key, f.cache_unknown,
        f.usd_est IS NOT NULL AS is_priced,
        {STEP_CONTEXT} AS context_threshold,
        f.input_tokens, f.output_tokens, f.cache_read_tokens,
        f.cache_write_5m_tokens, f.cache_write_1h_tokens, f.usd_est
 FROM v_step_cost f JOIN dim_session s USING (session_uid)
 LEFT JOIN dim_machine m ON m.machine_key = s.machine_key
 LEFT JOIN origin_hosts origin ON origin.machine_key = s.machine_key
 LEFT JOIN step_thread_lookup thread ON thread.machine_key = origin.unique_hostname
      AND thread.native_session_id = s.native_session_id AND s.harness_key = 'codex'
 WHERE f.usage_owner = 'exclusive' AND s.harness_key IN ('claude', 'codex')
   AND f.date_key BETWEEN CAST(? AS INTEGER) AND CAST(? AS INTEGER)
), step_groups AS (
 SELECT date_key, host, machine_key, hostname, repo_key, workspace_root, native_session_id, harness_key,
        model_key, cache_unknown, is_priced, context_threshold,
        sum(input_tokens) AS input_tokens, sum(output_tokens) AS output_tokens,
        sum(cache_read_tokens) AS cache_read_tokens,
        sum(cache_write_5m_tokens) AS cache_write_5m_tokens,
        sum(cache_write_1h_tokens) AS cache_write_1h_tokens,
        sum(cache_write_5m_tokens + cache_write_1h_tokens) AS cache_write_tokens,
        sum(input_tokens + output_tokens + cache_read_tokens + cache_write_5m_tokens
            + cache_write_1h_tokens) AS total_tokens,
        sum(usd_est) AS usd_est
 FROM period_steps GROUP BY ALL
), anti_turns AS ({ANTI_TURNS.format(start="CAST(? AS TIMESTAMPTZ)", end="CAST(? AS TIMESTAMPTZ)")}), anti_groups AS (
 SELECT date_key, host, hostname, repo_key, workspace_root, model_key, has_executed_model, is_priced,
        count(*) AS calls,
        sum(input_tokens) AS input_tokens, sum(output_tokens) AS output_tokens,
        sum(cache_read_tokens) AS cache_read_tokens, sum(cache_write_tokens) AS cache_write_tokens,
        sum(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens) AS total_tokens,
        sum(usd_est) AS usd_est
 FROM anti_turns GROUP BY ALL
), report_bounds AS (
 SELECT coalesce(CAST(antigravity_latest_in_report AS TIMESTAMP), CAST(? AS TIMESTAMP)) AS anchor,
        CAST(? AS TIMESTAMP) AS window_end, CAST(? AS TIMESTAMP) AS month_start,
        CAST(? AS INTEGER) AS month_key
 FROM report_meta
), anti_window AS ({ANTI_TURNS.format(
    start="(SELECT least(month_start, anchor - INTERVAL '7 days') FROM report_bounds)",
    end="(SELECT window_end FROM report_bounds)")}), anti_usage AS (
 SELECT started_at, date_key, input_tokens + output_tokens + cache_read_tokens + cache_write_tokens AS tokens
 FROM anti_window WHERE started_at <= (SELECT anchor FROM report_bounds)
), anti_totals AS (
 SELECT max(started_at) AS burn_proxy_as_of_utc,
        coalesce(sum(tokens) FILTER (WHERE date_key >= month_key), 0) AS mtd_tokens,
        coalesce(sum(tokens) FILTER (WHERE started_at > anchor - INTERVAL '5 hours'), 0) AS burn_5h,
        coalesce(sum(tokens) FILTER (WHERE started_at > anchor - INTERVAL '7 days'), 0) AS burn_7d
 FROM anti_usage CROSS JOIN report_bounds
)
SELECT 'step' kind, CAST(to_json(g) AS VARCHAR) payload FROM step_groups g
UNION ALL
SELECT 'antigravity' kind, CAST(to_json(a) AS VARCHAR) payload FROM anti_groups a
UNION ALL
SELECT 'antigravity_totals' kind, CAST(to_json(a) AS VARCHAR) payload FROM anti_totals a
"""

TODAY_STEPS_SQL = rf"""
SELECT f.step_uid, m.display_name AS host, s.machine_key, s.harness_key, s.native_session_id,
       f.model_key, f.cache_unknown, f.usd_est IS NOT NULL AS is_priced, {STEP_CONTEXT} AS context_threshold,
       f.input_tokens, f.output_tokens, f.cache_read_tokens, f.cache_write_5m_tokens,
       f.cache_write_1h_tokens, f.usd_est
FROM v_step_cost f JOIN dim_session s USING (session_uid)
LEFT JOIN dim_machine m ON m.machine_key = s.machine_key
WHERE f.date_key = CAST(? AS INTEGER) AND f.usage_owner = 'exclusive'
  AND s.harness_key IN ('claude', 'codex') AND f.step_uid > ?
ORDER BY f.step_uid LIMIT {STEP_PAGE_SIZE}
"""

MACHINE_FRESHNESS_SQL = r"""
WITH latest AS (
 SELECT s.machine_key,
        max(f.ts) FILTER (WHERE s.harness_key = 'claude' AND NOT f.cache_unknown) AS claude,
        max(f.ts) FILTER (WHERE s.harness_key = 'codex') AS codex
 FROM fact_step f JOIN dim_session s USING (session_uid)
 WHERE f.usage_owner = 'exclusive' AND s.harness_key IN ('claude', 'codex')
 GROUP BY s.machine_key
), anti_latest AS (
 SELECT machine_key, max(ts) AS antigravity
 FROM (
  SELECT s.machine_key, t.started_at AS ts
  FROM fact_turn t JOIN dim_session s USING (session_uid)
  WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
  UNION ALL
  SELECT s.machine_key, a.observed_at AS ts
  FROM fact_antigravity_transcript_step a JOIN dim_session s USING (session_uid)
 ) anti_activity
 GROUP BY machine_key
)
SELECT m.machine_key, m.display_name, CAST(l.claude AS VARCHAR) AS claude, CAST(l.codex AS VARCHAR) AS codex,
       CAST(a.antigravity AS VARCHAR) AS antigravity
FROM dim_machine m LEFT JOIN latest l USING (machine_key)
LEFT JOIN anti_latest a USING (machine_key)
"""

T3_FRESHNESS_SQL = r"""
SELECT machine_key, CAST(max(materialized_at) AS VARCHAR) AS materialized_at,
       CAST(max(latest_run_at) AS VARCHAR) AS latest_run_at
FROM dim_t3_source GROUP BY machine_key
"""

META_SQL = r"""
WITH today_steps AS (
 SELECT f.repo_key, f.ts, s.harness_key, f.input_tokens + f.output_tokens + f.cache_read_tokens
        + f.cache_write_5m_tokens + f.cache_write_1h_tokens AS tokens
 FROM fact_step f LEFT JOIN dim_session s USING (session_uid)
 WHERE f.usage_owner = 'exclusive' AND f.date_key = CAST(? AS INTEGER)
), anti_times AS (
 SELECT max(t.started_at) AS latest,
        max(t.started_at) FILTER (WHERE t.started_at < CAST(? AS TIMESTAMPTZ)) AS latest_in_report
 FROM fact_turn t JOIN dim_session s USING (session_uid)
 WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
)
SELECT CAST((SELECT max(ts) FROM fact_step WHERE usage_owner = 'exclusive') AS VARCHAR)
         AS fact_step_max_ts_utc,
       CAST((SELECT latest FROM anti_times) AS VARCHAR)
         AS antigravity_max_ts_utc,
       -- Share of today's exclusive step tokens whose repo is known.
       100.0 * coalesce(sum(CASE WHEN repo_key <> 'unknown' THEN tokens ELSE 0 END), 0)
         / greatest(1, coalesce(sum(tokens), 0)) AS dim_repo_known_pct,
       CAST(max(CASE WHEN harness_key IN ('claude', 'codex') THEN ts END) AS VARCHAR)
         AS target_date_fact_step_max_ts_utc,
       CAST((SELECT latest_in_report FROM anti_times) AS VARCHAR) AS antigravity_latest_in_report
FROM today_steps
"""

# One read-only projection of the latest successful warehouse and native-source
# timestamps already materialized in ASI.
SOURCE_FRESHNESS_SQL = r"""
SELECT
 CAST((SELECT max(f.ts) FROM fact_step f JOIN dim_session s USING (session_uid)
       WHERE f.usage_owner = 'exclusive' AND s.harness_key = 'claude' AND NOT f.cache_unknown) AS VARCHAR)
       AS claude_last_ingest_utc,
 CAST((SELECT max(f.ts) FROM fact_step f JOIN dim_session s USING (session_uid)
       WHERE f.usage_owner = 'exclusive' AND s.harness_key = 'codex') AS VARCHAR)
       AS codex_last_ingest_utc,
 CAST((SELECT max(t.started_at) FROM fact_turn t JOIN dim_session s USING (session_uid)
       WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL) AS VARCHAR)
       AS antigravity_latest_turn_utc,
 CAST((SELECT max(observed_at) FROM fact_antigravity_transcript_step) AS VARCHAR)
       AS antigravity_latest_transcript_step_utc,
 (SELECT count(*) FROM fact_antigravity_transcript_step) AS antigravity_transcript_step_count,
 CAST((SELECT max(materialized_at) FROM dim_t3_source) AS VARCHAR) AS t3_materialized_at_utc,
 CAST((SELECT max(latest_run_at) FROM dim_t3_source) AS VARCHAR) AS t3_latest_run_at_utc,
 CAST((SELECT max(f.ts) FROM fact_step f JOIN dim_session s USING (session_uid)
       WHERE f.usage_owner = 'exclusive' AND
         (s.harness_key = 'kiro' OR (s.harness_key = 'claude' AND f.cache_unknown))) AS VARCHAR)
       AS kiro_last_ingest_utc
"""

# Fetch report data and its freshness metadata in the same warehouse read so
# even the fallback after a pagination retry uses matching timestamps and totals.
SQL = rf"""
WITH {THREAD_LOOKUPS}, report_meta AS ({META_SQL}),
     source_freshness AS ({SOURCE_FRESHNESS_SQL}), machine_freshness AS ({MACHINE_FRESHNESS_SQL}),
     t3_freshness AS ({T3_FRESHNESS_SQL}),
     {AGGREGATE_SQL}
UNION ALL
SELECT 'meta', CAST(to_json(m) AS VARCHAR) FROM report_meta m
UNION ALL
SELECT 'source_freshness', CAST(to_json(s) AS VARCHAR) FROM source_freshness s
UNION ALL
SELECT 'machine_freshness', CAST(to_json(m) AS VARCHAR) FROM machine_freshness m
UNION ALL
SELECT 't3_freshness', CAST(to_json(t) AS VARCHAR) FROM t3_freshness t
"""

SOURCE_NAMES = ("claude", "codex", "antigravity", "kiro", "t3")
DEFAULT_STALE_THRESHOLD_MINUTES = 120.0
METERED_HARNESSES = ("claude", "codex")
FLUSH_GRACE = timedelta(minutes=10)
MAGPIE_URL = "https://onsager-magpie.fly.dev/v1/magpie/usage/requests"
MAGPIE_HEADER_FILE = Path("~/.config/magpie/semon-read.hdr")
MAGPIE_PAGE_SIZE = 500
MAGPIE_MAX_PAGES = 100
MAGPIE_MAX_BODY_BYTES = 2_000_000
MAGPIE_BILLING_MAX_PAGES = 3
TRACKED_PROVIDERS = ("codex", "copilot", "kiro", "openrouter", "grok")
IDLE_PROBES = ("kiro", "openrouter", "grok")
HARNESS_PROVIDERS = frozenset((*TRACKED_PROVIDERS, "anthropic", "openai", "claude"))


class WarehouseSnapshotChanged(Exception):
    pass


class WarehouseQueryTruncated(ValueError):
    def __init__(self, snapshot):
        super().__init__("ASI query result was truncated")
        self.snapshot = snapshot


class WarehouseStepsTruncated(Exception):
    pass


def query(semon, sql, params, *, cache=None):
    command = [semon, "query", "sql", sql, "--timeout-ms", "10000", "--limit", "10000",
               "--params", json.dumps(list(params))]
    if cache is not None:
        command.extend(["--cache", cache])
    # Give the CLI time to report its own deadline before Python stops it.
    result = subprocess.run(command, capture_output=True, text=True, timeout=12)
    if result.returncode:
        summary = result.stderr.strip() or f"ASI query exited with code {result.returncode}"
        if len(result.stdout) <= 4096:
            try:
                payload = json.loads(result.stdout)
            except (json.JSONDecodeError, RecursionError):
                payload = None
            error = payload.get("error") if isinstance(payload, dict) else None
            if isinstance(error, dict):
                code, message = error.get("code"), error.get("message")
                if isinstance(code, str) and code and isinstance(message, str) and message:
                    summary = f"{summary} ({code}: {message})"
        raise ValueError(summary)
    data = json.loads(result.stdout)
    if "error" in data:
        raise ValueError(data["error"])
    if data.get("truncated"):
        raise WarehouseQueryTruncated(data.get("snapshot"))
    return data


def today_steps(semon, day_key, *, snapshot=None, cache=None):
    """Page the exclusive step grain under the SQL CLI's result size limits."""
    columns = ("step_uid", "host", "machine_key", "harness_key", "native_session_id", "model_key",
               "cache_unknown", "is_priced", "context_threshold", "input_tokens", "output_tokens",
               "cache_read_tokens", "cache_write_5m_tokens", "cache_write_1h_tokens", "usd_est")
    after = ""
    page_limit = STEP_PAGE_SIZE
    while True:
        try:
            prefix, suffix = TODAY_STEPS_SQL.rsplit("LIMIT ", 1)
            page_sql = prefix + f"LIMIT {page_limit}" + ("\n" if suffix.endswith("\n") else "")
            page = query(semon, page_sql,
                         (day_key, after), cache=cache)
        except ValueError as error:
            if "truncated" not in str(error).lower():
                raise
            if page_limit == 1:
                raise WarehouseStepsTruncated from error
            page_limit = max(1, page_limit // 2)
            continue
        if page.get("truncated"):
            if page_limit == 1:
                raise WarehouseStepsTruncated
            page_limit = max(1, page_limit // 2)
            continue
        page_snapshot = page.get("snapshot")
        if page_snapshot is None or (snapshot is not None and snapshot != page_snapshot):
            raise WarehouseSnapshotChanged
        snapshot = page_snapshot
        rows = page["rows"]
        for values in rows:
            row = dict(zip(columns, values))
            row["date_key"] = day_key
            row["cache_write_tokens"] = row["cache_write_5m_tokens"] + row["cache_write_1h_tokens"]
            row["total_tokens"] = sum(row[key] for key in (
                "input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens"))
            yield "step", row
        if len(rows) < page_limit:
            return
        after = rows[-1][0]


def report_aggregate(semon, params, *, cache=None):
    try:
        return query(semon, SQL, params, cache=cache)
    except WarehouseQueryTruncated as error:
        snapshot = error.snapshot

    # The complete payload orders groups within a fixed warehouse snapshot.
    rows = []
    page_limit = AGGREGATE_PAGE_SIZE
    while True:
        page_sql = SQL + f"ORDER BY kind, payload LIMIT {page_limit} OFFSET {len(rows)}\n"
        try:
            page = query(semon, page_sql, params, cache=cache)
        except WarehouseQueryTruncated as error:
            if error.snapshot is not None:
                if snapshot is not None and snapshot != error.snapshot:
                    raise WarehouseSnapshotChanged from error
                snapshot = error.snapshot
            if page_limit == 1:
                raise
            page_limit //= 2
            continue
        page_snapshot = page.get("snapshot")
        if page_snapshot is None or (snapshot is not None and snapshot != page_snapshot):
            raise WarehouseSnapshotChanged
        snapshot = page_snapshot
        rows.extend(page["rows"])
        if len(page["rows"]) < page_limit:
            return {"snapshot": snapshot, "rows": rows}


def report_rows(semon, params, day_key, *, cache=None):
    aggregate = None
    for _ in range(3):
        try:
            aggregate = report_aggregate(semon, params, cache=cache)
        except WarehouseSnapshotChanged:
            continue
        snapshot = aggregate.get("snapshot")
        if snapshot is None:
            continue
        try:
            steps = list(today_steps(semon, day_key, snapshot=snapshot, cache=cache))
        except WarehouseStepsTruncated:
            return aggregate, None, "warehouse step query exceeded response limit"
        except (RuntimeError, ValueError, OSError, subprocess.SubprocessError):
            return aggregate, None, "warehouse step query failed"
        except WarehouseSnapshotChanged:
            continue
        return aggregate, steps, None
    if aggregate is None:
        raise ValueError("warehouse snapshot changed during aggregate pagination")
    return aggregate, [], "warehouse snapshot changed during step pagination"


def date_key(day):
    return int(day.strftime("%Y%m%d"))


def read_peer_lanes(path):
    """Index active rows by exact host and project, and by declared Git origin."""
    projects, repos = defaultdict(list), defaultdict(set)
    try:
        lines = path.expanduser().read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return {}, {}
    for line in lines:
        if not line.startswith("|"):
            continue
        fields = [field.strip() for field in line.strip().strip("|").split("|")]
        if len(fields) not in (5, 6, 7) or fields[4] != "active":
            continue
        name, host = fields[:2]
        if not name or not host:
            continue
        paths = {value.strip() for value in fields[5].split(";")} if len(fields) > 5 else set()
        for project in paths:
            if project.startswith("/"):
                projects[host, project].append(name)
        if len(fields) == 7:
            for entry in fields[6].split(";"):
                match = re.fullmatch(r"([\w.-]+/[\w.-]+)(?:\s+\([^)]*\))?", entry.strip(), re.ASCII)
                if match:
                    repos["github.com/" + match[1].lower()].add(name)
    return (
        {key: PEER_LANE_KEYS.get(names[0], names[0]) if len(names) == 1 else "unattributed"
         for key, names in projects.items()},
        {key: PEER_LANE_KEYS.get(name, name) for key, names in repos.items()
         if len(names) == 1 and key not in SHARED_REPOS for name in names},
    )


def native_index_path(state_dir, cache):
    stem = Path(cache).expanduser() if cache else state_dir / "sessions-index"
    if stem.is_dir():
        stem = stem / "sessions-index"
    stem = stem.with_suffix("")
    base = stem.with_name(f"{stem.name}.sqlite3")
    candidates = []
    for path in chain((base,), stem.parent.glob(f"{stem.name}.rebuilt-*.sqlite3")):
        if not path.is_file():
            continue
        rebuilt = None
        if path != base:
            rebuilt = re.fullmatch(r"rebuilt-([0-9]+)-([0-9]+)", path.stem.removeprefix(f"{stem.name}."))
            if not rebuilt or path.is_symlink():
                continue
        try:
            uri = path.absolute().as_uri() + "?mode=ro"
            with closing(sqlite3.connect(uri, uri=True, timeout=5)) as db:
                db.execute("BEGIN")
                schema, = db.execute("PRAGMA user_version").fetchone()
                parser = db.execute("SELECT value FROM meta WHERE key = 'cache_version'").fetchone()
            if schema <= 0 or parser is None or not re.fullmatch(r"[0-9]+", parser[0]):
                continue
            version = schema, int(parser[0])
            if rebuilt and version != (int(rebuilt[1]), int(rebuilt[2])):
                continue
            candidates.append((version, path.stat().st_mtime_ns, path))
        except (sqlite3.DatabaseError, OSError, TypeError, ValueError):
            # An index may be missing or replaced during publication.
            continue
    return max(candidates, key=lambda candidate: candidate[:2])[2] if candidates else base


def workspace_origins(received_dir, local_index):
    """Bind each warehouse machine key to its canonical hostname and native index."""
    origins = defaultdict(list)

    def add_origin(index, hostname):
        # The materializer creates this binding beside each local or received index.
        try:
            identity = json.loads(index.with_name("analytics-namespace").read_text(encoding="utf-8"))
            namespace = identity["namespace"]
        except (OSError, ValueError, KeyError, TypeError):
            return
        if (identity.get("format") == "semon-producer-1" and isinstance(namespace, str)
                and re.fullmatch(r"origin-[0-9a-f]{64}", namespace)):
            origins[namespace].append((hostname, index))

    add_origin(local_index, socket.gethostname())
    for facts_path in received_dir.glob("*/facts.json"):
        try:
            hostname = json.loads(facts_path.read_text(encoding="utf-8"))["hostname"]
        except (OSError, ValueError, KeyError, TypeError):
            continue
        # The receiver uses the enrollment ID when no valid hostname was reported.
        if isinstance(hostname, str) and hostname and hostname != facts_path.parent.name:
            add_origin(native_index_path(facts_path.parent, None), hostname)
    return {key: matches[0] for key, matches in origins.items() if len(matches) == 1}


def resolve_native_workspaces(groups, projects, origins):
    """Fill missing step workspaces from the native index for each warehouse session."""
    project_hosts = {host for host, _ in projects}
    pending = defaultdict(lambda: defaultdict(list))
    for kind, row in groups:
        if kind == "step":
            native_id = row.pop("native_session_id", None)
            origin = row.get("machine_key")
            if (native_id and origin in origins and row.get("hostname") in project_hosts
                    and row.get("workspace_root") is None):
                pending[origin][row["harness_key"], native_id].append(row)
    sql = """
        SELECT min(f.cwd)
        FROM dim_session d JOIN files f ON d.source = f.file_id
        WHERE d.harness = ? AND d.native_id = ? AND f.cwd <> ''
        HAVING min(f.cwd) = max(f.cwd)
    """
    for origin, sessions in pending.items():
        _, path = origins[origin]
        try:
            uri = path.absolute().as_uri() + "?mode=ro"
            with closing(sqlite3.connect(uri, uri=True, timeout=5)) as db:
                db.execute("BEGIN")
                workspaces = {key: db.execute(sql, key).fetchone() for key in sessions}
        except sqlite3.OperationalError:
            # Received indexes are republished independently of the warehouse.
            continue
        for key, result in workspaces.items():
            if result is not None:
                for row in sessions[key]:
                    row["workspace_root"] = result[0]


def lane(repo_key, host, workspace_root, peer_lanes):
    projects, repos = peer_lanes
    key = (host, workspace_root)
    if key in projects:
        return projects[key]
    return repos.get(repo_key.lower(), "unattributed")


def resolve_model(model):
    for prefix in ("onsager/codex/", "onsager/auto/", "group/auto-", "codex/"):
        if model.startswith(prefix):
            return model.removeprefix(prefix)
    return model


def rates_for(model, day_key, context_threshold=0):
    if model == "gemini-4-argon" and day_key <= 20261130:
        model = "gemini-4-argon-promo"
    if model == "claude-haiku-5-5" and context_threshold >= 100000:
        model = "claude-haiku-5-5>100000"
    source = RATE_SOURCES.get(model)
    if source is None:
        return None
    _, _, rates = source
    if model.startswith("gpt-") and context_threshold >= 272000:
        rate_in, rate_read, rate_5m, rate_1h, rate_out = rates
        return 2 * rate_in, 2 * rate_read, rate_5m, rate_1h, 1.5 * rate_out
    return rates


def apply_price(row):
    anti = row["kind"] == "antigravity"
    # Preserve ordinary model IDs and known route prefixes without publishing local paths.
    if row["model_key"] != "<synthetic>" and not re.fullmatch(
            r"[A-Za-z0-9_][A-Za-z0-9_.:-]*", resolve_model(row["model_key"])):
        row["model_key"] = "unknown"
    model = resolve_model(row["model_key"])
    estimate = row["usd_est"]
    if estimate is not None:
        proxy = row["model_key"].startswith("onsager/codex/") or (anti and not row["has_executed_model"])
        row["method"] = f"proxy:{model}" if proxy else "exact"
        return

    cache_unknown = row.get("cache_unknown", False)
    if row["model_key"].startswith("onsager/codex/") and not model.startswith(
            ("gpt-", "o1", "o3", "o4")):
        row["method"] = "unpriced"
        return
    rates = rates_for(model, row["date_key"], row.get("context_threshold", 0))
    if rates is None or not row["total_tokens"]:
        row["method"] = "unpriced"
        return
    rate_in, rate_read, rate_5m, rate_1h, rate_out = rates
    inputs, output = row["input_tokens"], row["output_tokens"] * rate_out
    if cache_unknown:
        low, high = ((inputs * rate + output) / MILLION for rate in (rate_read, rate_in))
        row.update(method="range", usd_est=(low + high) / 2, usd_range=[low, high])
    else:
        # Gemini input is already net of cached input and cache creation in ANTI_TURNS.
        estimate = (inputs * rate_in + row["cache_read_tokens"] * rate_read + output
                    + row.get("cache_write_5m_tokens", 0) * rate_5m
                    + row.get("cache_write_1h_tokens", 0) * rate_1h) / MILLION
        row.update(method=f"proxy:{model}", usd_est=estimate)


def token_sum(items):
    return sum(row["total_tokens"] for row in items)


def divide(value, divisor):
    return value / divisor if value is not None and divisor else None


def cost_fields(items, divisor=1):
    priced = [row for row in items if row["usd_est"] is not None]

    def total(values):
        # Drop floating-point noise from summing at different grains.
        return round(math.fsum(values), 12)

    result = {"usd_est": divide(total(row["usd_est"] for row in priced), divisor) if priced else None}
    if any("usd_range" in row for row in priced):
        result["usd_range"] = [
            total(row.get("usd_range", (row["usd_est"],) * 2)[edge] for row in priced) / divisor
            for edge in (0, 1)
        ]
    return result


def method_breakdown(items, divisor=1):
    groups = defaultdict(list)
    for row in items:
        if row["total_tokens"] or row["usd_est"]:
            groups[row["method"]].append(row)
    return {
        method: {"tokens": token_sum(rows) / divisor if divisor != 1 else token_sum(rows),
                 **cost_fields(rows, divisor)}
        for method, rows in sorted(groups.items())
    }


CAUSES = ("unmatched_gateway_id", "alias", "cache_unknown", "missing_rate",
          "haiku_long_context", "antigravity_unpriced")


def cause(row):
    if row["kind"] == "antigravity":
        return "antigravity_unpriced"
    model = row["model_key"]
    if row["cache_unknown"]:
        return "cache_unknown"
    if resolve_model(model) == "claude-haiku-5-5" and row["context_threshold"] >= 100000:
        return "haiku_long_context"
    if model.startswith(("group/auto-", "onsager/auto/")):
        return "alias"
    if model.startswith("onsager/") or (row["harness_key"] == "claude" and model.startswith("gpt-")):
        return "unmatched_gateway_id"
    return "missing_rate"


def unpriced_causes(items):
    counts = defaultdict(int)
    for row in items:
        if row["method"] == "unpriced" and row["total_tokens"]:
            counts[cause(row)] += row["total_tokens"]
    return dict(counts)


def pricing_coverage(items):
    total = token_sum(items)
    breakdown = method_breakdown(items)
    counts = dict.fromkeys(("exact", "proxy", "range", "unpriced"), 0)
    for method, group in breakdown.items():
        counts[method.split(":", 1)[0]] += group["tokens"]

    result = {"total_tokens": total, "by_method": breakdown,
              "unpriced_by_cause": {**dict.fromkeys(CAUSES, 0), **unpriced_causes(items)}}
    counts["priced"] = total - counts["unpriced"]
    for method, tokens in counts.items():
        result[f"{method}_tokens"] = tokens
        result[f"{method}_pct"] = 100 * tokens / total if total else 0.0
    return result


def parse_utc(ts):
    if not isinstance(ts, str) or not ts:
        return None
    try:
        return datetime.fromisoformat(ts.replace("Z", "+00:00")).astimezone(timezone.utc)
    except (ValueError, OverflowError):
        return None


def utc_string(ts):
    return ts.isoformat().replace("+00:00", "Z") if ts is not None else None


def report_label(value):
    if isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", value):
        return value
    return "unknown"


def normalize_host_label(value) -> str | None:
    if not isinstance(value, str):
        return None
    cleaned = "".join(" " if unicodedata.category(ch).startswith("C") else ch for ch in value)
    label = " ".join(cleaned.split())
    if not label or any(ch in label for ch in "/\\@:?#=") or len(label) > 255:
        return None
    return label


def host_label(value) -> str:
    return normalize_host_label(value) or "unknown"


def magpie_endpoint(url):
    endpoint = urlsplit(url)
    if endpoint.scheme != "https" or not endpoint.hostname or endpoint.username is not None:
        raise ValueError
    port = endpoint.port
    origin = (endpoint.scheme, endpoint.hostname, 443 if port is None else port)
    return endpoint, origin


def magpie_connection(endpoint, origin):
    return http.client.HTTPSConnection(endpoint.hostname, origin[2], timeout=15,
                                       context=ssl.create_default_context())


def magpie_json(url, header, *, conn=None, params=None):
    endpoint, origin = magpie_endpoint(url)
    path = endpoint.path or "/"
    if params:
        path += "?" + urlencode(params)
    headers = {header[0]: header[1], "Accept-Encoding": "gzip", "Connection": "keep-alive"}
    owned = conn is None
    if owned:
        conn = magpie_connection(endpoint, origin)
    elif not isinstance(conn, http.client.HTTPSConnection):
        raise ValueError("Magpie requires an HTTPS connection")
    elif (conn.host, conn.port) != origin[1:] or getattr(conn, "_tunnel_host", None) is not None:
        raise ValueError("Magpie connection does not match endpoint origin")
    reused_socket = conn.sock is not None
    try:
        try:
            conn.request("GET", path, headers=headers)
            response = conn.getresponse()
        except (http.client.RemoteDisconnected, BrokenPipeError, ConnectionResetError):
            if not reused_socket:
                raise
            conn.close()
            conn.request("GET", path, headers=headers)
            response = conn.getresponse()

        try:
            with response:
                if response.status != 200:
                    raise ValueError
                raw = response.read(MAGPIE_MAX_BODY_BYTES + 1)
                if len(raw) > MAGPIE_MAX_BODY_BYTES:
                    raise ValueError
                content_length = response.getheader("Content-Length")
                if content_length is not None and not response.chunked:
                    declared_length = content_length.strip()
                    if not re.fullmatch(r"[0-9]+", declared_length) or len(raw) != int(declared_length):
                        raise ValueError
                if response.length not in (None, 0):
                    raise ValueError
                if not response.isclosed():
                    # A bounded read can reach a close-delimited body's EOF without closing it.
                    if response.read(1):
                        raise ValueError
                    if not owned and (response.will_close or (content_length is None and not response.chunked)):
                        conn.close()
                encoding = (response.getheader("Content-Encoding") or "").strip().lower()
        except (OSError, http.client.HTTPException) as exc:
            raise ValueError("Could not read Magpie response body") from exc

        if encoding == "gzip":
            decompressor = zlib.decompressobj(16 + zlib.MAX_WBITS)
            body = decompressor.decompress(raw, MAGPIE_MAX_BODY_BYTES + 1)
            # EOF confirms the trailer was checked within the output limit.
            if (len(body) > MAGPIE_MAX_BODY_BYTES or decompressor.unconsumed_tail
                    or not decompressor.eof or decompressor.unused_data):
                raise ValueError
        elif encoding in ("", "identity"):
            body = raw
        else:
            raise ValueError
        payload = json.loads(body)
    except (http.client.IncompleteRead, zlib.error) as exc:
        if not owned:
            conn.close()
        raise ValueError from exc
    except ValueError:
        if not owned:
            conn.close()
        raise
    finally:
        if owned:
            conn.close()

    return payload


def nonnegative_number(value):
    if type(value) not in (int, float) or not 0 <= value <= sys.float_info.max:
        return None
    return 0.0 if value == 0 else value


def magpie_page(url, header, *, conn=None, include_cost=False, **params):
    payload = magpie_json(url, header, conn=conn, params={"via": "through", **params})
    if not isinstance(payload, dict) or not isinstance(payload.get("rows"), list):
        raise ValueError
    fields = ("t", "provider", "access", "callerKeyName", "agent", "native_session", "session", "response_id")
    rows = []
    for record in payload["rows"]:
        if not isinstance(record, dict) or not parse_utc(record.get("t")):
            raise ValueError
        row = {key: record[key] for key in fields if isinstance(record.get(key), str)}
        if include_cost:
            row["cost"] = nonnegative_number(record.get("cost"))
        row["_raw_digest"] = hashlib.sha256(json.dumps(
            record, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode("utf-8")).hexdigest()
        rows.append(row)
    return {"rows": rows, "total": payload.get("total")}


def magpie_credentials(url, header_file):
    try:
        endpoint, origin = magpie_endpoint(url)
    except ValueError as exc:
        raise ValueError("Magpie URL must be a valid HTTPS endpoint without user information") from exc
    if header_file is None:
        if origin != magpie_endpoint(MAGPIE_URL)[1]:
            raise ValueError("Magpie URL uses a different origin and requires --magpie-header-file")
        header_file = MAGPIE_HEADER_FILE
    try:
        name, value = Path(header_file).expanduser().read_text(encoding="utf-8").strip().split(":", 1)
        value = value.strip()
        if not re.fullmatch(r"[A-Za-z0-9-]+", name) or not re.fullmatch(r"[ -~]+", value):
            raise ValueError
    except (OSError, ValueError) as exc:
        raise ValueError("Magpie header file missing, unreadable, or invalid") from exc
    return endpoint, origin, (name, value)


def read_magpie(today, now, url=MAGPIE_URL, header_file=None, *, disabled=False):
    data = {"rows": [], "probes": {}, "truncated": False, "total": None, "cause": None}
    if today != now.date():
        return {**data, "cause": "magpie period=today does not cover historical date"}
    if disabled:
        return {**data, "cause": "Magpie lookup disabled"}
    try:
        endpoint, origin, (name, value) = magpie_credentials(url, header_file)
    except ValueError as exc:
        return {**data, "cause": str(exc)}

    collapsed_value = " ".join(value.split())
    token = value.split()[-1]
    secrets = {value, collapsed_value}
    if len(token) >= 6:
        secrets.add(token)
    exact_matches = {name, token}

    def sanitize_labels(row):
        for field in ("provider", "callerKeyName"):
            raw = row.get(field)
            if raw is None:
                continue
            label = normalize_host_label(raw)
            if any(candidate in exact_matches or any(secret in candidate for secret in secrets)
                   for candidate in (raw, label) if candidate is not None):
                row.pop(field)
            elif field == "callerKeyName":
                row[field] = label or "unknown"
        return row

    # Keep the first page's total. Calls can arrive during pagination and shift
    # rows across offsets. Trim that overlap to retain the initial day's rows.
    offset = 0
    total_0 = prev_total = None
    collected_digests = []
    conn = None
    try:
        conn = magpie_connection(endpoint, origin)
        for _ in range(MAGPIE_MAX_PAGES):
            page = magpie_page(url, (name, value), conn=conn, period="today",
                               limit=MAGPIE_PAGE_SIZE, offset=offset)
            rows = page["rows"]
            page_total = page.get("total")
            if type(page_total) is not int or page_total < 0:
                raise ValueError
            if total_0 is None:
                total_0 = data["total"] = page_total
            elif page_total < prev_total:
                raise ValueError
            prev_total = page_total
            if offset + len(rows) > page_total or any(parse_utc(row["t"]).date() != today for row in rows):
                raise ValueError

            shift = page_total - total_0
            collected_end = shift + len(collected_digests)
            overlap_lo = max(offset, shift)
            overlap_hi = min(offset + len(rows), collected_end)
            for server_idx in range(overlap_lo, overlap_hi):
                if rows[server_idx - offset]["_raw_digest"] != collected_digests[server_idx - shift]:
                    raise ValueError
            skip = min(len(rows), max(0, collected_end - offset))
            for row in rows[skip:]:
                collected_digests.append(row["_raw_digest"])
                data["rows"].append(sanitize_labels({key: value for key, value in row.items()
                                                      if key != "_raw_digest"}))
            if not rows or len(collected_digests) >= total_0:
                break
            offset = shift + len(collected_digests)

        if total_0 is not None and len(data["rows"]) < total_0:
            data["truncated"] = True
            data["cause"] = "Magpie daily usage rows were truncated"
            return data
        active = {report_label(row.get("provider")) for row in data["rows"]}
        for provider in IDLE_PROBES:
            if provider in active:
                continue
            try:
                rows = magpie_page(url, (name, value), conn=conn, provider=provider, limit=1)["rows"]
                data["probes"][provider] = (sanitize_labels({key: value for key, value in rows[0].items()
                                                               if key != "_raw_digest"}) if rows else None)
            except (OSError, ValueError, http.client.HTTPException):
                # An unavailable probe affects only that route's last call.
                conn.close()
    except (OSError, ValueError, http.client.HTTPException):
        data["rows"].clear()
        data["cause"] = "Magpie daily usage request failed"
    finally:
        if conn is not None:
            conn.close()
    return data


def magpie_openrouter_week(url, header, conn, today):
    start = today - timedelta(days=7)
    costs = []
    offset = 0
    total = None
    for _ in range(MAGPIE_BILLING_MAX_PAGES):
        # Magpie's rolling 7d window can omit the early hours of the first UTC day.
        page = magpie_page(url, header, conn=conn, include_cost=True, period="30d",
                           provider="openrouter", limit=MAGPIE_PAGE_SIZE, offset=offset)
        rows = page["rows"]
        page_total = page["total"]
        if type(page_total) is not int or page_total < offset + len(rows):
            return None
        if total is not None and page_total != total:
            return None
        total = page_total
        for row in rows:
            if (row.get("provider") == "openrouter" and billing_access(row) == "api"
                    and start <= parse_utc(row["t"]).date() < today):
                if row["cost"] is None:
                    return None
                costs.append(row["cost"])
        offset += len(rows)
        if offset == total:
            return {"magpie:openrouter": math.fsum(costs) / 7} if costs else {}
        if not rows:
            break
    return None


def magpie_quota_headroom(payload):
    providers = {"copilot": ("Copilot", "Premium requests"), "kiro": ("Kiro", "Credits"),
                 "codex": ("Codex", "7 days"), "grok": ("Grok", "7 days")}
    data = payload.get("data") if isinstance(payload, dict) else None
    if not isinstance(data, list):
        return []
    selected = {}
    for account in data:
        if not isinstance(account, dict) or account.get("kind") != "subscription":
            continue
        provider = account.get("provider")
        windows = account.get("windows")
        if not isinstance(provider, str) or provider not in providers or not isinstance(windows, list):
            continue
        label, preferred = providers[provider]
        for window in windows:
            if (not isinstance(window, dict) or window.get("unlimited") is True or window.get("text") is True
                    or window.get("lane") == "images"):
                continue
            primary = window.get("name") == preferred
            if provider in selected and (selected[provider][0] or not primary):
                continue
            used = nonnegative_number(window.get("used"))
            remaining = nonnegative_number(window.get("remaining"))
            amount = nonnegative_number(window.get("amount"))
            limit = nonnegative_number(window.get("limit"))
            unit = window.get("unit")
            credit_window = isinstance(unit, str) and unit.strip().lower() == "credits"
            has_credit_totals = credit_window and amount is not None and limit is not None
            if used is None and remaining is None and not has_credit_totals:
                continue
            reset = parse_utc(window.get("resetsAt"))
            if has_credit_totals:
                amount_text = f"{amount:,.2f}".rstrip("0").rstrip(".")
                limit_text = f"{limit:,.2f}".rstrip("0").rstrip(".")
                summary = f"{amount_text} / {limit_text} credits used"
                if used is not None:
                    summary += f" ({used:.1f}%)"
            elif used is not None:
                summary = f"{used:.1f}% used"
                if remaining is not None:
                    summary += f" ({remaining:.1f}% remaining)"
            else:
                summary = f"{remaining:.1f}% remaining"
            if reset:
                summary += f" until {reset:%Y-%m-%d}"
            entry = {"provider": provider, "label": label, "summary": summary,
                     "used_pct": used, "remaining_pct": remaining, "reset_at_utc": utc_string(reset)}
            if credit_window:
                entry.update(credits_used=amount, credits_limit=limit)
            selected[provider] = (primary, entry)
    return [selected[provider][1] for provider in providers if provider in selected]


def read_magpie_billing(today, now, url=MAGPIE_URL, header_file=None, *, quotas_url=None, disabled=False):
    if disabled:
        return None, []
    try:
        endpoint, origin, header = magpie_credentials(url, header_file)
        conn = magpie_connection(endpoint, origin)
    except (OSError, ValueError, http.client.HTTPException):
        return None, []
    openrouter_week = None
    with closing(conn):
        if today == now.date():
            try:
                openrouter_week = magpie_openrouter_week(url, header, conn, today)
            except (OSError, ValueError, OverflowError, http.client.HTTPException):
                conn.close()
        if quotas_url is None:
            quotas_url = endpoint._replace(path="/v1/magpie/quotas", query="", fragment="").geturl()
        try:
            if magpie_endpoint(quotas_url)[1] != origin:
                return openrouter_week, []
            quotas = magpie_quota_headroom(magpie_json(quotas_url, header, conn=conn))
        except (OSError, ValueError, http.client.HTTPException):
            quotas = []
    return openrouter_week, quotas


def analytics_manifest_path(cache=None):
    if cache:
        cache_path = Path(cache).expanduser()
        root = cache_path if cache_path.is_dir() else cache_path.parent
        return root / "analytics-store" / "analytics" / "manifest.json"
    state_home = os.environ.get("XDG_STATE_HOME") or str(Path.home() / ".local" / "state")
    return Path(state_home) / "semon" / "analytics-store" / "analytics" / "manifest.json"


def parse_warehouse_cursor(value, *, is_after=False):
    """Summarize an origin warehouse cursor without retaining its private suffix."""
    if type(value) is int:
        return {"ordinal": value}
    if not isinstance(value, str):
        return None
    ascending = re.match(r"^warehouse-source/(\d+)(?:/|$)", value)
    if ascending:
        return {"ordinal": int(ascending.group(1)), "direction": "ascending"}
    descending = re.match(r"^warehouse-source-desc/(\d+)/(~|\d+)$", value)
    if not descending:
        return None
    through = int(descending.group(1))
    if descending.group(2) == "~":
        return {"ordinal": 0 if is_after else through, "direction": "descending", "through": through}
    inv_pos = int(descending.group(2))
    remaining = (2**63 - 1) - inv_pos
    return {"ordinal": max(0, through - remaining), "direction": "descending", "through": through}


def read_received_status(path):
    try:
        status = json.loads(path.read_text())
    except (OSError, ValueError):
        return []
    raw_entries = status.get("skipped_entries") if isinstance(status, dict) else None
    if not isinstance(raw_entries, list):
        return []
    entries = []
    for entry in raw_entries:
        if not isinstance(entry, dict):
            continue
        origins = entry.get("origins")
        origin_keys = [key for key in origins if isinstance(key, str)
                       and re.fullmatch(r"origin-[0-9a-f]{64}", key)] if isinstance(origins, list) else []
        entries.append({"label": normalize_host_label(entry.get("label")), "origins": origin_keys})
    return entries


def read_analytics_manifest(path):
    """Read report metadata and receiver coverage."""
    summary = {"manifest_mtime_utc": None, "generation": None, "warehouse_cursor_phase": None,
               "origin_cursors": {},
               "skipped_machines_count": 0, "skipped_machines": [], "skipped_entries": []}
    try:
        manifest_path = Path(path)
        entries = read_received_status(manifest_path.with_name("received-status.json"))
        summary.update(skipped_machines_count=len(entries), skipped_entries=entries,
                       skipped_machines=[entry["label"] for entry in entries if entry["label"] is not None])
        payload = json.loads(manifest_path.read_text())
        mtime = datetime.fromtimestamp(manifest_path.stat().st_mtime, timezone.utc)
    except (OSError, ValueError, TypeError):
        return summary
    if not isinstance(payload, dict):
        return summary
    origin_cursors = summary["origin_cursors"]
    checkpoints = payload.get("checkpoints", {})
    if isinstance(checkpoints, dict):
        for key, value in checkpoints.items():
            if not re.fullmatch(r"origin-[A-Za-z0-9_-]+", key):
                continue
            if isinstance(value, str):
                try:
                    value = json.loads(value)
                except ValueError:
                    continue
            cursor = value.get("cursor") if isinstance(value, dict) else None
            if not isinstance(cursor, dict):
                continue
            phase = cursor.get("phase")
            if phase not in ("inventory", "incremental", "replay", "warehouse_delta"):
                continue
            after = parse_warehouse_cursor(cursor.get("after"), is_after=True)
            through = parse_warehouse_cursor(cursor.get("through"))
            after_ordinal = after["ordinal"] if after else None
            through_ordinal = through["ordinal"] if through else None
            backfill_pct = None
            if phase == "inventory" and through_ordinal:
                completed = after_ordinal
                if completed is not None:
                    backfill_pct = max(0, min(99, math.floor(100.0 * completed / through_ordinal)))
            snapshot = cursor.get("snapshot")
            origin_cursors[key] = {
                "phase": phase,
                "snapshot": snapshot if isinstance(snapshot, int) and not isinstance(snapshot, bool) else None,
                "after_ordinal": after_ordinal,
                "through_ordinal": through_ordinal,
                "backfill_pct": backfill_pct,
            }
    inventory = [cursor for cursor in origin_cursors.values() if cursor["phase"] == "inventory"]
    cursor_summary = min(inventory, key=lambda cursor: (
        cursor["backfill_pct"] if cursor["backfill_pct"] is not None else -1
    )) if inventory else next(iter(origin_cursors.values()), None)
    generation = payload.get("generation")
    if not isinstance(generation, int) or isinstance(generation, bool):
        generation = None
    return {**summary, "manifest_mtime_utc": utc_string(mtime), "generation": generation,
            "warehouse_cursor_phase": cursor_summary}


def source_freshness(source_row, manifest, now, threshold_minutes=DEFAULT_STALE_THRESHOLD_MINUTES):
    source_row = source_row or {}
    manifest = manifest or {"manifest_mtime_utc": None, "generation": None,
                            "warehouse_cursor_phase": None}
    antigravity_turn = source_row.get("antigravity_latest_turn_utc")
    antigravity_transcript = source_row.get("antigravity_latest_transcript_step_utc")
    anti_candidates = [ts for ts in (antigravity_turn, antigravity_transcript) if ts]
    anti_latest = max(anti_candidates, key=parse_utc) if anti_candidates else None
    materialized = source_row.get("t3_materialized_at_utc")
    t3_latest_run = source_row.get("t3_latest_run_at_utc")
    timestamps = {
        "claude": source_row.get("claude_last_ingest_utc"),
        "codex": source_row.get("codex_last_ingest_utc"),
        "antigravity": anti_latest,
        "kiro": source_row.get("kiro_last_ingest_utc"),
        "t3": materialized or t3_latest_run,
    }
    manifest_time = parse_utc(manifest.get("manifest_mtime_utc"))
    manifest_age = (now - manifest_time).total_seconds() / 60 if manifest_time else None
    cursor = manifest.get("warehouse_cursor_phase")
    threshold_text = (f">{threshold_minutes / 60:g}h" if threshold_minutes % 60 == 0
                      else f">{threshold_minutes:g}m")
    count = source_row.get("antigravity_transcript_step_count") or 0
    result = {}
    stale_sources = []
    for name in SOURCE_NAMES:
        stamp = timestamps[name]
        observed = parse_utc(stamp)
        age = max(0.0, (now - observed).total_seconds() / 60) if observed else None
        status = "missing" if observed is None else "stale" if age > threshold_minutes else "fresh"
        cause = None
        if status == "missing":
            cause = "no ingested rows in analytics store"
        elif status == "stale" and name in ("claude", "codex", "kiro"):
            if cursor and cursor.get("phase") == "inventory":
                after, through = cursor.get("after_ordinal"), cursor.get("through_ordinal")
                cause = (f"warehouse full inventory sweep in progress ({after}/{through}); newer sessions not yet reached"
                         if after is not None and through is not None else
                         "warehouse full inventory sweep in progress")
            elif manifest_age is not None and manifest_age > threshold_minutes:
                cause = f"analytics store not republished in {threshold_text} (last publish {manifest_time:%H:%MZ})"
            elif manifest_age is not None:
                cause = (f"warehouse materialized recently ({manifest_time:%H:%MZ}); no newer "
                         f"{name.title()} steps recorded ({threshold_text} since last activity)")
            else:
                cause = f"latest recorded step is {threshold_text} old (cause unknown; manifest unavailable)"
        elif status == "stale" and name == "antigravity":
            t3_run = parse_utc(t3_latest_run)
            if count == 0 and (t3_run and (not observed or t3_run > observed) or age > threshold_minutes):
                cause = "no Antigravity transcript steps ingested (semon-antigravity materializer failing or paused)"
            elif t3_run and observed and (t3_run - observed).total_seconds() > 3600:
                cause = "Antigravity ingest behind recent T3 activity (check semon-antigravity.service)"
            else:
                cause = f"no Antigravity runs ingested in {threshold_text} (check semon-antigravity.service or no recent runs)"
        elif status == "stale" and name == "t3":
            cause = (f"T3 telemetry materialized_at is {threshold_text} old (check semon-t3-telemetry.service)"
                     if materialized else
                     f"T3 telemetry has no materialized_at timestamp and latest_run_at is {threshold_text} old "
                     "(check semon-t3-telemetry.service)")
        if status == "stale":
            stale_sources.append(name)
        result[name] = {"last_ingest_utc": utc_string(observed), "age_minutes": age,
                        "status": status, "cause": cause}
    backfill_pct = None
    window_causes = []
    if cursor and cursor.get("phase") == "inventory":
        backfill_pct = cursor.get("backfill_pct")
        window_causes.append("backfill progress unknown" if backfill_pct is None else
                             f"backfill {backfill_pct}% done")
    skipped_count = manifest.get("skipped_machines_count", 0)
    today_label = None
    if skipped_count:
        skipped_cause = f"{skipped_count} machine(s) skipped"
        today_label = f"partial: {skipped_cause}"
        window_causes.append(skipped_cause)
    window_label = "partial: " + "; ".join(window_causes) if window_causes else None
    return {"sources": result, "stale_threshold_minutes": threshold_minutes,
            "backfill_pct": backfill_pct, "window_coverage_label": window_label,
            "today_coverage_label": today_label, "skipped_machines_count": skipped_count,
            "skipped_machines": manifest.get("skipped_machines", []),
            "stale_sources": stale_sources, "as_of_utc": utc_string(now),
            "manifest_mtime_utc": manifest.get("manifest_mtime_utc"),
            "generation": manifest.get("generation"),
            "warehouse_cursor_phase": cursor}


def inventory_cause(cursor):
    pct = cursor.get("backfill_pct")
    return "inventory backfill progress unknown" if pct is None else f"inventory backfill {pct}% done"


def newest(timestamps):
    return max((stamp for stamp in timestamps if stamp is not None), default=None)


def age_minutes(stamp, now):
    return max(0.0, (now - stamp).total_seconds() / 60) if stamp else None


def gateway_harness(row):
    if row.get("agent") in METERED_HARNESSES:
        return row["agent"]
    response_id = row.get("response_id")
    response_id = response_id if isinstance(response_id, str) else ""
    provider = row.get("provider")
    if response_id.startswith("resp_"):
        return "codex"
    if response_id.startswith("msg_"):
        return "claude"
    if provider in ("codex", "openai"):
        return "codex"
    if provider in ("claude", "anthropic", "kiro"):
        return "claude"
    return None


def billing_access(row):
    return row.get("access") if row.get("access") in ("subscription", "api") else "unknown"


def fallback_origin(machines, local_host):
    if local_host is not None:
        return None, local_host
    if len(machines) == 1:
        key, host, *_ = machines[0]
        return key, host
    return None, None


def antigravity_origins(machines):
    return [(key, host_label(host), stamp)
            for key, host, _, _, *antigravity in machines
            for stamp in antigravity if stamp is not None]


def host_harness_freshness(machines, cursors, sources, gateway_calls, magpie_cause, today, now, threshold,
                           *, skipped_machine_keys, skipped_without_machine, skipped_label_conflicts,
                           fallback, t3_sources):
    day_start = midnight(today)
    name_counts = defaultdict(int)
    for _, host, *_ in machines:
        name_counts[host] += 1
    inputs = [(key, host, harness, parse_utc(stamp), key in skipped_machine_keys)
              for key, host, *stamps in machines
              for harness, stamp in zip(METERED_HARNESSES, stamps)]
    inputs.extend((None, label, harness, None, True)
                  for label in skipped_without_machine for harness in METERED_HARNESSES)
    fallback_key, fallback_host, fallback_skipped = fallback
    fallback_host = fallback_host or "unknown"
    antigravity = antigravity_origins(machines)
    if antigravity:
        inputs.extend((key, host, "antigravity", parse_utc(stamp), key in skipped_machine_keys)
                      for key, host, stamp in antigravity)
    else:
        inputs.append((fallback_key, fallback_host, "antigravity",
                       parse_utc(sources["antigravity"]["last_ingest_utc"]), fallback_skipped))
    if t3_sources:
        # T3 machine keys are hostnames from independent SQLite ingestion.
        inputs.extend((None, host_label(host), "t3", parse_utc(materialized or run), False)
                      for host, materialized, run in t3_sources)
    else:
        inputs.append((None, fallback_host, "t3", parse_utc(sources["t3"]["last_ingest_utc"]), False))
    result = []
    for machine_key, host, harness, stamp, is_skipped in sorted(
            inputs, key=lambda item: (item[1], item[0] or "", item[2])):
        age = age_minutes(stamp, now)
        cursor = cursors.get(machine_key, {}) if machine_key is not None else {}
        calls = gateway_calls.get((host, harness), [])
        latest = newest(calls)
        newer_calls = [call for call in calls if stamp is None or call > stamp]
        unknown_calls = gateway_calls.get((host, None), []) if harness in METERED_HARNESSES else []
        newer_unknown = [call for call in unknown_calls if stamp is None or call > stamp]
        if is_skipped:
            status, cause = "coverage_unknown", "machine was skipped in warehouse materialization"
        # Ingest within the freshness threshold is sufficient across UTC midnight and
        # regardless of Magpie coverage or calls awaiting hourly materialization.
        # With older or missing ingest, use Magpie and its flush grace for metered harnesses.
        elif stamp is not None and age <= threshold:
            status, cause = "fresh", "recent warehouse ingest"
            if cursor.get("phase") == "inventory":
                cause += f"; {inventory_cause(cursor)}"
        elif cursor.get("phase") == "inventory":
            status, cause = "coverage_unknown", inventory_cause(cursor)
        elif name_counts[host] > 1 and harness in METERED_HARNESSES:
            status, cause = "coverage_unknown", (
                "multiple machine origins share display_name; callerKeyName is ambiguous")
        elif host in skipped_label_conflicts and harness in METERED_HARNESSES:
            status, cause = "coverage_unknown", (
                "a skipped enrollment shares display_name; callerKeyName is ambiguous")
        elif stamp is None and harness not in METERED_HARNESSES:
            status, cause = "coverage_unknown", "no ingested rows for this harness"
        elif harness not in METERED_HARNESSES:
            status, cause = "stale", sources[harness]["cause"] or "last warehouse ingest exceeds the freshness threshold"
        elif magpie_cause:
            status, cause = "coverage_unknown", magpie_cause
        elif any(now - call > FLUSH_GRACE for call in newer_calls):
            lag = (latest - stamp).total_seconds() / 60 if stamp and latest else None
            status, cause = "stale", (f"gateway calls lead warehouse ingest by up to {lag:.0f}m" if lag is not None
                                       else "gateway calls are missing from warehouse ingest")
        elif any(now - call > FLUSH_GRACE for call in newer_unknown):
            status, cause = "coverage_unknown", "newer gateway calls lack harness identity"
        elif newer_calls or newer_unknown:
            if stamp is not None and stamp >= day_start:
                status, cause = "fresh", "latest gateway call is within the 10m flush grace"
            else:
                status, cause = "coverage_unknown", "last warehouse ingest predates today's Magpie window"
        elif stamp is not None and stamp >= day_start:
            status, cause = "quiet", "no newer gateway calls since last ingest"
        else:
            status, cause = "coverage_unknown", "last warehouse ingest predates today's Magpie window"
        entry = {"host": host, "harness": harness, "last_ingest_utc": utc_string(stamp),
                 "age_minutes": age, "status": status, "cause": cause}
        if machine_key is not None or (is_skipped and harness in METERED_HARNESSES):
            entry["machine_key"] = machine_key
        result.append(entry)
    return result


def route_freshness(routes, probes, magpie_cause, anti_calls, anti_last, anti_hosts, today, now, threshold):
    result = []
    for provider in sorted(set(TRACKED_PROVIDERS) | routes.keys()):
        calls = routes.get(provider, [])
        evidence = calls or ([probes[provider]] if probes.get(provider) else [])
        latest, stamp = max(((parse_utc(row["t"]), row["t"]) for row in evidence), default=(None, None))
        age = age_minutes(latest, now)
        access = {billing_access(row) for row in evidence}
        calls_today = None if magpie_cause else len(calls)
        if magpie_cause:
            status, cause = "coverage_unknown", magpie_cause
        elif not calls and provider in IDLE_PROBES and provider not in probes:
            status, cause = "coverage_unknown", "Magpie last-call probe failed"
        elif not calls and latest and latest.date() == today:
            status = "fresh" if age <= threshold else "coverage_unknown"
            calls_today = None
            cause = "gateway call landed on target date after daily pagination; count unknown"
        elif not calls:
            status, cause = "quiet", "no gateway calls today"
        elif age <= threshold:
            status, cause = "fresh", "recent gateway activity"
        else:
            status, cause = "stale", "last gateway call today exceeds the freshness threshold"
        result.append({"route": f"magpie:{provider}", "access": next(iter(access), "unknown")
                       if len(access) <= 1 else "mixed",
                       "hosts": sorted({host_label(row.get("callerKeyName")) for row in evidence}),
                       "last_call_utc": utc_string(latest),
                       "age_minutes": age, "calls_today": calls_today,
                       "status": status, "cause": cause})
    anti_age = age_minutes(anti_last, now)
    if anti_age is None:
        status, cause = "coverage_unknown", "no recorded Antigravity turns"
    elif not anti_calls:
        status, cause = "quiet", "no recorded Antigravity turns on the report date"
    elif anti_age <= threshold:
        status, cause = "fresh", "recent Antigravity turn"
    else:
        status, cause = "stale", "last Antigravity turn exceeds the freshness threshold"
    result.insert(0, {"route": "google_ultra", "access": "subscription", "hosts": anti_hosts,
                      "last_call_utc": utc_string(anti_last), "age_minutes": anti_age, "calls_today": anti_calls,
                      "status": status, "cause": cause})
    return result


def day_attribution(steps, anti, anti_last, machines, local_host, manifest, sources, magpie,
                    today, now, threshold, *, step_coverage_cause=None, t3_sources=None):
    manifest = manifest or {}
    cursors = manifest.get("origin_cursors", {})
    skipped_entries = manifest.get("skipped_entries", [])
    skipped_machine_keys = {origin for entry in skipped_entries for origin in entry["origins"]}
    raw_machine_hosts = {key: host for key, host, *_ in machines}
    for step in steps:
        if step.get("machine_key") is not None:
            raw_machine_hosts.setdefault(step["machine_key"], step.get("host"))
    known_labels = {value for key, host in raw_machine_hosts.items()
                    for value in (key, normalize_host_label(host))}
    skipped_without_machine = {
        label for entry in skipped_entries
        if raw_machine_hosts.keys().isdisjoint(entry["origins"])
        if (label := normalize_host_label(entry["label"])) is not None and label not in known_labels
    }
    fallback_key, raw_fallback_host = fallback_origin(machines, local_host)
    fallback_skipped = (fallback_key in skipped_machine_keys if fallback_key is not None
                        else normalize_host_label(raw_fallback_host) in skipped_without_machine)
    fallback_host = (host_label(raw_fallback_host)
                     if raw_fallback_host is not None or fallback_key is not None else None)
    machines = [(key, host_label(host), *stamps) for key, host, *stamps in machines]
    anti_machine_hosts = {host for _, host, _ in antigravity_origins(machines)}
    host_cursors = {key: cursors.get(key, {}) for key, host, *_ in machines}
    host_machine_keys = defaultdict(list)
    machine_hosts = {key: host_label(host) for key, host in raw_machine_hosts.items()}
    for key, host in machine_hosts.items():
        host_machine_keys[host].append(key)
    skipped_label_conflicts = {
        label for entry in skipped_entries
        if (label := host_label(entry["label"])) in host_machine_keys
        if not entry["origins"] or any(origin not in host_machine_keys[label] for origin in entry["origins"])
    }
    magpie_cause = magpie["cause"] or (
        "Magpie daily usage rows were truncated" if magpie.get("truncated") else None
    )
    reconciliation_cause = step_coverage_cause or magpie_cause
    gateway_counts = defaultdict(lambda: dict(gateway_harness_calls=0, gateway_non_harness_calls=0))
    warehouse_counts = defaultdict(lambda: dict(harness_calls=0, matched_calls=0, cross_host_matches=0))
    gateway_routes = defaultdict(list)
    native, alternate = {}, {}
    gateway_harnesses, unjoinable_harnesses = set(), set()
    recent_calls = defaultdict(set)
    overdue_calls = defaultdict(set)
    caller_key_matches = defaultdict(int)
    gateway_calls = defaultdict(dict)
    for idx, row in enumerate(magpie["rows"]):
        provider = report_label(row.get("provider"))
        host = host_label(row.get("callerKeyName"))
        response_id = row.get("response_id")
        harness = gateway_harness(row)
        has_native_identity = row.get("native_session") and response_id
        if provider == "typesafe" or not (provider in HARNESS_PROVIDERS or harness or has_native_identity):
            gateway_counts[host]["gateway_non_harness_calls"] += 1
            continue
        possible_harnesses = METERED_HARNESSES if harness is None else (harness,)
        gateway_harnesses.update(possible_harnesses)
        gateway_counts[host]["gateway_harness_calls"] += 1
        gateway_routes[provider].append(row)
        stamp = parse_utc(row["t"])
        key = (host, harness)
        gateway_calls[key][idx] = stamp
        if now - stamp <= FLUSH_GRACE:
            recent_calls[host].add(idx)
        else:
            overdue_calls[host].add(idx)
        if magpie_cause:
            continue
        sessions = [(index, session) for index, session in
                    ((native, row.get("native_session")), (alternate, row.get("session")))
                    if isinstance(session, str) and session.strip()]
        if not sessions or not isinstance(response_id, str) or not response_id.strip():
            unjoinable_harnesses.update(possible_harnesses)
            continue
        for index, session in sessions:
            key = (session, response_id)
            index[key] = None if key in index else idx

    step_candidates = []
    gateway_match_count = defaultdict(int)
    for step in steps:
        response = unquote((step.get("step_uid") or "").rsplit("/", 1)[-1])
        session = step.get("native_session_id")
        key = (session if isinstance(session, str) else None, response)
        # Preserve native identity precedence, including when that key is ambiguous.
        index = native if key in native else alternate
        idx = index.get(key)
        cause = "multiple gateway rows share a session and response ID" if idx is None and key in index else None
        if idx is None and not cause and not magpie_cause:
            harness = step["harness_key"]
            if harness in unjoinable_harnesses:
                cause = "gateway rows lack session or response ID needed for route attribution"
            elif harness in gateway_harnesses and (
                not isinstance(session, str) or not session.strip() or not response.strip()
            ):
                cause = "warehouse step lacks session or response ID needed for route attribution"
        step_candidates.append((idx, cause))
        if idx is not None:
            gateway_match_count[idx] += 1

    billed = defaultdict(list)
    ambiguous_origins = {}
    for step, (idx, match_cause) in zip(steps, step_candidates):
        machine_key = step.get("machine_key")
        host = machine_hosts.get(machine_key, host_label(step.get("host")))
        keys = host_machine_keys[host]
        if machine_key is None and len(keys) == 1:
            machine_key = keys[0]
        origin = machine_key if machine_key is not None else (host,)
        counts = warehouse_counts[origin]
        counts["harness_calls"] += 1
        if idx is not None and gateway_match_count[idx] > 1:
            match_cause = "ambiguous gateway match across multiple warehouse steps/origins"
        if match_cause:
            ambiguous_origins.setdefault(origin, match_cause)
        if idx is None or match_cause:
            prefix = "unmatched" if magpie_cause or match_cause else "direct"
            route, access = f"{prefix}:{step['harness_key']}", "unknown"
        else:
            call = magpie["rows"][idx]
            route, access = "magpie:" + report_label(call.get("provider")), billing_access(call)
            counts["matched_calls"] += 1
            caller = host_label(call.get("callerKeyName"))
            recent_calls[caller].discard(idx)
            overdue_calls[caller].discard(idx)
            harness = gateway_harness(call)
            if caller != host or harness is None:
                stamp = gateway_calls[(caller, harness)].pop(idx)
                if caller == host:
                    gateway_calls[(host, step["harness_key"])][idx] = stamp
            if caller != host:
                counts["cross_host_matches"] += 1
                caller_key_matches[caller] += 1
        billed[(route, access)].append((host, step))
    if anti and not step_coverage_cause:
        anti_fallback = next(iter(anti_machine_hosts)) if len(anti_machine_hosts) == 1 else fallback_host or "unknown"
        billed[("google_ultra", "subscription")] = [
            (host_label(row["host"]) if row.get("host") else anti_fallback, row) for row in anti
        ]

    by_route = []
    for (route, access), records in billed.items():
        rows = [row for _, row in records]
        by_route.append({"route": route, "access": access, "calls": sum(row.get("calls", 1) for row in rows),
                         "tokens": token_sum(rows), **cost_fields(rows), "by_method": method_breakdown(rows),
                         "hosts": sorted({host for host, _ in records})})
    by_route.sort(key=lambda row: (-(row["usd_est"] or 0), row["route"], row["access"]))

    by_host = {}
    unknown_warehouse_counts = dict(harness_calls=None, matched_calls=None, cross_host_matches=0)
    host_labels = host_machine_keys.keys() | gateway_counts.keys()
    reserved_labels = host_labels | skipped_without_machine | skipped_machine_keys | {
        host_label(row.get("callerKeyName")) for row in magpie["probes"].values() if row is not None
    }
    for host in sorted(host_labels):
        machine_keys = host_machine_keys[host]
        ambiguous_label = len(machine_keys) > 1 or host in skipped_label_conflicts
        if ambiguous_label:
            for key in sorted(machine_keys):
                base = label = f"{host} ({key})"
                suffix = 2
                while label in reserved_labels or label in by_host:
                    label = f"{base} #{suffix}"
                    suffix += 1
                by_host[label] = {
                    **warehouse_counts[key], "host": host, "machine_key": key,
                    "gateway_harness_calls": None, "gateway_non_harness_calls": None,
                }
        if len(machine_keys) == 1 and not ambiguous_label:
            key = machine_keys[0]
            by_host[host] = {**warehouse_counts[key], **gateway_counts[host], "host": host, "machine_key": key}
        elif host in gateway_counts or (host,) in warehouse_counts:
            # A caller key with an ambiguous display label cannot be assigned to an origin.
            by_host[host] = {
                **warehouse_counts.get((host,), unknown_warehouse_counts), **gateway_counts[host], "host": host,
            }

    for host in skipped_without_machine:
        by_host.setdefault(host, {
            **warehouse_counts.get((host,), unknown_warehouse_counts), **gateway_counts[host], "host": host,
        })

    for label, counts in by_host.items():
        host = counts["host"]
        machine_key = counts.get("machine_key")
        is_skipped = (machine_key in skipped_machine_keys if machine_key is not None
                      else host in skipped_without_machine)
        match_cause = ambiguous_origins.get(machine_key if machine_key is not None else (host,))
        if step_coverage_cause or is_skipped:
            counts.update(harness_calls=None, matched_calls=None, unmatched_harness_calls=None)
        if magpie_cause:
            counts.update(gateway_harness_calls=None, gateway_non_harness_calls=None,
                          matched_calls=None, unmatched_harness_calls=None)
        gateway_harness_calls = counts["gateway_harness_calls"]
        warehouse_calls = counts["harness_calls"]
        ambiguous_label = len(host_machine_keys[host]) > 1 or host in skipped_label_conflicts
        gap = (gateway_harness_calls - warehouse_calls
               if machine_key is not None and not (ambiguous_label or match_cause)
               and gateway_harness_calls is not None and warehouse_calls is not None else None)
        cursor = host_cursors.get(machine_key, {})
        overdue = len(overdue_calls[host])
        if is_skipped:
            status, cause = "coverage_unknown", "machine was skipped in warehouse materialization"
        elif match_cause:
            status, cause = "coverage_unknown", match_cause
        elif ambiguous_label:
            shared_label = ("multiple machine origins share display_name" if len(host_machine_keys[host]) > 1
                            else "a skipped enrollment shares display_name")
            status, cause = "coverage_unknown", f"{shared_label}; caller-key reconciliation is ambiguous"
        elif reconciliation_cause:
            status, cause = "coverage_unknown", reconciliation_cause
        elif machine_key is None:
            status, cause = "coverage_unknown", "warehouse coverage is unavailable for this host"
        elif cursor.get("phase") == "inventory":
            status, cause = "backfill_in_progress", inventory_cause(cursor)
            if overdue:
                cause += f"; {overdue} unmatched gateway calls exceed the 10m flush grace"
        elif gap is None:
            status, cause = "coverage_unknown", "gateway or warehouse coverage is unavailable for this host"
        elif not gap and not overdue:
            status, cause = "ok", "gateway and warehouse harness counts agree"
        elif not gap:
            status, cause = "gap", f"{overdue} unmatched gateway calls exceed the 10m flush grace"
        elif 0 < gap <= len(recent_calls[host]) and not overdue:
            status, cause = "ok", "gateway surplus fits unmatched calls within the 10m flush grace"
        else:
            direction = "more" if gap > 0 else "fewer"
            status, cause = "gap", f"gateway counted {abs(gap)} {direction} harness calls than the warehouse"
            if 0 < gap <= len(recent_calls[host]) and overdue:
                cause += f"; {overdue} unmatched gateway calls exceed the 10m flush grace"
        if counts["cross_host_matches"]:
            cause += f". {counts['cross_host_matches']} matched requests used a different caller key"
        if label == host and caller_key_matches[host]:
            cause += f". {caller_key_matches[host]} gateway calls matched another host's warehouse sessions"
        unmatched = (counts["harness_calls"] - counts["matched_calls"]
                     if counts["harness_calls"] is not None and counts["matched_calls"] is not None else None)
        counts.update(gap_calls=gap, unmatched_harness_calls=unmatched,
                      status=status, cause=cause)

    harnesses = host_harness_freshness(machines, host_cursors, sources,
                                       {key: calls.values() for key, calls in gateway_calls.items()},
                                       reconciliation_cause, today, now, threshold,
                                       skipped_machine_keys=skipped_machine_keys,
                                       skipped_without_machine=skipped_without_machine,
                                       skipped_label_conflicts=skipped_label_conflicts,
                                       fallback=(fallback_key, fallback_host, fallback_skipped), t3_sources=t3_sources)
    anti_hosts = sorted({host_label(row["host"]) for row in anti if row.get("host")} or anti_machine_hosts)
    if not anti_hosts and fallback_host is not None:
        anti_hosts = [fallback_host]
    routes = route_freshness(gateway_routes, magpie["probes"], magpie_cause,
                             sum(row.get("calls", 1) for row in anti), anti_last, anti_hosts, today, now, threshold)
    reconciliation = {"truncated": magpie["truncated"], "status": "coverage_unknown" if reconciliation_cause
                      else "available", "cause": reconciliation_cause, "by_host": dict(sorted(by_host.items()))}
    today_api_routes = None
    if not reconciliation_cause:
        today_api_routes = {"magpie:" + provider for provider, calls in gateway_routes.items()
                            if any(billing_access(call) == "api" for call in calls)}
    return by_route, reconciliation, harnesses, routes, today_api_routes


def midnight(day):
    return datetime(day.year, day.month, day.day, tzinfo=timezone.utc)


def elapsed_fraction(ts, day):
    observed = parse_utc(ts)
    if observed is None or observed.date() != day:
        return None
    seconds = (observed - midnight(day)).total_seconds()
    return min(1.0, seconds / 86400) if seconds >= 600 else None


def usd(value, *, digits=2):
    return f"${value:,.{digits}f}" if value is not None else "unavailable"


def usd_estimate(fields):
    amount = usd(fields["usd_est"])
    if "usd_range" in fields:
        low, high = fields["usd_range"]
        return f"{amount} midpoint [{usd(low)}, {usd(high)}]"
    return amount


def project_eod(ts, fraction, today_steps, today_all, week_steps, week_all):
    today_non_kiro = [row for row in today_steps if not row["cache_unknown"]]
    week_non_kiro = [row for row in week_steps if not row["cache_unknown"]]
    # Keep the direct-rate projection separate from gateway and digest proxies.
    today_exact = cost_fields(row for row in today_non_kiro if row["method"] == "exact")["usd_est"]
    week_exact_daily = cost_fields(
        (row for row in week_non_kiro if row["method"] == "exact"), 7)["usd_est"]
    exact_projected = divide(today_exact, fraction)
    exact_ratio = divide(exact_projected, week_exact_daily)

    non_kiro_projected = cost_fields(today_non_kiro, fraction)["usd_est"]
    non_kiro_daily = cost_fields(week_non_kiro, 7)["usd_est"]
    non_kiro_ratio = divide(non_kiro_projected, non_kiro_daily)
    combined_projected = cost_fields(
        (row for row in today_all if not row.get("cache_unknown")), fraction)["usd_est"]
    combined_daily = cost_fields((row for row in week_all if not row.get("cache_unknown")), 7)["usd_est"]

    today_kiro = [row for row in today_steps if row["cache_unknown"]]
    week_kiro = [row for row in week_steps if row["cache_unknown"]]
    kiro_by_day = defaultdict(list)
    for row in week_kiro + today_kiro:
        kiro_by_day[row["date_key"]].append(row)
    kiro_today = cost_fields(today_kiro) if today_kiro else {"usd_est": 0.0, "usd_range": [0.0, 0.0]}
    kiro_daily = cost_fields(week_kiro, 7) if week_kiro else {"usd_est": 0.0, "usd_range": [0.0, 0.0]}

    note = "End-of-day projection needs activity (step or Antigravity turn) at or after 00:10 UTC on the target date."
    if fraction is not None:
        note = (f"At {parse_utc(ts):%H:%M}Z ({fraction:.1%} of day), steps with exact prices project to "
                f"{usd(exact_projected)} vs {usd(week_exact_daily)}/day 7d baseline")
        if exact_ratio is not None:
            note += f" ({exact_ratio:.2f}×)"
        note += (f" · All non-Kiro steps incl. gateway proxies {usd(non_kiro_projected)} "
                 f"vs {usd(non_kiro_daily)}/day")
        if non_kiro_ratio is not None:
            note += f" ({non_kiro_ratio:.2f}×)"
        note += f" · Combined non-Kiro list-equivalent {usd(combined_projected)}."
    return {
        "elapsed_day_fraction": fraction,
        "baseline_basis": "fact_step_exact_non_kiro",
        "fact_step_projected_eod_usd_est": exact_projected,
        "fact_step_exact_prev_7d_daily_usd": week_exact_daily,
        "fact_step_projected_vs_7d_ratio": exact_ratio,
        "fact_step_non_kiro_projected_eod_usd_est": non_kiro_projected,
        "fact_step_non_kiro_prev_7d_daily_usd": non_kiro_daily,
        "fact_step_non_kiro_vs_7d_ratio": non_kiro_ratio,
        "combined_list_projected_eod_usd_est": combined_projected,
        "combined_projected_vs_7d_ratio": divide(combined_projected, combined_daily),
        "projected_eod_tokens": divide(token_sum(today_all), fraction),
        "kiro_range": {
            "today_tokens": token_sum(today_kiro),
            "today_usd_midpoint": kiro_today["usd_est"],
            "today_usd_range": kiro_today.get("usd_range"),
            "prev_7d_daily_tokens": token_sum(week_kiro) / 7,
            "prev_7d_daily_usd_midpoint": kiro_daily["usd_est"],
            "prev_7d_daily_usd_range": kiro_daily.get("usd_range"),
            "by_day": {
                datetime.strptime(str(day), "%Y%m%d").date().isoformat(): cost_fields(rows)
                for day, rows in sorted(kiro_by_day.items())
            },
            "excluded_from_ratio": True,
            "note": ("Kiro/Magpie cache_unknown range (status-only); excluded from headline ratio "
                     "so today and prior 7d compare the same sources."),
        },
        "note": note,
    }


def antigravity_views(today, fraction, monthly, mtd_tokens, anti, previous_anti, steps, combined):
    days = monthrange(today.year, today.month)[1]
    daily = monthly / days
    accrued = daily * fraction if fraction is not None else None
    mtd_cost = daily * (today.day - 1 + fraction) if fraction is not None else None
    headline = {"usd_est": (steps["usd_est"] or 0.0) + accrued if accrued is not None else None}
    if "usd_range" in steps and accrued is not None:
        headline["usd_range"] = [bound + accrued for bound in steps["usd_range"]]
    return {
        "list_equivalent": {
            "today": {**cost_fields(anti), "by_method": method_breakdown(anti)},
            "prev_7d_daily_avg": {**cost_fields(previous_anti, 7),
                                  "by_method": method_breakdown(previous_anti, 7)},
            "cause": "Gemini API rates value the tokens consumed. The plan allocation is shown separately.",
        },
        "plan_amortized": {
            "plan_name": "Google AI Ultra", "monthly_plan_usd": monthly, "basis": "owner-stated, approx",
            "method": "plan-amortized", "daily_prorated_usd": daily, "today_prorated_usd": accrued,
            "usd_per_1m_tokens_mtd": divide(mtd_cost, mtd_tokens / MILLION),
            "mtd_tokens": mtd_tokens,
            "cause": f"The {usd(monthly)}/mo Google AI Ultra plan absorbs the Antigravity list-equivalent usage.",
        },
        "digest_headline_view": {
            "method": "fact-step-list-plus-antigravity-plan",
            "cause": "Step list estimates plus today's Antigravity plan allocation.",
            "today_cash_burn": headline, "today_fact_step": steps,
            "today_combined_list_equivalent": combined,
        },
    }


def metered_cash(by_route, today_api_routes, openrouter_week):
    api_routes = dict.fromkeys(today_api_routes or ())
    api_routes.update((row["route"], nonnegative_number(row["usd_est"]))
                      for row in by_route if row["access"] == "api")
    week_routes = openrouter_week or {}
    routes = [
        {"route": route, "today_usd": api_routes.get(route, 0.0) if today_api_routes is not None else None,
         "prev_7d_daily_avg_usd": (week_routes.get(route, 0.0)
                                  if openrouter_week is not None and route == "magpie:openrouter" else None)}
        for route in sorted(api_routes.keys() | week_routes.keys())
    ]
    costs = [cost for cost in api_routes.values() if cost is not None]
    today_usd = None
    if today_api_routes is not None and len(costs) == len(api_routes):
        today_usd = round(math.fsum(costs), 12)
    week_usd = week_routes.get("magpie:openrouter", 0.0) if openrouter_week is not None else None
    return {"today_usd": today_usd, "prev_7d_daily_avg_usd": week_usd, "routes": routes}


def subscription_step_values(steps, divisor):
    groups = defaultdict(list)
    for row in steps:
        if row["cache_unknown"]:
            continue
        if row["harness_key"] == "codex" or "codex/" in row["model_key"]:
            groups["codex"].append(row)
        elif row["harness_key"] == "claude":
            groups["copilot"].append(row)
    return {route: cost_fields(rows, divisor)["usd_est"] for route, rows in groups.items()}


def billing_headline(by_route, today_api_routes, openrouter_week, plan, anti_values, today_steps, week_steps, kiro):
    def point(route, label, today, previous):
        return {"route": route, "label": label, "kind": "point", "today_usd": nonnegative_number(today),
                "prev_7d_daily_avg_usd": nonnegative_number(previous)}

    plans = [{"provider": "google_ai_ultra", "label": plan["plan_name"], "monthly_usd": plan["monthly_plan_usd"],
              "daily_amortized_usd": plan["daily_prorated_usd"], "status": "recorded"}]
    for provider, label in (("copilot", "Copilot"), ("kiro", "Kiro"), ("codex", "Codex")):
        plans.append({"provider": provider, "label": label, "monthly_usd": None, "daily_amortized_usd": None,
                      "status": "price_not_recorded"})

    subscription_routes = {row["route"].removeprefix("magpie:"): row for row in by_route
                           if row["access"] == "subscription" and row["route"].startswith("magpie:")}
    today_values = ({route: row["usd_est"] for route, row in subscription_routes.items()}
                    if today_api_routes is not None else subscription_step_values(today_steps, 1))
    week_values = subscription_step_values(week_steps, 7)
    values = [point("antigravity", "Antigravity", *anti_values)]
    for route, label in (("codex", "Codex"), ("copilot", "Copilot")):
        values.append(point(route, label, today_values.get(route, 0.0), week_values.get(route, 0.0)))
    today_min, today_max = kiro["today_usd_range"] or (None, None)
    week_min, week_max = kiro["prev_7d_daily_usd_range"] or (None, None)
    values.append({"route": "kiro", "label": "Kiro", "kind": "range",
                   "today_usd_min": nonnegative_number(today_min), "today_usd_max": nonnegative_number(today_max),
                   "prev_7d_daily_avg_usd_min": nonnegative_number(week_min),
                   "prev_7d_daily_avg_usd_max": nonnegative_number(week_max)})
    grok = subscription_routes.get("grok")
    if grok and (grok["tokens"] > 0 or (grok["usd_est"] or 0) > 0):
        values.append(point("grok", "Grok", grok["usd_est"], None))

    return {"metered_cash": metered_cash(by_route, today_api_routes, openrouter_week),
            "subscription_plans": plans, "subscription_list_equivalent": values}


AG_LOG_GLOB = (str(Path.home() / ".t3/userdata/providers/antigravity")
               + "/*/antigravity-acp/log/acp-server-*.log")
AG_LOG_NAME = re.compile(r"acp-server-(\d{8})_.*\.log")
AG_LIMIT_LINE = re.compile(
    rb"^E(\d{4} \d{2}:\d{2}:\d{2}).*errorreport\.go:282\] agent executor error:"
    rb".*ResourceExhausted, HTTP 429.*Resets in "
    rb"(?=\d)(?:(\d+)h)?(?:(\d+)m)?(?:(\d+)s)?\b", re.MULTILINE
)
MAX_LOG_BYTES = 5_000_000
WEEKLY_THRESHOLD = timedelta(hours=5)
AGY_CACHE_TTL_SECONDS = 3600


def agy_cache_path(value=None):
    if value:
        return Path(value).expanduser()
    configured = os.environ.get("SEMON_AGY_USAGE_CACHE")
    if configured:
        return Path(configured).expanduser()
    state_home = os.environ.get("XDG_STATE_HOME") or str(Path.home() / ".local/state")
    return Path(state_home) / "semon/agy-usage-cache.json"


def agy_bin_path(value=None):
    if value:
        return value
    configured = os.environ.get("SEMON_AGY_BIN")
    if configured:
        return configured
    return shutil.which("agy") or (str(Path.home() / ".local/bin/agy")
                                    if os.access(Path.home() / ".local/bin/agy", os.X_OK) else None)


def thermal_gate_path(value=None):
    if value:
        return value
    configured = shutil.which("agent-workbench")
    local = Path.home() / ".local/bin/agent-workbench"
    return configured or (str(local) if os.access(local, os.X_OK) else None)


def sanitize_agy_usage(data, fetched_at_utc):
    groups = data["command"]["data"]["groups"]
    if not isinstance(groups, list):
        raise ValueError("invalid groups")
    clean_groups = []
    for group in groups:
        if not isinstance(group, dict) or not isinstance(group.get("name"), str):
            raise ValueError("invalid group")
        buckets = group.get("buckets")
        if not isinstance(buckets, list):
            raise ValueError("invalid buckets")
        clean_buckets = []
        for bucket in buckets:
            if not isinstance(bucket, dict):
                raise ValueError("invalid bucket")
            fraction = bucket.get("remaining_fraction")
            if isinstance(fraction, bool) or not isinstance(fraction, (int, float)) or not math.isfinite(fraction):
                raise ValueError("invalid remaining fraction")
            fraction = min(1.0, max(0.0, float(fraction)))
            reset = bucket.get("reset_time")
            reset_time = parse_utc(reset)
            if reset_time is None or reset_time.timestamp() <= 0:
                reset = None
            else:
                reset = utc_string(reset_time)
            clean_buckets.append({
                "id": bucket.get("id") if isinstance(bucket.get("id"), str) else "",
                "name": bucket.get("name") if isinstance(bucket.get("name"), str) else "",
                "window": bucket.get("window") if isinstance(bucket.get("window"), str) else "",
                "remaining_fraction": fraction,
                "used_pct": round((1.0 - fraction) * 100.0, 1),
                "remaining_pct": round(fraction * 100.0, 1),
                "reset_time": reset,
            })
        clean_groups.append({"name": group["name"], "buckets": clean_buckets})
    return {"fetched_at_utc": fetched_at_utc, "groups": clean_groups}


def read_agy_cache(path):
    try:
        raw = json.loads(path.read_text())
        fetched = raw["fetched_at_utc"]
        fetched_time = parse_utc(fetched)
        if fetched_time is None:
            return None
        return sanitize_agy_usage({"command": {"data": {"groups": raw["groups"]}}}, fetched)
    except (OSError, ValueError, TypeError, KeyError, json.JSONDecodeError):
        return None


def write_agy_cache(path, payload):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent,
                                         prefix=f".{path.name}.", delete=False) as cache_file:
            temporary = Path(cache_file.name)
            json.dump(payload, cache_file, separators=(",", ":"), allow_nan=False)
            cache_file.flush()
            os.fsync(cache_file.fileno())
        os.chmod(temporary, 0o600)
        os.replace(temporary, path)
    finally:
        if temporary is not None and temporary.exists():
            temporary.unlink()


def agy_usage(cache_path=None, ttl_seconds=AGY_CACHE_TTL_SECONDS, *, now=None, poll=True,
              agy_bin=None, thermal_gate_bin=None, no_thermal_gate=False):
    now = now or datetime.now(timezone.utc)
    path = agy_cache_path(cache_path)
    cached = read_agy_cache(path)
    fetched = parse_utc(cached["fetched_at_utc"]) if cached else None
    if cached and (now - fetched).total_seconds() < ttl_seconds:
        return {**cached, "source": "cache", "stale": False}
    if not poll:
        if cached:
            return {**cached, "source": "cache", "stale": True, "poll_status": "disabled"}
        return {"fetched_at_utc": None, "groups": [], "source": "unavailable", "stale": False,
                "poll_status": "disabled"}
    binary = agy_bin_path(agy_bin)
    gate = None if no_thermal_gate else thermal_gate_path(thermal_gate_bin)
    reason = "error"
    try:
        if not binary:
            reason = "agy_missing"
            raise OSError
        command = [binary, "usage", "--json"]
        if not no_thermal_gate:
            if not gate:
                reason = "thermal_gate_missing"
                raise OSError
            command = [gate, "ops", "thermal", "gate", "--", *command]
        result = subprocess.run(command, capture_output=True, text=True, timeout=45)
        if result.returncode:
            reason = "thermal_blocked" if result.returncode == 75 else "error"
            raise ValueError
        payload = sanitize_agy_usage(json.loads(result.stdout), utc_string(now))
        write_agy_cache(path, payload)
        return {**payload, "source": "live", "stale": False}
    except (OSError, ValueError, TypeError, KeyError, subprocess.TimeoutExpired):
        if cached:
            return {**cached, "source": "cache", "stale": True, "poll_status": reason}
        return {"fetched_at_utc": None, "groups": [], "source": "unavailable", "stale": False,
                "poll_status": reason}


def quota_usage_fields(usage):
    fields = {"agy_usage": usage, "quota_used_pct_status": usage.get("poll_status", "available")}
    by_id = {bucket["id"]: bucket for group in usage["groups"] for bucket in group["buckets"]}
    weekly, five_hour = by_id.get("gemini-weekly"), by_id.get("gemini-5h")
    third_party = [bucket for group in usage["groups"] if group["name"] == "Claude and GPT models"
                   for bucket in group["buckets"]]
    fields.update({
        "gemini_weekly_remaining_pct": weekly["remaining_pct"] if weekly else None,
        "gemini_weekly_used_pct": weekly["used_pct"] if weekly else None,
        "gemini_weekly_reset_utc": weekly["reset_time"] if weekly else None,
        "gemini_5h_remaining_pct": five_hour["remaining_pct"] if five_hour else None,
        "gemini_5h_used_pct": five_hour["used_pct"] if five_hour else None,
        "gemini_5h_reset_utc": five_hour["reset_time"] if five_hour else None,
        "ag_quota_pct": max((b["used_pct"] for b in (weekly, five_hour) if b), default=None),
    })
    if third_party:
        fields["3p_remaining_pct"] = max(bucket["remaining_pct"] for bucket in third_party)
    if usage["source"] == "unavailable":
        fields["quota_used_pct_status"] = f"unavailable ({usage['poll_status']})"
    return fields


def quota_events(today, generated, log_glob):
    last_hit = last_reset = weekly_reset = None
    cap_kind = "none"
    hits = 0
    local_tz = datetime.now().astimezone().tzinfo
    window_start = today - timedelta(days=7)
    window_end = today + timedelta(days=1)
    for name in sorted(iglob(log_glob or AG_LOG_GLOB)):
        path = Path(name)
        match = AG_LOG_NAME.fullmatch(path.name)
        if not match:
            continue
        try:
            file_date = date.fromisoformat(match[1])
            if not window_start <= file_date <= window_end:
                continue
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_LOG_BYTES:
                continue
            with path.open("rb") as log:
                content = log.read(MAX_LOG_BYTES + 1)
        except (OSError, ValueError):
            continue
        if len(content) > MAX_LOG_BYTES:
            continue

        seen = set()
        for match in AG_LIMIT_LINE.finditer(content):
            # A file spanning local midnight may contain entries from the next year.
            stamp = match[1].decode("ascii")
            month = int(stamp[:2])
            year = file_date.year + (file_date.month == 12 and month == 1) - (file_date.month == 1 and month == 12)
            try:
                event = datetime.strptime(f"{year:04d}{stamp}", "%Y%m%d %H:%M:%S")
                event = event.replace(tzinfo=local_tz).astimezone(timezone.utc)
                hours, minutes, seconds = (int(part or 0) for part in match.groups()[1:])
                duration = timedelta(hours=hours, minutes=minutes, seconds=seconds)
                reset = event + duration
            except (OverflowError, ValueError):
                continue
            if event in seen or event > generated:
                continue
            seen.add(event)
            weekly = duration > WEEKLY_THRESHOLD
            if weekly and reset > generated and (weekly_reset is None or reset < weekly_reset):
                weekly_reset = reset
            if event.date() == today:
                hits += 1
                if last_hit is None or (event, reset) > (last_hit, last_reset):
                    last_hit, last_reset = event, reset
                    cap_kind = "weekly" if weekly else "5h_rolling"
    return {
        "ag_limit_hits_24h": hits,
        "ag_last_limit_hit_utc": utc_string(last_hit),
        "ag_reported_reset_at_utc": utc_string(last_reset),
        "ag_cap_kind": cap_kind,
        "next_known_weekly_reset_utc": utc_string(weekly_reset),
        "ag_quota_pct": None,
    }


def cost_readout(groups, meta_row, today, *, snapshot, generated=None,
                 monthly_plan_usd=DEFAULT_PLAN_USD, ag_log_glob=None, agy_usage_data=None,
                 source_freshness_row=None, analytics_manifest=None,
                 stale_threshold_minutes=DEFAULT_STALE_THRESHOLD_MINUTES, machines=(),
                 magpie=None, local_host=None, step_coverage_cause=None, route_steps=None, t3_sources=None,
                 peer_lanes=None, openrouter_week=None, quota_headroom=()):
    generated = generated or datetime.now(timezone.utc)
    start = today - timedelta(days=7)
    end = today - timedelta(days=1)
    today_key, start_key, end_key = date_key(today), date_key(start), date_key(end)
    today_steps, week_steps, today_anti, week_anti = [], [], [], []
    peer_lanes = peer_lanes if peer_lanes is not None else ({}, {})
    anti_totals = {"mtd_tokens": 0, "burn_5h": 0, "burn_7d": 0}
    for kind, payload in groups:
        row = json.loads(payload) if isinstance(payload, str) else dict(payload)
        if kind == "antigravity_totals":
            anti_totals = row
            continue
        row["kind"] = kind
        if kind == "antigravity":
            row["harness_key"] = "antigravity"
        row["lane"] = lane(row["repo_key"], row.get("hostname"), row.pop("workspace_root", None), peer_lanes)
        apply_price(row)
        current, prior = (today_anti, week_anti) if kind == "antigravity" else (today_steps, week_steps)
        if row["date_key"] == today_key:
            current.append(row)
        elif start_key <= row["date_key"] <= end_key:
            prior.append(row)

    all_today, all_week = today_steps + today_anti, week_steps + week_anti
    lane_today, lane_week = defaultdict(list), defaultdict(list)
    model_today, model_week = defaultdict(list), defaultdict(list)
    for items, lanes, models in ((all_today, lane_today, model_today), (all_week, lane_week, model_week)):
        for row in items:
            lanes[row["lane"]].append(row)
            models[(row["harness_key"], row["model_key"], bool(row.get("cache_unknown")))].append(row)

    def token_fields(items):
        fields = ("input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens")
        result = {field: sum(row[field] for row in items) for field in fields}
        result["total_tokens"] = sum(result.values())
        return result

    def estimate_fields(items, prior):
        return {
            **token_fields(items), **cost_fields(items), "by_method": method_breakdown(items),
            "prev_7d_daily_avg": {"tokens": token_sum(prior) / 7, **cost_fields(prior, 7),
                                  "by_method": method_breakdown(prior, 7)},
        }

    by_lane = [
        {"lane": key, **estimate_fields(lane_today[key], lane_week[key])}
        for key in sorted(lane_today.keys() | lane_week.keys())
    ]
    by_model = [
        {"harness": key[0], "model": key[1], "cache_unknown": key[2],
         "priced_tokens": sum(row["total_tokens"] for row in model_today[key] if row["method"] != "unpriced"),
         **estimate_fields(model_today[key], model_week[key])}
        for key in sorted(model_today.keys() | model_week.keys())
    ]

    top = []
    aggregate = defaultdict(list)
    for row in all_today:
        aggregate[(row["lane"], row["harness_key"], row["model_key"])].append(row)
    for (ln, harness, model), items in aggregate.items():
        estimates = cost_fields(items)
        unpriced = unpriced_causes(items)
        tokens = token_sum(items)
        if estimates["usd_est"] is None:
            driver_cause = max(unpriced, key=unpriced.get, default="missing_rate")
        else:
            driver_cause = "partially_priced" if unpriced else "priced"
        top.append({"label": f"{harness} / {model}", "lane": ln, "harness": harness, "model": model,
                    "tokens": tokens, **estimates, "by_method": method_breakdown(items),
                    "priced_tokens": tokens - sum(unpriced.values()),
                    "unpriced_by_cause": unpriced, "cause": driver_cause})
    top.sort(key=lambda row: (row["usd_est"] is not None, row["usd_est"] or 0, row["tokens"]), reverse=True)

    fact_ts, anti_ts, repo_known_pct, today_fact_ts, anti_report_ts = meta_row
    fact_observed = parse_utc(fact_ts)
    lag = max(0.0, (generated - fact_observed).total_seconds() / 60) if fact_observed else None
    fraction_ts = today_fact_ts if today_steps else anti_report_ts if today_anti else None
    fraction = elapsed_fraction(fraction_ts, today) if fraction_ts else None
    prior_coverage = pricing_coverage(all_week)
    freshness = source_freshness(source_freshness_row, analytics_manifest, generated,
                                 stale_threshold_minutes)
    if step_coverage_cause:
        today_label = freshness["today_coverage_label"]
        freshness["today_coverage_label"] = (
            f"{today_label}; {step_coverage_cause}" if today_label else f"partial: {step_coverage_cause}"
        )
    if magpie is None:
        magpie = {"rows": [], "probes": {}, "truncated": False, "cause": "Magpie lookup unavailable"}
    # Aggregate step groups lack per-step calls, so omit step routes, keep v1 totals, and report coverage_unknown.
    priced_steps = (today_steps if route_steps is None and step_coverage_cause is None else [])
    if route_steps is not None:
        for kind, payload in route_steps:
            row = dict(payload, kind=kind)
            apply_price(row)
            priced_steps.append(row)
    by_route, reconciliation, harnesses, routes, today_api_routes = day_attribution(
        priced_steps, today_anti,
        parse_utc(anti_report_ts), machines, local_host, analytics_manifest, freshness["sources"],
        magpie, today, generated, stale_threshold_minutes, step_coverage_cause=step_coverage_cause,
        t3_sources=t3_sources)
    coverage_label = freshness["window_coverage_label"]
    eod = project_eod(fraction_ts, fraction, today_steps, all_today, week_steps, all_week)
    if coverage_label and (fraction is not None or freshness["today_coverage_label"]):
        eod["note"] += f" ({coverage_label})"
    views = antigravity_views(today, fraction, monthly_plan_usd, anti_totals["mtd_tokens"],
                             today_anti, week_anti, cost_fields(today_steps), cost_fields(all_today))
    listed = views["list_equivalent"]
    anti_values = (listed["today"]["usd_est"] if today_anti else 0.0,
                   listed["prev_7d_daily_avg"]["usd_est"] if week_anti else 0.0)
    return {
        "schema": "semon-digest-cost/v1", "generated_at_utc": utc_string(generated),
        "date_utc": today.isoformat(), "prev_7d_start_utc": start.isoformat(), "prev_7d_end_utc": end.isoformat(),
        "freshness": {"snapshot": snapshot, "fact_step_max_ts_utc": fact_ts,
                      "fact_step_lag_minutes": lag, "antigravity_max_ts_utc": anti_ts,
                      "dim_repo_known_pct": repo_known_pct,
                      "target_date_fact_step_max_ts_utc": today_fact_ts,
                      **freshness, "harnesses": harnesses, "routes": routes},
        "by_lane": by_lane, "by_harness_model": by_model, "by_route": by_route,
        "reconciliation": reconciliation,
        "pricing_coverage": {**pricing_coverage(all_today),
                             "fact_step_priced_pct": pricing_coverage(today_steps)["priced_pct"],
                             "prev_7d_priced_pct": prior_coverage["priced_pct"],
                             "prev_7d_fact_step_priced_pct": pricing_coverage(week_steps)["priced_pct"],
                             "prev_7d": prior_coverage},
        "top_drivers_today": top[:3],
        "antigravity_views": views,
        "eod_projection": eod,
        "billing_headline": billing_headline(by_route, today_api_routes, openrouter_week, views["plan_amortized"],
                                             anti_values, today_steps, week_steps, eod["kiro_range"]),
        "quota_headroom": list(quota_headroom),
        "antigravity_quota": {**quota_events(today, generated, ag_log_glob),
                              **quota_usage_fields(agy_usage_data or {
                                  "fetched_at_utc": None, "groups": [], "source": "unavailable",
                                  "stale": False, "poll_status": "disabled"}),
                              "burn_proxy_5h_tokens": anti_totals["burn_5h"],
                              "burn_proxy_7d_tokens": anti_totals["burn_7d"],
                              "burn_proxy_as_of_utc": utc_string(parse_utc(anti_totals.get("burn_proxy_as_of_utc")))},
    }


def render_billing_headline(headline, quota_headroom, today_partial):
    def cash_usd(amount):
        return usd(amount, digits=8 if amount is not None and 0 < amount < 0.01 else 2)

    cash = headline["metered_cash"]
    previous = cash["prev_7d_daily_avg_usd"]
    baseline = f"{cash_usd(previous)}/day" if previous is not None else "unavailable"
    print(f"Metered cash (access=api): today{today_partial} {cash_usd(cash['today_usd'])} · prev 7d {baseline}")
    plans = headline["subscription_plans"]
    recorded = [f"{plan['label']} {usd(plan['daily_amortized_usd'])}/day ({usd(plan['monthly_usd'])}/mo)"
                for plan in plans if plan["status"] == "recorded"]
    unrecorded = ", ".join(plan["label"] for plan in plans if plan["status"] == "price_not_recorded")
    print("Subscription plan cost: " + " · ".join([*recorded, f"{unrecorded}: price not recorded"]))
    usage = []
    for row in headline["subscription_list_equivalent"]:
        if row["kind"] == "range":
            low, high = row["today_usd_min"], row["today_usd_max"]
            amount = f"{usd(low)}–{usd(high)}" if low is not None and high is not None else "unavailable"
        else:
            amount = usd(row["today_usd"])
        usage.append(f"{row['label']} {amount}")
    print("Subscription usage (list-equivalent): " + " · ".join(usage) + today_partial)
    if quota_headroom:
        print("Quota headroom: " + " · ".join(f"{row['label']} {row['summary']}" for row in quota_headroom))


def render_markdown(report):
    coverage = report["pricing_coverage"]
    print(f"Semon cost digest {report['date_utc']} (snapshot {report['freshness']['snapshot']})")
    freshness = report["freshness"]
    threshold = freshness["stale_threshold_minutes"]
    print(f"\nSource freshness (>{threshold:g}m = stale)")
    for name in SOURCE_NAMES:
        source = freshness["sources"][name]
        label = name.title()
        stamp = source["last_ingest_utc"]
        observed = parse_utc(stamp)
        stamp_text = f"{observed:%Y-%m-%dT%H:%MZ}" if observed else "no timestamp"
        if source["status"] == "fresh":
            detail = "fresh"
        elif source["status"] == "stale":
            age = source["age_minutes"]
            detail = f"STALE ({int(age // 60)}h {int(age % 60)}m) · {source['cause']}"
        else:
            detail = f"MISSING · {source['cause']}"
        print(f"- {label}: {stamp_text} · {detail}")
    print("\n### Harnesses\n")
    for row in freshness["harnesses"]:
        stamp = row["last_ingest_utc"] or "no timestamp"
        print(f"- {row['host']} / {row['harness']} · {stamp} · {row['status']} · {row['cause']}")
    print("\n### Routes\n")
    for row in freshness["routes"]:
        stamp = row["last_call_utc"] or "no timestamp"
        count = "call count unknown" if row["calls_today"] is None else f"{row['calls_today']:,} calls"
        print(f"- {row['route']} ({row['access']}) · {count} · "
              f"{stamp} · {row['status']} · {row['cause']}")
    print("\n### Reconciliation\n")
    reconciliation = report["reconciliation"]
    if reconciliation["cause"] and not reconciliation["by_host"]:
        print(reconciliation["cause"])
    for host, row in reconciliation["by_host"].items():
        count_text = lambda value: "unknown" if value is None else f"{value:,}"
        warehouse = f"{count_text(row['harness_calls'])} warehouse calls"
        warehouse = (f"{count_text(row['harness_calls'])} warehouse / "
                     f"{count_text(row['gateway_harness_calls'])} gateway harness calls")
        gap = "unknown" if row["gap_calls"] is None else f"{row['gap_calls']:+,}"
        gateway = (f"{count_text(row['gateway_non_harness_calls'])} other gateway calls · "
                   f"gap {gap} · ")
        print(f"- {host} · {warehouse} · {count_text(row['matched_calls'])} matched · "
              f"{count_text(row['unmatched_harness_calls'])} unmatched warehouse calls · "
              f"{gateway}{row['status']} · {row['cause']}")
    coverage_label = freshness.get("window_coverage_label")
    partial = f" ({coverage_label})" if coverage_label else ""
    today_label = freshness.get("today_coverage_label")
    today_partial = f" ({today_label})" if today_label else ""
    for label, period in (("Today", coverage), ("Previous 7 days", coverage["prev_7d"])):
        suffix = today_partial if label == "Today" else partial
        print(f"{label}{suffix} · {period['total_tokens']:,} tokens · {period['priced_pct']:.2f}% priced "
              f"({period['exact_pct']:.2f}% exact, {period['proxy_pct']:.2f}% proxy, "
              f"{period['range_pct']:.2f}% range)")
    views = report["antigravity_views"]
    render_billing_headline(report["billing_headline"], report["quota_headroom"], today_partial)
    projection = report["eod_projection"]
    print(projection["note"])
    kiro = projection["kiro_range"]
    periods = []
    for prefix, unit in (("today", ""), ("prev_7d_daily", "/day")):
        midpoint = kiro[f"{prefix}_usd_midpoint"]
        bounds = kiro[f"{prefix}_usd_range"]
        if midpoint is None or midpoint == 0 or bounds is None:
            periods.append(usd(midpoint) + (unit if midpoint is not None else ""))
        else:
            low, high = bounds
            periods.append(f"{usd(low)}–{usd(high)}{unit} ({usd(midpoint)}{unit} midpoint)")
    print(f"Kiro cache_unknown (excluded from ratio): today {periods[0]} · prev 7d {periods[1]}{partial}.")
    by_day = []
    for day, fields in kiro.get("by_day", {}).items():
        midpoint = usd(fields["usd_est"])
        bounds = fields.get("usd_range")
        if bounds is not None:
            low, high = bounds
            by_day.append(f"{day} {usd(low)}–{usd(high)} ({midpoint} mid)")
        else:
            by_day.append(f"{day} {midpoint}")
    if by_day:
        print("Kiro cache_unknown by day: " + ", ".join(by_day))

    listed, plan = views["list_equivalent"], views["plan_amortized"]
    print("\n### Antigravity\n")
    print(f"| Gemini API list-equivalent | {plan['plan_name']} plan-amortized |")
    print("| --- | --- |")
    print(f"| Today {usd_estimate(listed['today'])} | Today {usd(plan['today_prorated_usd'])} |")
    print(f"| Prior 7-day average {usd_estimate(listed['prev_7d_daily_avg'])}/day{partial} | "
          f"{usd(plan['daily_prorated_usd'])}/day ({usd(plan['monthly_plan_usd'])}/mo, {plan['basis']}){partial} |")
    print(f"| {listed['cause']} | Month-to-date {usd(plan['usd_per_1m_tokens_mtd'])}/1M tokens{partial} |")
    quota = report["antigravity_quota"]
    print(f"\nQuota hits today {quota['ag_limit_hits_24h']} · latest cap {quota['ag_cap_kind']}")
    if quota["ag_last_limit_hit_utc"]:
        print(f"Last hit {quota['ag_last_limit_hit_utc']} · reset {quota['ag_reported_reset_at_utc']}")
    print(f"Next known weekly reset {quota['next_known_weekly_reset_utc'] or 'unavailable'}")
    print(f"Token burn proxy · {quota['burn_proxy_5h_tokens']:,} in 5h · {quota['burn_proxy_7d_tokens']:,} in 7d "
          f"(as of {quota['burn_proxy_as_of_utc'] or 'unavailable'}){partial}")
    weekly_reset = quota["gemini_weekly_reset_utc"]
    five_hour_reset = quota["gemini_5h_reset_utc"]
    if quota["ag_quota_pct"] is None:
        quota_summary = quota["quota_used_pct_status"]
    else:
        pieces = []
        if quota["gemini_weekly_remaining_pct"] is not None:
            weekly_reset_time = parse_utc(weekly_reset)
            reset = f" (resets {weekly_reset_time:%Y-%m-%dT%H:%MZ})" if weekly_reset_time else ""
            pieces.append(f"{quota['gemini_weekly_remaining_pct']:.1f}% weekly rem{reset}")
        if quota["gemini_5h_remaining_pct"] is not None:
            five_hour_reset_time = parse_utc(five_hour_reset)
            reset = f" (resets {five_hour_reset_time:%Y-%m-%dT%H:%MZ})" if five_hour_reset_time else ""
            pieces.append(f"{quota['gemini_5h_remaining_pct']:.1f}% 5h rem{reset}")
        if quota.get("3p_remaining_pct") is not None:
            pieces.append(f"3p {quota['3p_remaining_pct']:.0f}% rem")
        quota_summary = " · ".join(pieces)
        if quota["agy_usage"]["stale"]:
            quota_summary += " · stale"
    print(f"Gemini quota: {quota_summary}")

    drivers = []
    for row in report["top_drivers_today"]:
        estimate = usd_estimate(row) if row["usd_est"] is not None else "unpriced"
        if row["cause"] == "partially_priced":
            estimate += f" ({row['priced_tokens']:,}/{row['tokens']:,} tokens priced)"
        qualifier = " (list-equivalent)" if row["harness"] == "antigravity" else ""
        drivers.append(f"{row['label']}{qualifier} · {estimate}")
    print("\nTop drivers: " + ("; ".join(drivers) or "none"))
    average_tokens = sum(row["prev_7d_daily_avg"]["tokens"] for row in report["by_lane"])
    print(f"Previous 7-day daily average: {average_tokens:,.0f} tokens{partial}")


def plan_price(value):
    amount = float(value)
    if not math.isfinite(amount) or amount < 0:
        raise argparse.ArgumentTypeError("expected a finite non-negative plan amount")
    return amount


def positive_int(value):
    result = int(value)
    if result <= 0:
        raise argparse.ArgumentTypeError("expected a positive number of seconds")
    return result


def positive_float(value):
    result = float(value)
    if not math.isfinite(result) or result <= 0:
        raise argparse.ArgumentTypeError("expected a finite positive number of minutes")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--semon", "--semon-bin", default="semon")
    parser.add_argument("--cache", help="origin-local ASI cache passed to semon query sql")
    parser.add_argument("--peers-file", type=Path, default=os.environ.get("SEMON_PEERS_FILE") or None,
                        help="Manager peer registry for lane attribution (default: SEMON_PEERS_FILE)")
    parser.add_argument("--received-indexes-dir", type=Path, help="override the received native indexes directory")
    parser.add_argument("--local-index-db", type=Path, help="override the local native SQLite index")
    parser.add_argument("--analytics-manifest", type=Path,
                        help="optional Semon analytics manifest used to explain warehouse staleness")
    parser.add_argument("--no-analytics-manifest", action="store_true",
                        help="skip optional analytics manifest metadata")
    parser.add_argument("--magpie-url", default=MAGPIE_URL, help="Magpie read-only HTTPS usage endpoint")
    parser.add_argument("--magpie-quotas-url", help="Magpie quota endpoint on the same HTTPS origin as --magpie-url")
    parser.add_argument("--magpie-header-file", type=Path,
                        help="file containing one Magpie authentication header")
    parser.add_argument("--no-magpie", action="store_true", help="skip Magpie network access")
    parser.add_argument("--stale-threshold-minutes", type=positive_float,
                        default=DEFAULT_STALE_THRESHOLD_MINUTES)
    parser.add_argument("--date", type=date.fromisoformat, default=datetime.now(timezone.utc).date())
    parser.add_argument("--format", choices=("json", "markdown"), default="json")
    parser.add_argument("--antigravity-plan-usd", type=plan_price,
                        default=os.environ.get("SEMON_ANTIGRAVITY_PLAN_USD", DEFAULT_PLAN_USD))
    parser.add_argument("--ag-log-glob", help="glob for local Antigravity ACP server logs")
    parser.add_argument("--agy-usage-cache", default=os.environ.get("SEMON_AGY_USAGE_CACHE"))
    parser.add_argument("--agy-usage-ttl-seconds", type=positive_int, default=AGY_CACHE_TTL_SECONDS)
    parser.add_argument("--agy-bin", default=os.environ.get("SEMON_AGY_BIN"))
    parser.add_argument("--thermal-gate-bin")
    parser.add_argument("--no-thermal-gate", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--no-agy-poll", action="store_true")
    args = parser.parse_args()
    today = args.date
    beginning = today - timedelta(days=7)
    window_end = midnight(today + timedelta(days=1))
    month_start = today.replace(day=1)
    try:
        default_manifest = analytics_manifest_path(args.cache)
        store_dir = default_manifest.parent.parent
        peer_lanes = read_peer_lanes(args.peers_file) if args.peers_file is not None else ({}, {})
        origins = workspace_origins(
            args.received_indexes_dir or store_dir / "received-indexes",
            args.local_index_db or native_index_path(store_dir.parent, args.cache),
        )
        window_end_utc = utc_string(window_end)
        params = (
            json.dumps({key: hostname for key, (hostname, _) in origins.items()}),
            date_key(today), window_end_utc,
            date_key(beginning), date_key(today),
            utc_string(midnight(beginning)), window_end_utc,
            window_end_utc, window_end_utc, utc_string(midnight(month_start)), date_key(month_start),
        )
        response, steps, step_coverage_cause = report_rows(args.semon, params, date_key(today), cache=args.cache)
        groups, machines, t3_sources = [], [], []
        meta_row, source_freshness_row = None, None
        for kind, payload in response["rows"]:
            if kind == "meta":
                meta = json.loads(payload)
                meta_row = tuple(meta[key] for key in (
                    "fact_step_max_ts_utc", "antigravity_max_ts_utc", "dim_repo_known_pct",
                    "target_date_fact_step_max_ts_utc", "antigravity_latest_in_report"))
            elif kind == "source_freshness":
                source_freshness_row = json.loads(payload)
            elif kind == "machine_freshness":
                machine = json.loads(payload)
                machines.append((machine["machine_key"], machine["display_name"],
                                 machine["claude"], machine["codex"], machine.get("antigravity")))
            elif kind == "t3_freshness":
                source = json.loads(payload)
                t3_sources.append((source["machine_key"], source["materialized_at"], source["latest_run_at"]))
            else:
                groups.append((kind, json.loads(payload)))
        if meta_row is None:
            raise ValueError("warehouse metadata is missing")
        resolve_native_workspaces(groups, peer_lanes[0], origins)
        magpie_now = datetime.now(timezone.utc)
        if step_coverage_cause:
            magpie = {"rows": [], "probes": {}, "truncated": False, "total": None, "cause": step_coverage_cause}
        else:
            # Gateway calls precede warehouse ingestion, so read Magpie after the warehouse snapshot.
            magpie = read_magpie(today, magpie_now, args.magpie_url,
                                 args.magpie_header_file, disabled=args.no_magpie)
        openrouter_week, quota_headroom = read_magpie_billing(
            today, magpie_now, args.magpie_url, args.magpie_header_file,
            quotas_url=args.magpie_quotas_url, disabled=args.no_magpie)
        manifest_path = (args.analytics_manifest if args.analytics_manifest is not None
                         else default_manifest)
        manifest = None if args.no_analytics_manifest else read_analytics_manifest(manifest_path)
        usage = agy_usage(args.agy_usage_cache, args.agy_usage_ttl_seconds,
                          poll=not args.no_agy_poll, agy_bin=args.agy_bin,
                          thermal_gate_bin=args.thermal_gate_bin, no_thermal_gate=args.no_thermal_gate)
        report = cost_readout(groups, meta_row, today,
                              snapshot=response.get("snapshot"), monthly_plan_usd=args.antigravity_plan_usd,
                              ag_log_glob=args.ag_log_glob, agy_usage_data=usage,
                              source_freshness_row=source_freshness_row, analytics_manifest=manifest,
                              stale_threshold_minutes=args.stale_threshold_minutes,
                              machines=machines, magpie=magpie, step_coverage_cause=step_coverage_cause,
                              route_steps=steps, t3_sources=t3_sources, peer_lanes=peer_lanes,
                              openrouter_week=openrouter_week, quota_headroom=quota_headroom)
    except WarehouseQueryTruncated:
        parser.exit(1, "Semon cost digest unavailable: warehouse aggregate exceeded response limit\n")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        parser.exit(1, "Semon cost digest unavailable: local analytics read failed\n")
    if args.format == "json":
        print(json.dumps(report, separators=(",", ":"), allow_nan=False))
    else:
        render_markdown(report)


if __name__ == "__main__":
    main()
