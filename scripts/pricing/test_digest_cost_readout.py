from contextlib import closing, redirect_stderr, redirect_stdout
from datetime import date, datetime, timedelta, timezone
import gzip
import http.client
import io
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import subprocess
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import ANY, Mock, call, patch
from urllib.parse import parse_qs, urlsplit

from scripts.pricing import digest_cost_readout as digest


TODAY = date(2026, 12, 2)
GENERATED = datetime(2026, 12, 2, 15, tzinfo=timezone.utc)
FACT_TS = "2026-12-02 14:33:00.63+00"
ANTI_TS = "2026-12-02T11:00:00Z"
META = [FACT_TS, ANTI_TS, 75.0, FACT_TS, ANTI_TS]
SOURCE_FRESH = {
    "claude_last_ingest_utc": "2026-12-02T14:00:00Z",
    "codex_last_ingest_utc": "2026-12-02T14:00:00Z",
    "antigravity_latest_turn_utc": "2026-12-02T14:00:00Z",
    "antigravity_latest_transcript_step_utc": "2026-12-02T14:00:00Z",
    "antigravity_transcript_step_count": 5,
    "t3_materialized_at_utc": "2026-12-02T14:00:00Z",
    "t3_latest_run_at_utc": "2026-12-02T14:00:00Z",
    "kiro_last_ingest_utc": "2026-12-02T14:00:00Z",
}
FRESH_MANIFEST = {"manifest_mtime_utc": "2026-12-02T14:30:00Z", "generation": 7,
                  "warehouse_cursor_phase": None}
SEMON_REPO = "github.com/example-org/telemetry"
AWB_REPO = "github.com/onsager-ai/agent-workbench"
COASE_PROJECT = "/home/operator-a/agent-workbench"
AWB_PROJECT = "/home/operator-b/agent-workbench"
HAYEK_PROJECT = "/home/operator-b/research-checkout"
SG_ORIGIN = "origin-" + "a" * 64
HP_ORIGIN = "origin-" + "b" * 64
PEERS = f"""\
| Name | Host | environmentId | threadId | State | Project | Repository |
| --- | --- | --- | --- | --- | --- | --- |
| Coase · Chief of Staff | host-c | env | thread | active | {COASE_PROJECT} | example-org/operator-config (review/approval) |
| AWB · Harness | host-b | env | thread | active | {AWB_PROJECT} | onsager-ai/agent-workbench |
| Semon · Telemetry | host-b | env | thread | active | /work/telemetry | example-org/telemetry |
| Kirzner · Growth | host-b | env | thread | active | /work/kirzner; /work/blog | onsager-ai/kirzner; example-org/blog |
| Blog | host-b | env | thread | parked | /work/blog | example-org/blog |
| Hayek · Research | host-b | env | thread | active | {HAYEK_PROJECT} | onsager-ai/hayek |
| Crawlab · Commercial | host-a | env | thread | active | /work/crawlab-pro | example-org/commercial |
| Deming · Fleet | host-b | env | thread | active | /work/infra | example-org/infra |
| Duhem · QA | host-b | env | thread | active | /work/duhem | onsager-ai/duhem |
| Ostrom · Control Plane | host-b | env | thread | active | /work/ostrom | onsager-ai/ostrom |
| Perrow · Infra Operator | host-b | env | thread | active | /work/perrow | onsager-ai/perrow |
| Tolmap · Code Maps | host-b | env | thread | active | /work/tolmap | onsager-ai/tolmap |
| Observer | host-b | env | thread | active |
"""
NO_LOGS = "/nonexistent/acp-server-*.log"


def record(kind, **values):
    return [kind, json.dumps(values)]


def step(**values):
    return record("step", **{
        "date_key": 20261202, "repo_key": SEMON_REPO, "harness_key": "codex",
        "model_key": "gpt-6.2-sol", "cache_unknown": False, "context_threshold": 0,
        "input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 30,
        "cache_write_5m_tokens": 10, "cache_write_1h_tokens": 0, "cache_write_tokens": 10,
        "total_tokens": 160, "usd_est": None, **values,
    })


def anti(**values):
    return record("antigravity", **{
        "date_key": 20261202, "repo_key": SEMON_REPO, "model_key": "gemini-4-neon",
        "has_executed_model": False, "usd_est": None, "input_tokens": 100,
        "output_tokens": 20, "cache_read_tokens": 30, "cache_write_tokens": 10,
        "total_tokens": 160, **values,
    })


def readout(rows, metadata=META, log_glob=NO_LOGS, source_data=SOURCE_FRESH,
            manifest=FRESH_MANIFEST, generated=GENERATED, threshold=120, **kwargs):
    return digest.cost_readout(rows, metadata, TODAY, snapshot="4159", generated=generated,
                               ag_log_glob=log_glob, source_freshness_row=source_data,
                               analytics_manifest=manifest, stale_threshold_minutes=threshold, **kwargs)


def received_status(entries):
    entries = [{"label": label, "origins": origins} for label, origins in entries]
    return {"skipped_count": len(entries), "skipped_machines": [entry["label"] for entry in entries],
            "skipped_entries": entries}


def quota_line(stamp, duration):
    return (f"E{stamp}.123 1 errorreport.go:282] agent executor error: account-private-hash "
            f"ResourceExhausted, HTTP 429 quota limit. Resets in {duration}\n")


def agy_fixture():
    return {"command": {"data": {"groups": [
        {"name": "Gemini Models", "description": "private description", "buckets": [
            {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
             "remaining_fraction": 0.7007728219, "reset_time": "2026-12-08T05:59:37Z",
             "conversation_id": "private-conversation", "response": "private response", "usage": "secret"},
            {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h",
             "remaining_fraction": 0.9499015212, "reset_time": "2026-12-03T00:42:25Z"},
        ]},
        {"name": "Claude and GPT models", "buckets": [
            {"id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
             "remaining_fraction": 1, "reset_time": "1970-01-01T00:00:00Z"},
        ]},
    ]}}}


def gateway_call(provider="codex", host="host-b", stamp="2026-12-02T14:10:00Z", **fields):
    return {"t": stamp, "provider": provider, "callerKeyName": host, "access": "subscription", **fields}


def magpie_socket(wire):
    return Mock(makefile=Mock(return_value=io.BytesIO(wire)))


def magpie_response(body, *, status=200, headers=(), content_length=None):
    wire = (f"HTTP/1.1 {status} Fixture\r\n"
            f"Content-Length: {len(body) if content_length is None else content_length}\r\n"
            + "".join(f"{name}: {value}\r\n" for name, value in headers)
            + "\r\n").encode("ascii") + body
    response = http.client.HTTPResponse(magpie_socket(wire))
    response.begin()
    return response


def mock_magpie(*replies, host="onsager-magpie.fly.dev", port=443):
    connection = Mock(spec=http.client.HTTPSConnection, sock=None, host=host, port=port)
    connection.getresponse.side_effect = (
        magpie_response(json.dumps(reply).encode()) if isinstance(reply, dict) else reply
        for reply in replies
    )
    return patch.object(digest, "magpie_connection", return_value=connection)


def magpie_quota_fixture():
    return {"data": [
        {"provider": "copilot", "kind": "subscription", "name": "private@example.invalid",
         "user": "private@example.invalid", "id": "private-account-id", "windows": [
             {"name": "Premium requests", "used": 100, "remaining": 0, "unlimited": True},
             {"name": "Other requests", "used": 10, "remaining": 90},
             {"name": "Premium requests", "used": 98.146, "remaining": 1.854,
              "resetsAt": "2027-01-01T01:00:00+01:00", "display": "private-display"},
         ]},
        {"provider": "kiro", "kind": "subscription", "windows": [
            {"name": "Credits", "used": 6.8822, "remaining": 93.1178,
             "resetsAt": "2027-01-01T00:00:00Z", "amount": 688.22, "limit": 10000, "unit": "credits"},
        ]},
        {"provider": "codex", "kind": "subscription", "windows": [
            {"name": "5 hours", "used": 75, "remaining": 25},
            {"name": "7 days", "used": 8, "remaining": 92, "resetsAt": "2026-12-09T02:43:17Z"},
        ]},
        {"provider": "grok", "kind": "subscription", "windows": [
            {"name": "7 days", "used": 100, "remaining": 0, "lane": "images"},
            {"name": "7 days", "used": 90, "remaining": 10, "text": True},
            {"name": "7 days", "used": float("nan"), "remaining": -1},
            {"name": "private-window-name", "used": 0, "remaining": 100, "resetsAt": "private-reset"},
        ]},
        {"provider": "openrouter", "kind": "api", "windows": [{"used": 50, "remaining": 50}]},
    ]}


def magpie_day(rows=(), *, probes=None, cause=None, truncated=False):
    return {"rows": rows, "probes": probes or {}, "cause": cause, "truncated": truncated}


def sql_step(uid, **values):
    _, payload = step(cache_write_1h_tokens=5, usd_est=0.25)
    row = dict(json.loads(payload), step_uid=uid, host="host-b", machine_key="origin-a",
               native_session_id="private-session")
    row.update(values)
    row["is_priced"] = row["usd_est"] is not None
    return [row[key] for key in ("step_uid", "host", "machine_key", "harness_key", "native_session_id",
                                 "model_key", "cache_unknown", "is_priced", "context_threshold",
                                 "input_tokens", "output_tokens", "cache_read_tokens",
                                 "cache_write_5m_tokens", "cache_write_1h_tokens", "usd_est")]


def aggregate_response(snapshot, groups=(), metadata=META):
    meta = dict(zip(("fact_step_max_ts_utc", "antigravity_max_ts_utc", "dim_repo_known_pct",
                     "target_date_fact_step_max_ts_utc", "antigravity_latest_in_report"), metadata))
    return {"snapshot": snapshot, "rows": [
        *groups, record("meta", **meta), record("source_freshness", **SOURCE_FRESH),
        record("machine_freshness", machine_key="origin-a", display_name="host-b",
               claude=None, codex=metadata[3]),
    ]}


def write_native_index(path, bindings, *, version=(66, 43)):
    schema, parser = version
    with closing(sqlite3.connect(path)) as db, db:
        db.execute(f"PRAGMA user_version = {schema}")
        db.executescript("""
            CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE files (file_id INTEGER PRIMARY KEY, cwd TEXT);
            CREATE TABLE dim_session (source INTEGER PRIMARY KEY, harness TEXT, native_id TEXT, first_ts, last_ts);
            CREATE INDEX session_native ON dim_session (harness, native_id);
        """)
        db.execute("INSERT INTO meta VALUES ('cache_version', ?)", (str(parser),))
        db.executemany("INSERT INTO files VALUES (?, ?)",
                       ((source, cwd) for source, (_, _, cwd) in enumerate(bindings, 1)))
        db.executemany("INSERT INTO dim_session VALUES (?, ?, ?, NULL, NULL)",
                       ((source, harness, native_id)
                        for source, (harness, native_id, _) in enumerate(bindings, 1)))


def write_workspace_origin(directory, namespace, hostname=None):
    (directory / "analytics-namespace").write_text(json.dumps({
        "format": "semon-producer-1", "namespace": namespace, "origin_incarnation": "producer-" + "c" * 64,
    }), encoding="utf-8")
    if hostname is not None:
        (directory / "facts.json").write_text(json.dumps({"hostname": hostname}), encoding="utf-8")


class MagpieDigestTests(unittest.TestCase):
    def test_truncated_aggregate_pages_restart_when_the_snapshot_changes(self):
        old_rows = [step(usd_est=1), step(usd_est=2)]
        new_rows = [step(usd_est=3), step(usd_est=4), step(usd_est=5)]
        pages = [
            {"truncated": True},
            {"snapshot": "1", "rows": old_rows},
            {"snapshot": "2", "rows": new_rows[2:]},
            {"truncated": True},
            {"snapshot": "2", "rows": new_rows[:2]},
            {"snapshot": "2", "rows": new_rows[2:]},
            {"snapshot": "2", "rows": []},
        ]
        with (patch.object(digest, "AGGREGATE_PAGE_SIZE", 2),
              patch.object(subprocess, "run", side_effect=[
                  subprocess.CompletedProcess([], 0, stdout=json.dumps(page)) for page in pages
              ]) as run):
            aggregate, steps, cause = digest.report_rows("semon", (20261202,), 20261202)
        self.assertEqual(aggregate, {"snapshot": "2", "rows": new_rows})
        self.assertEqual(steps, [])
        self.assertIsNone(cause)
        first_page = digest.SQL + "ORDER BY kind, payload LIMIT 2 OFFSET 0\n"
        second_page = digest.SQL + "ORDER BY kind, payload LIMIT 2 OFFSET 2\n"
        queries = [entry.args[0][3] for entry in run.call_args_list]
        self.assertEqual(queries, [digest.SQL, first_page, second_page] * 2 + [digest.TODAY_STEPS_SQL])

    def test_truncated_aggregate_page_halves_limit_at_the_same_offset(self):
        rows = [step(usd_est=cost) for cost in range(751)]
        pages = [
            {"snapshot": "1", "truncated": True},
            {"snapshot": "1", "rows": rows[:500]},
            {"snapshot": "1", "truncated": True, "rows": rows[500:510]},
            {"snapshot": "1", "rows": rows[500:750]},
            {"snapshot": "1", "rows": rows[750:]},
            {"snapshot": "1", "rows": []},
        ]
        with patch.object(subprocess, "run", side_effect=[
            subprocess.CompletedProcess([], 0, stdout=json.dumps(page)) for page in pages
        ]) as run:
            aggregate, steps, cause = digest.report_rows("semon", (20261202,), 20261202)
        page_queries = [digest.SQL + f"ORDER BY kind, payload LIMIT {limit} OFFSET {offset}\n"
                        for limit, offset in ((500, 0), (500, 500), (250, 500), (250, 750))]
        self.assertEqual([entry.args[0][3] for entry in run.call_args_list],
                         [digest.SQL, *page_queries, digest.TODAY_STEPS_SQL])
        self.assertEqual(aggregate, {"snapshot": "1", "rows": rows})
        self.assertEqual(steps, [])
        self.assertIsNone(cause)

    def test_daily_step_pages_keep_every_row_and_use_the_last_uid_as_cursor(self):
        pages = [{"snapshot": "1", "rows": [sql_step("uid/resp_1"), sql_step("uid/resp_2")]},
                 {"snapshot": "1", "rows": [sql_step("uid/resp_3")]}]
        with (patch.object(digest, "STEP_PAGE_SIZE", 2),
              patch.object(digest, "query", side_effect=pages) as query):
            rows = list(digest.today_steps("semon", 20261202))
        self.assertEqual([call.args[2] for call in query.call_args_list], [(20261202, ""), (20261202, "uid/resp_2")])
        self.assertEqual([row["step_uid"] for _, row in rows], ["uid/resp_1", "uid/resp_2", "uid/resp_3"])
        self.assertEqual(sum(row["total_tokens"] for _, row in rows), 495)

    def test_truncated_step_page_halves_limit_and_retries_same_cursor(self):
        pages = [{"truncated": True}, {"snapshot": "1", "rows": [sql_step("uid/a")]}]
        with (patch.object(digest, "STEP_PAGE_SIZE", 8), patch.object(digest, "query", side_effect=pages) as query):
            rows = list(digest.today_steps("semon", 20261202))
        self.assertEqual([row["step_uid"] for _, row in rows], ["uid/a"])
        self.assertEqual([call.args[2] for call in query.call_args_list], [(20261202, ""), (20261202, "")])
        self.assertTrue(query.call_args_list[0].args[1].rstrip().endswith("LIMIT 8"))
        self.assertTrue(query.call_args_list[1].args[1].rstrip().endswith("LIMIT 4"))

    def test_unrecoverable_step_truncation_preserves_aggregate_totals(self):
        aggregate = aggregate_response("1", [step(usd_est=0.25), anti(calls=2, usd_est=3)])
        with (patch.object(digest, "STEP_PAGE_SIZE", 1),
              patch.object(digest, "query", side_effect=[aggregate, {"truncated": True}])):
            response, steps, cause = digest.report_rows("semon", (), 20261202)
        self.assertIsNone(steps)
        self.assertEqual(cause, "warehouse step query exceeded response limit")
        report = readout(response["rows"][:2], magpie=magpie_day([gateway_call()]),
                         step_coverage_cause=cause, route_steps=steps)
        self.assertEqual(report["by_route"], [])
        self.assertEqual(report["by_lane"][0]["total_tokens"], 320)
        self.assertEqual(report["by_lane"][0]["usd_est"], 3.25)
        models = {row["harness"]: (row["total_tokens"], row["usd_est"])
                  for row in report["by_harness_model"]}
        self.assertEqual(models, {"antigravity": (160, 3), "codex": (160, 0.25)})
        views = report["antigravity_views"]
        self.assertEqual(views["list_equivalent"]["today"]["usd_est"], 3)
        self.assertEqual(views["digest_headline_view"]["today_fact_step"]["usd_est"], 0.25)
        ultra = report["freshness"]["routes"][0]
        self.assertEqual(ultra["route"], "google_ultra")
        self.assertEqual(ultra["calls_today"], 2)
        self.assertEqual(ultra["last_call_utc"], ANTI_TS)
        self.assertEqual(report["reconciliation"]["status"], "coverage_unknown")
        self.assertEqual(report["reconciliation"]["cause"], cause)

    def test_step_query_failure_preserves_aggregate_and_degrades_coverage(self):
        aggregate = aggregate_response("1", [record("step", date_key=20261202, repo_key=SEMON_REPO,
            harness_key="codex", model_key="gpt-6.2-sol", cache_unknown=False, context_threshold=0,
            input_tokens=100, output_tokens=20, cache_read_tokens=30, cache_write_tokens=10,
            total_tokens=160, usd_est=0.25)])
        for failure in (RuntimeError("warehouse unavailable"),
                        subprocess.TimeoutExpired("semon", 10)):
            with self.subTest(failure=type(failure).__name__):
                output = io.StringIO()
                with (patch("sys.argv", ["digest", "--date", str(TODAY), "--no-agy-poll",
                                          "--no-analytics-manifest", "--no-magpie", "--ag-log-glob", NO_LOGS]),
                      patch.object(digest, "query", side_effect=[aggregate, failure]),
                      patch.object(digest, "read_magpie") as read_magpie,
                      redirect_stdout(output)):
                    digest.main()
                read_magpie.assert_not_called()
                report = json.loads(output.getvalue())
                self.assertEqual(report["by_harness_model"][0]["total_tokens"], 160)
                self.assertEqual(report["by_harness_model"][0]["usd_est"], 0.25)
                self.assertEqual(report["pricing_coverage"]["total_tokens"], 160)
                self.assertEqual(report["reconciliation"]["status"], "coverage_unknown")
                self.assertEqual(report["reconciliation"]["cause"], "warehouse step query failed")
                self.assertTrue(all(row["status"] == "coverage_unknown"
                                    for row in report["reconciliation"]["by_host"].values()))
                self.assertEqual(report["by_route"], [])

    def test_step_pagination_retries_from_the_start_after_a_publish(self):
        pages = [
            {"snapshot": "1", "rows": []},
            {"snapshot": "1", "rows": [sql_step("uid/discarded")]},
            {"snapshot": "2", "rows": []},
            {"snapshot": "2", "rows": []},
            {"snapshot": "2", "rows": [sql_step("uid/resp_1")]},
            {"snapshot": "2", "rows": [sql_step("uid/resp_2")]},
            {"snapshot": "2", "rows": []},
        ]
        with (patch.object(digest, "STEP_PAGE_SIZE", 1),
              patch.object(digest, "query", side_effect=pages) as query):
            aggregate, steps, cause = digest.report_rows("semon", (), 20261202)
        self.assertEqual(aggregate["snapshot"], "2")
        self.assertIsNone(cause)
        self.assertEqual([row["step_uid"] for _, row in steps], ["uid/resp_1", "uid/resp_2"])
        self.assertEqual([call.args[2] for call in query.call_args_list], [
            (), (20261202, ""), (20261202, "uid/discarded"),
            (), (20261202, ""), (20261202, "uid/resp_1"), (20261202, "uid/resp_2"),
        ])

    def test_step_pagination_marks_coverage_unknown_after_three_inconsistent_attempts(self):
        provisional_row = sql_step("uid/resp_1")
        aggregate_row = record("step", date_key=20261202, repo_key=SEMON_REPO, harness_key="codex",
                               model_key="gpt-6.2-sol", cache_unknown=False, context_threshold=0,
                               input_tokens=100, output_tokens=20, cache_read_tokens=30,
                               cache_write_5m_tokens=15, cache_write_1h_tokens=0,
                               cache_write_tokens=15, total_tokens=165, usd_est=0.25)
        aggregate = {"snapshot": "2", "rows": [aggregate_row]}
        pages = [{"snapshot": "1", "rows": [aggregate_row]}, {"snapshot": "2", "rows": []},
                 aggregate, {"snapshot": "2", "rows": [provisional_row]}, {"snapshot": "3", "rows": []},
                 aggregate, {"snapshot": "2", "rows": [provisional_row]}, {"snapshot": "3", "rows": []}]
        with (patch.object(digest, "STEP_PAGE_SIZE", 1),
              patch.object(digest, "query", side_effect=pages) as query):
            aggregate, steps, cause = digest.report_rows("semon", (), 20261202)
        self.assertEqual(query.call_count, 8)
        self.assertEqual(steps, [])
        report = readout(aggregate["rows"] + steps, magpie=magpie_day([gateway_call()]),
                         step_coverage_cause=cause, route_steps=steps)
        self.assertEqual(report["by_route"], [])
        self.assertEqual(report["reconciliation"]["status"], "coverage_unknown")
        self.assertEqual(report["reconciliation"]["by_host"]["host-b"]["status"], "coverage_unknown")
        self.assertEqual(report["reconciliation"]["cause"], "warehouse snapshot changed during step pagination")
        self.assertEqual(report["by_harness_model"][0]["total_tokens"], 165)
        self.assertEqual(report["by_harness_model"][0]["usd_est"], 0.25)
        self.assertEqual(report["by_lane"][0]["total_tokens"], 165)
        self.assertEqual(report["by_lane"][0]["usd_est"], 0.25)
        self.assertEqual(report["pricing_coverage"]["total_tokens"], 165)
        self.assertEqual(report["top_drivers_today"][0]["tokens"], 165)
        self.assertEqual(report["top_drivers_today"][0]["usd_est"], 0.25)
        self.assertEqual(report["antigravity_views"]["digest_headline_view"]["today_fact_step"]["usd_est"], 0.25)
        self.assertGreater(report["eod_projection"]["fact_step_non_kiro_projected_eod_usd_est"], 0.25)
        self.assertGreater(report["eod_projection"]["projected_eod_tokens"], 165)
        self.assertIn(cause, report["freshness"]["today_coverage_label"])
        counts = report["reconciliation"]["by_host"]["host-b"]
        self.assertIsNone(counts["harness_calls"])
        self.assertIsNone(counts["matched_calls"])
        self.assertIsNone(counts["unmatched_harness_calls"])
        self.assertIsNone(counts["gap_calls"])
        self.assertEqual(counts["gateway_harness_calls"], 1)
        self.assertEqual(counts["status"], "coverage_unknown")
        rendered = io.StringIO()
        with redirect_stdout(rendered):
            digest.render_markdown(report)
        self.assertIn("unknown warehouse", rendered.getvalue())
        self.assertIn("gap unknown", rendered.getvalue())
        self.assertNotIn("0 warehouse", rendered.getvalue())
        self.assertNotIn("gap +1", rendered.getvalue())

    def test_cli_prices_proxy_and_range_route_steps(self):
        proxy = {"model_key": "onsager/codex/gpt-6.2-sol", "context_threshold": 272000,
                 "cache_write_1h_tokens": 0, "usd_est": None}
        ranged = {"harness_key": "claude", "model_key": "claude-haiku-5-5", "cache_unknown": True,
                  "context_threshold": 100000, "cache_write_1h_tokens": 0, "usd_est": None}
        responses = [aggregate_response("2", [step(**proxy), step(**ranged)]),
                     {"snapshot": "2", "rows": [sql_step("uid/resp_1", **proxy),
                                                 sql_step("uid/msg_1", **ranged)]}]
        output = io.StringIO()
        with (patch("sys.argv", ["digest", "--date", str(TODAY), "--no-agy-poll",
                                "--no-analytics-manifest", "--no-magpie", "--ag-log-glob", NO_LOGS]),
              patch.object(digest, "query", side_effect=responses), redirect_stdout(output)):
            digest.main()
        report = json.loads(output.getvalue())
        routes = {row["route"]: row for row in report["by_route"]}
        self.assertEqual(set(routes), {"unmatched:codex", "unmatched:claude"})
        self.assertEqual(routes["unmatched:codex"]["usd_est"], 0.000706)
        self.assertEqual(routes["unmatched:claude"]["usd_range"], [0.000055, 0.0001])
        lane = report["by_lane"][0]
        self.assertEqual(sum(row["tokens"] for row in routes.values()), lane["total_tokens"])
        self.assertEqual(sum(row["usd_est"] for row in routes.values()), lane["usd_est"])

    def test_cli_uses_warehouse_hosts_for_antigravity_t3_and_google_ultra(self):
        fresh, stale = SOURCE_FRESH["antigravity_latest_turn_utc"], ANTI_TS
        aggregate = aggregate_response("1", [anti(host="warehouse-host"), anti(host="other-origin")])
        aggregate["rows"][-1:] = [
            record("machine_freshness", machine_key="origin-a", display_name="warehouse-host",
                   claude=None, codex=None, antigravity=fresh),
            record("machine_freshness", machine_key="origin-b", display_name="other-origin",
                   claude=None, codex=None, antigravity=stale),
            record("machine_freshness", machine_key="origin-c", display_name="transcript-only",
                   claude=None, codex=None, antigravity=fresh),
            record("t3_freshness", machine_key="t3-host", materialized_at=fresh, latest_run_at=stale),
            record("t3_freshness", machine_key="t3-remote", materialized_at=None, latest_run_at=stale),
        ]
        output = io.StringIO()
        argv = ["digest", "--date", str(TODAY), "--no-agy-poll",
                "--no-analytics-manifest", "--no-magpie", "--ag-log-glob", NO_LOGS]
        with (patch("sys.argv", argv), patch.object(digest, "datetime", wraps=datetime) as clock,
              patch.object(digest, "query", side_effect=[aggregate, {"snapshot": "1", "rows": []}]),
              redirect_stdout(output)):
            clock.now.return_value = GENERATED
            digest.main()

        report = json.loads(output.getvalue())
        harnesses = report["freshness"]["harnesses"]
        antigravity = {row["host"]: row for row in harnesses if row["harness"] == "antigravity"}
        t3 = {row["host"]: row for row in harnesses if row["harness"] == "t3"}
        self.assertEqual(set(antigravity), {"warehouse-host", "other-origin", "transcript-only"})
        self.assertEqual(antigravity["warehouse-host"]["machine_key"], "origin-a")
        self.assertEqual(antigravity["warehouse-host"]["status"], "fresh")
        self.assertEqual(set(t3), {"t3-host", "t3-remote"})
        self.assertEqual(t3["t3-host"]["last_ingest_utc"], fresh)
        self.assertEqual(t3["t3-remote"]["last_ingest_utc"], stale)
        for row in (antigravity["other-origin"], t3["t3-remote"]):
            self.assertEqual(row["status"], "stale")
            self.assertTrue(row["cause"])
        for rows in (report["by_route"], report["freshness"]["routes"]):
            google_ultra = next(row for row in rows if row["route"] == "google_ultra")
            self.assertEqual(google_ultra["hosts"], ["other-origin", "warehouse-host"])

    def test_warehouse_host_fallbacks_when_source_rows_lack_hosts(self):
        machines = [("origin-a", "warehouse-host", None, None),
                    ("origin-b", "other-origin", None, None, None)]
        for origins, local_host, harness_host, route_hosts in (
            (machines, None, "unknown", []),
            (machines[:1], None, "warehouse-host", ["warehouse-host"]),
            (machines, "explicit-host", "explicit-host", ["explicit-host"]),
        ):
            with self.subTest(origins=origins, local_host=local_host):
                report = readout([anti()], machines=origins, local_host=local_host)
                freshness = report["freshness"]
                self.assertEqual(
                    {row["harness"]: row["host"] for row in freshness["harnesses"]
                     if row["harness"] in ("antigravity", "t3")},
                    {"antigravity": harness_host, "t3": harness_host},
                )
                self.assertEqual(freshness["routes"][0]["hosts"], route_hosts)
                self.assertEqual(report["by_route"][0]["hosts"], [harness_host])

        machines[1] = ("origin-b", "other-origin", None, None, ANTI_TS)
        report = readout([anti()], machines=machines)
        self.assertEqual(report["freshness"]["routes"][0]["hosts"], ["other-origin"])
        self.assertEqual(report["by_route"][0]["hosts"], ["other-origin"])

    def test_cli_reads_magpie_after_validating_warehouse_snapshot(self):
        events = []

        def query(_semon, sql, _params, *, cache=None):
            if sql == digest.SQL:
                events.append("aggregate")
                return aggregate_response("1", [step(usd_est=0.25)])
            events.append("steps")
            return {"snapshot": "1", "rows": [sql_step("uid/resp_1", cache_write_1h_tokens=0)]}

        def read_magpie(*args, **kwargs):
            calls = [gateway_call(native_session="private-session", response_id="resp_1")] if "steps" in events else []
            events.append("magpie")
            return magpie_day(calls)

        argv = ["digest", "--date", str(TODAY), "--no-agy-poll",
                "--no-analytics-manifest", "--no-magpie", "--ag-log-glob", NO_LOGS]
        output = io.StringIO()
        with (patch("sys.argv", argv), patch.object(digest, "query", side_effect=query),
              patch.object(digest, "read_magpie", side_effect=read_magpie), redirect_stdout(output)):
            digest.main()
        self.assertEqual(events, ["aggregate", "steps", "magpie"])
        report = json.loads(output.getvalue())
        self.assertEqual(report["reconciliation"]["status"], "available")
        self.assertEqual([(row["route"], row["usd_est"]) for row in report["by_route"]],
                         [("magpie:codex", 0.25)])

        with (patch("sys.argv", argv),
              patch.object(digest, "query", side_effect=ValueError("warehouse unavailable")),
              patch.object(digest, "read_magpie") as magpie, redirect_stderr(io.StringIO()),
              self.assertRaises(SystemExit) as failure):
            digest.main()
        self.assertEqual(failure.exception.code, 1)
        magpie.assert_not_called()

    def test_cli_retries_metadata_with_aggregate_after_publish(self):
        responses = [aggregate_response("1", metadata=[None, None, 0, None, None]),
                     {"snapshot": "2", "rows": []},
                     aggregate_response("2", [step(usd_est=0.25)]),
                     {"snapshot": "2", "rows": [sql_step("uid/resp_1", cache_write_1h_tokens=0)]}]
        output = io.StringIO()
        with (patch("sys.argv", ["digest", "--date", str(TODAY), "--no-agy-poll",
                                "--no-analytics-manifest", "--no-magpie", "--ag-log-glob", NO_LOGS]),
              patch.object(digest, "query", side_effect=responses) as query, redirect_stdout(output)):
            digest.main()
        self.assertEqual([call.args[1] for call in query.call_args_list],
                         [digest.SQL, digest.TODAY_STEPS_SQL] * 2)
        self.assertIn(digest.META_SQL, digest.SQL)
        report = json.loads(output.getvalue())
        self.assertEqual(report["freshness"]["snapshot"], "2")
        self.assertEqual(report["freshness"]["target_date_fact_step_max_ts_utc"], FACT_TS)
        self.assertEqual(report["by_lane"][0]["total_tokens"], 160)
        self.assertEqual(report["by_lane"][0]["usd_est"], 0.25)
        projection = report["eod_projection"]
        fraction = digest.elapsed_fraction(FACT_TS, TODAY)
        self.assertEqual(projection["projected_eod_tokens"], 160 / fraction)
        self.assertEqual(projection["fact_step_non_kiro_projected_eod_usd_est"], 0.25 / fraction)

    def test_manifest_keeps_all_origins_and_uses_lowest_active_backfill(self):
        def inventory(after):
            return json.dumps({"cursor": {"phase": "inventory", "snapshot": 100,
                                         "after": f"warehouse-source/{after}",
                                         "through": "warehouse-source/100"}})
        checkpoints = {"origin-local": json.dumps({"cursor": {"phase": "incremental", "after": 55}}),
                       "origin-first-remote": inventory(85), "origin-second-remote": inventory(20)}
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            path.write_text(json.dumps({"checkpoints": checkpoints,
                                        "origin_identities": dict.fromkeys(checkpoints, {})}))
            manifest = digest.read_analytics_manifest(path)
        self.assertEqual(set(manifest["origin_cursors"]), set(checkpoints))
        self.assertEqual(manifest["origin_cursors"]["origin-local"]["after_ordinal"], 55)
        self.assertEqual(manifest["warehouse_cursor_phase"], manifest["origin_cursors"]["origin-second-remote"])
        self.assertEqual(readout([], manifest=manifest)["freshness"]["window_coverage_label"],
                         "partial: backfill 20% done")

    def test_route_join_preserves_exact_tokens_and_cost_and_uses_alias_only_as_fallback(self):
        steps = [
            step(host="host-b", native_session_id="same", step_uid="prefix/resp_1", usd_est=2.11),
            step(host="host-a", native_session_id="same", step_uid="prefix/msg_1", usd_est=3.19,
                 harness_key="claude", model_key="claude-sonnet-5-5"),
            step(host="host-b", native_session_id="other", step_uid="prefix/resp_1", usd_est=5.47),
            step(host="host-b", native_session_id="other", step_uid="prefix/resp_2"),
        ]
        gateway = [
            gateway_call("kiro", session="same", response_id="resp_1"),
            gateway_call(native_session="same", response_id="resp_1"),
            gateway_call("copilot", host="host-a", native_session="differed", session="same",
                         response_id="msg_1", access="api"),
        ]
        result = readout([*steps, anti(calls=3, usd_est=12)], magpie=magpie_day(gateway), local_host="host-b")
        routes = {row["route"]: row for row in result["by_route"]}
        self.assertEqual(set(routes), {"google_ultra", "magpie:codex", "magpie:copilot", "direct:codex"})
        self.assertEqual(routes["magpie:codex"]["calls"], 1)
        self.assertEqual(routes["magpie:copilot"]["access"], "api")
        self.assertEqual(routes["direct:codex"]["calls"], 2)
        self.assertEqual(routes["google_ultra"]["calls"], 3)
        metered = [row for route, row in routes.items() if route != "google_ultra"]
        self.assertEqual(sum(row["tokens"] for row in metered), 640)
        self.assertEqual(sum(row["calls"] for row in metered), len(steps))
        self.assertAlmostEqual(sum(row["usd_est"] for row in metered),
                               result["antigravity_views"]["digest_headline_view"]["today_fact_step"]["usd_est"],
                               places=9)
        for cause in ("truncated", None):
            with self.subTest(cause=cause):
                partial = readout([*steps, anti(calls=3, usd_est=12)],
                                  magpie=magpie_day(gateway, truncated=True, cause=cause))
                self.assertTrue(partial["reconciliation"]["truncated"])
                self.assertEqual(partial["reconciliation"]["status"], "coverage_unknown")
                self.assertEqual(partial["reconciliation"]["cause"],
                                 cause or "Magpie daily usage rows were truncated")
                routes = {row["route"]: row for row in partial["by_route"]}
                self.assertEqual(set(routes), {"google_ultra", "unmatched:codex", "unmatched:claude"})
                self.assertEqual(routes["google_ultra"]["access"], "subscription")
                self.assertEqual(routes["google_ultra"]["calls"], 3)

    def test_route_join_leaves_a_gateway_row_shared_by_two_origins_unmatched(self):
        machines = [("origin-a", "host-b", None, FACT_TS),
                    ("origin-b", "host-a", None, FACT_TS)]
        gateway = gateway_call(native_session="shared", session="alias", response_id="resp_1")
        for second_session in ("shared", "alias"):
            with self.subTest(second_session=second_session):
                steps = [step(machine_key="origin-a", host="host-b", native_session_id="shared",
                              step_uid="origin-a/resp_1", usd_est=0.25),
                         step(machine_key="origin-b", host="host-a", native_session_id=second_session,
                              step_uid="origin-b/resp_1", usd_est=0.50)]
                report = readout(steps, machines=machines, magpie=magpie_day([gateway]))
                self.assertEqual(sum(row["total_tokens"] for row in report["by_lane"]), 320)
                headline = report["antigravity_views"]["digest_headline_view"]["today_fact_step"]
                self.assertEqual(headline["usd_est"], 0.75)
                route, = report["by_route"]
                self.assertEqual((route["route"], route["access"]), ("unmatched:codex", "unknown"))
                self.assertEqual((route["calls"], route["tokens"], route["usd_est"]), (2, 320, 0.75))
                by_host = report["reconciliation"]["by_host"]
                for origin, host, *_ in machines:
                    counts = by_host[host]
                    self.assertEqual(counts["machine_key"], origin)
                    self.assertEqual(counts["harness_calls"], 1)
                    self.assertEqual(counts["matched_calls"], 0)
                    self.assertIsNone(counts["gap_calls"])
                    self.assertEqual(counts["status"], "coverage_unknown")
                    self.assertEqual(counts["cause"], "ambiguous gateway match across multiple warehouse steps/origins")

    def test_route_join_rejects_duplicate_gateway_keys_at_the_selected_precedence(self):
        for identity in ("native_session", "session"):
            with self.subTest(identity=identity):
                gateway = [gateway_call(response_id="resp_1", **{identity: "shared"}) for _ in range(2)]
                if identity == "native_session":
                    gateway.append(gateway_call("kiro", session="shared", response_id="resp_1"))
                report = readout([step(machine_key="origin-a", host="host-b", native_session_id="shared",
                                       step_uid="origin-a/resp_1", usd_est=0.25)], magpie=magpie_day(gateway))
                self.assertEqual([row["route"] for row in report["by_route"]], ["unmatched:codex"])
                counts = report["reconciliation"]["by_host"]["host-b"]
                self.assertEqual(counts["matched_calls"], 0)
                self.assertEqual(counts["status"], "coverage_unknown")
                self.assertEqual(counts["cause"], "multiple gateway rows share a session and response ID")

    def assert_unmatched_codex_route(self, report, cause):
        route, = report["by_route"]
        self.assertEqual((route["route"], route["access"], route["tokens"], route["usd_est"]),
                         ("unmatched:codex", "unknown", 160, 1.0))
        counts = report["reconciliation"]["by_host"]["host-b"]
        self.assertEqual(counts["matched_calls"], 0)
        self.assertIsNone(counts["gap_calls"])
        self.assertEqual(counts["status"], "coverage_unknown")
        self.assertEqual(counts["cause"], cause)

    def test_route_join_leaves_spend_unmatched_when_gateway_response_id_is_missing(self):
        row = step(machine_key="origin-a", host="host-b", native_session_id="s1",
                   step_uid="origin-a/resp_1", usd_est=1.0)
        for identity in ({}, {"response_id": " "}, {"response_id": 123}):
            with self.subTest(identity=identity):
                report = readout([row], magpie=magpie_day([gateway_call(native_session="s1", **identity)]))
                self.assert_unmatched_codex_route(
                    report, "gateway rows lack session or response ID needed for route attribution")

    def test_route_join_leaves_spend_unmatched_when_gateway_session_is_missing(self):
        row = step(machine_key="origin-a", host="host-b", native_session_id="s1",
                   step_uid="origin-a/resp_1", usd_est=1.0)
        report = readout([row], magpie=magpie_day([gateway_call(response_id="resp_1")]))
        self.assert_unmatched_codex_route(
            report, "gateway rows lack session or response ID needed for route attribution")

    def test_route_join_leaves_spend_unmatched_when_warehouse_identity_is_missing(self):
        gateway = magpie_day([gateway_call(native_session="s1", response_id="resp_1")])
        for identity in ({"step_uid": "origin-a/resp_1"}, {"native_session_id": "s1", "step_uid": "origin-a/"}):
            with self.subTest(identity=identity):
                row = step(machine_key="origin-a", host="host-b", usd_est=1.0, **identity)
                self.assert_unmatched_codex_route(
                    readout([row], magpie=gateway),
                    "warehouse step lacks session or response ID needed for route attribution")

    def test_route_join_decodes_the_warehouse_response_id_once(self):
        report = readout(
            [step(host="host-b", native_session_id="session", step_uid="prefix/resp_%252F%2F")],
            magpie=magpie_day([gateway_call(native_session="session", response_id="resp_%2F/")]),
        )
        self.assertEqual([row["route"] for row in report["by_route"]], ["magpie:codex"])

    def test_two_layer_freshness_and_per_host_reconciliation(self):
        old = "2026-12-02T10:00:00Z"
        machines = [("origin-local", "host-b", old, old),
                    ("origin-remote", "host-a", "2026-12-02T14:30:00Z", old),
                    ("origin-draining", "host-c", old, None)]
        manifest = {**FRESH_MANIFEST, "origin_cursors": {
            "origin-local": {"phase": "incremental"}, "origin-remote": {"phase": "incremental"},
            "origin-draining": {"phase": "inventory", "backfill_pct": 37},
        }}
        gateway = [gateway_call(native_session="local", response_id="resp_1"),
                   gateway_call("typesafe", access="api"),
                   gateway_call("typesafe", host="gateway-only"),
                   gateway_call("codex", host="host-a", stamp="2026-12-02T14:55:00Z"),
                   gateway_call("copilot", host="host-b", stamp=old, agent="claude"),
                   gateway_call("copilot", host="host-c", agent="claude")]
        kiro_probe = gateway_call("kiro", host="host-c", stamp="2026-12-01T02:48:06.123456789Z")
        rows = [step(host="host-b", native_session_id="local", step_uid="some/resp_1", usd_est=2),
                anti(calls=2, usd_est=3)]
        report = readout(rows, machines=machines, manifest=manifest, local_host="host-b",
                         magpie=magpie_day(gateway, probes={"kiro": kiro_probe, "grok": None}))
        self.assertEqual(len(report["freshness"]["harnesses"]), 8)
        freshness = {(r["host"], r["harness"]): r for r in report["freshness"]["harnesses"]}
        self.assertEqual(freshness[("host-b", "claude")]["status"], "quiet")
        self.assertEqual(freshness[("host-b", "codex")]["status"], "stale")
        self.assertIn("250m", freshness[("host-b", "codex")]["cause"])
        self.assertEqual(freshness[("host-a", "claude")]["status"], "fresh")
        self.assertEqual(freshness[("host-a", "codex")]["status"], "fresh")
        self.assertEqual(freshness[("host-a", "codex")]["cause"],
                         "latest gateway call is within the 10m flush grace")
        self.assertEqual(freshness[("host-c", "codex")]["cause"], "inventory backfill 37% done")
        routes = {r["route"]: r for r in report["freshness"]["routes"]}
        self.assertEqual(routes["magpie:kiro"]["status"], "quiet")
        self.assertEqual(routes["magpie:kiro"]["last_call_utc"], "2026-12-01T02:48:06.123456Z")
        self.assertEqual(routes["magpie:kiro"]["calls_today"], 0)
        self.assertEqual(routes["magpie:openrouter"]["status"], "coverage_unknown")
        self.assertEqual(routes["magpie:codex"]["status"], "fresh")
        self.assertEqual(routes["google_ultra"]["calls_today"], 2)
        counts = report["reconciliation"]["by_host"]
        self.assertEqual(counts["host-b"], {
            "harness_calls": 1, "gateway_harness_calls": 2, "gateway_non_harness_calls": 1,
            "matched_calls": 1, "gap_calls": 1, "unmatched_harness_calls": 0,
            "host": "host-b", "machine_key": "origin-local", "cross_host_matches": 0,
            "status": "gap", "cause": "gateway counted 1 more harness calls than the warehouse",
        })
        self.assertEqual(counts["host-a"]["status"], "ok")
        self.assertEqual(counts["host-c"]["status"], "backfill_in_progress")
        self.assertEqual(counts["gateway-only"]["gateway_non_harness_calls"], 1)
        self.assertIsNone(counts["gateway-only"]["gap_calls"])

    def test_a_shared_caller_key_keeps_the_match_on_its_warehouse_host(self):
        report = readout([step(host="host-a", native_session_id="remote", step_uid="prefix/resp_1")],
                         machines=[("origin-local", "host-b", None, FACT_TS),
                                   ("origin-remote", "host-a", None, FACT_TS)],
                         magpie=magpie_day([gateway_call(native_session="remote", response_id="resp_1")]))
        counts = report["reconciliation"]["by_host"]
        self.assertEqual(counts["host-a"]["gap_calls"], -1)
        self.assertEqual(counts["host-a"]["matched_calls"], 1)
        self.assertEqual(counts["host-a"]["status"], "gap")
        self.assertIn("different caller key", counts["host-a"]["cause"])
        self.assertEqual(counts["host-b"]["gateway_harness_calls"], 1)
        self.assertEqual(counts["host-b"]["matched_calls"], 0)

    def test_cross_host_match_does_not_make_the_caller_key_host_stale(self):
        old = "2026-12-02T10:00:00Z"
        machines = [("origin-local", "host-b", old, old), ("origin-remote", "host-a", old, FACT_TS)]
        report = readout([step(host="host-a", native_session_id="remote", step_uid="prefix/resp_1")],
                         machines=machines,
                         magpie=magpie_day([gateway_call(native_session="remote", response_id="resp_1")]))
        freshness = {(r["host"], r["harness"]): r for r in report["freshness"]["harnesses"]}
        self.assertEqual(freshness[("host-b", "codex")]["status"], "quiet")

    def test_duplicate_machine_display_names_keep_origin_cursors_and_report_ambiguity(self):
        old = "2026-12-02T10:00:00Z"
        machines = [("origin-inventory", "shared-label", old, old),
                    ("origin-incremental", "shared-label", old, old)]
        manifest = {**FRESH_MANIFEST, "origin_cursors": {
            "origin-inventory": {"phase": "inventory", "backfill_pct": 37},
            "origin-incremental": {"phase": "incremental"},
        }}
        steps = [step(machine_key=key, host="shared-label", native_session_id=key, step_uid=f"uid/resp_{i}")
                 for key, count in (("origin-inventory", 5), ("origin-incremental", 2))
                 for i in range(count)]
        gateway = [gateway_call(host="shared-label", native_session="origin-inventory", response_id="resp_0"),
                   gateway_call(host="shared-label", native_session="origin-inventory", response_id="resp_1"),
                   gateway_call(host="shared-label", native_session="origin-incremental", response_id="resp_0")]
        report = readout(steps, machines=machines, manifest=manifest, magpie=magpie_day(gateway))
        harnesses = {(row["machine_key"], row["harness"]): row
                     for row in report["freshness"]["harnesses"] if "machine_key" in row}
        self.assertEqual(harnesses[("origin-inventory", "codex")]["status"], "coverage_unknown")
        self.assertEqual(harnesses[("origin-inventory", "codex")]["cause"], "inventory backfill 37% done")
        self.assertEqual(harnesses[("origin-incremental", "codex")]["status"], "coverage_unknown")
        self.assertIn("multiple machine origins", harnesses[("origin-incremental", "codex")]["cause"])
        by_host = report["reconciliation"]["by_host"]
        self.assertEqual(by_host["shared-label"]["gateway_harness_calls"], 3)
        self.assertIsNone(by_host["shared-label"]["harness_calls"])
        for key, calls, matched in (("origin-inventory", 5, 2), ("origin-incremental", 2, 1)):
            origin = by_host[f"shared-label ({key})"]
            self.assertEqual(origin["machine_key"], key)
            self.assertEqual(origin["harness_calls"], calls)
            self.assertEqual(origin["matched_calls"], matched)
            self.assertEqual(origin["unmatched_harness_calls"], calls - matched)
            self.assertEqual(origin["status"], "coverage_unknown")
            self.assertIn("caller-key reconciliation is ambiguous", origin["cause"])

    def test_recent_codex_ingest_is_fresh_for_both_origins_with_a_shared_label(self):
        stamp = "2026-12-02T14:33:00Z"
        machines = [("origin-inventory", "shared-label", None, stamp),
                    ("origin-incremental", "shared-label", None, stamp)]
        manifest = {**FRESH_MANIFEST, "origin_cursors": {
            "origin-inventory": {"phase": "inventory", "backfill_pct": 37},
            "origin-incremental": {"phase": "incremental"},
        }}
        report = readout([], machines=machines, manifest=manifest, magpie=magpie_day())
        codex = {row["machine_key"]: (row["age_minutes"], row["status"], row["cause"])
                 for row in report["freshness"]["harnesses"] if row["harness"] == "codex"}
        self.assertEqual(codex, {
            "origin-inventory": (27, "fresh", "recent warehouse ingest; inventory backfill 37% done"),
            "origin-incremental": (27, "fresh", "recent warehouse ingest"),
        })

    def test_ambiguous_origins_keep_keys_distinct_from_literal_host_labels(self):
        machines = [("origin-a", "New host", None, None),
                    ("origin-b", "New host", None, None),
                    ("origin-c", "New host (origin-a)", None, None)]
        report = readout([], machines=machines, magpie=magpie_day())
        by_host = report["reconciliation"]["by_host"]
        self.assertEqual({key: row["machine_key"] for key, row in by_host.items()}, {
            "New host (origin-a) #2": "origin-a",
            "New host (origin-b)": "origin-b",
            "New host (origin-a)": "origin-c",
        })

    def test_received_skips_only_clear_counts_and_freshness_for_the_owned_origin(self):
        healthy = "origin-" + "a" * 64
        refused = "origin-" + "b" * 64
        for label, origins in (("host-a", []), ("workstation", [refused])):
            with self.subTest(label=label, origins=origins), TemporaryDirectory() as tmp:
                path = Path(tmp) / "analytics-manifest.json"
                path.with_name("received-status.json").write_text(json.dumps(received_status([(label, origins)])))
                keys = [healthy, *origins]
                machines = [(key, label, FACT_TS, FACT_TS, FACT_TS) for key in keys]
                steps = [step(machine_key=key, host=label, native_session_id=key, step_uid="step/resp_0")
                         for key in keys]
                calls = [gateway_call(host=label, native_session=key, response_id="resp_0") for key in keys]
                report = readout(steps, machines=machines, manifest=digest.read_analytics_manifest(path),
                                 magpie=magpie_day(calls), t3_sources=[(label, FACT_TS, FACT_TS)])
                freshness = report["freshness"]
                self.assertEqual(freshness["skipped_machines_count"], 1)
                self.assertEqual(freshness["skipped_machines"], [label])
                self.assertEqual({row["harness"]: row["status"] for row in freshness["harnesses"]
                                  if row.get("machine_key") == healthy or row["harness"] == "t3"},
                                 dict.fromkeys(("antigravity", "claude", "codex", "t3"), "fresh"))
                by_origin = {row.get("machine_key"): row for row in report["reconciliation"]["by_host"].values()}
                counts = ("harness_calls", "matched_calls", "unmatched_harness_calls")
                self.assertEqual([by_origin[healthy][key] for key in counts], [1, 1, 0])
                if origins:
                    cause = "machine was skipped in warehouse materialization"
                    self.assertEqual([by_origin[refused][key] for key in counts], [None] * 3)
                    self.assertEqual(by_origin[refused]["cause"], cause)
                    self.assertEqual([row["cause"] for row in freshness["harnesses"]
                                      if row.get("machine_key") == refused], [cause] * 3)
                    self.assertIsNone(by_origin[None]["harness_calls"])

    def test_renamed_refused_origin_has_one_machine_with_unknown_coverage(self):
        origin = "origin-" + "a" * 64
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "manifest.json"
            path.with_name("received-status.json").write_text(
                json.dumps(received_status([("new-label", [origin])]))
            )
            manifest = digest.read_analytics_manifest(path)
        machines = [(origin, "old-label", FACT_TS, FACT_TS, FACT_TS)]
        report = readout([], manifest=manifest, machines=machines, magpie=magpie_day())
        by_host = report["reconciliation"]["by_host"]
        self.assertEqual([(label, row["machine_key"]) for label, row in by_host.items()
                          if row["status"] == "coverage_unknown"], [("old-label", origin)])
        self.assertEqual(set(by_host), {"old-label"})
        freshness = report["freshness"]
        self.assertEqual({row["host"] for row in freshness["harnesses"]}, {"old-label"})
        self.assertEqual(freshness["skipped_machines_count"], 1)
        self.assertEqual(freshness["skipped_machines"], ["new-label"])
        self.assertCountEqual(
            [(row["host"], row["machine_key"], row["harness"]) for row in freshness["harnesses"]
             if row["status"] == "coverage_unknown"],
            [("old-label", origin, harness) for harness in ("antigravity", "claude", "codex")],
        )

        report = readout([], manifest=manifest, machines=machines,
                         magpie=magpie_day([gateway_call(host="new-label")]))
        by_host = report["reconciliation"]["by_host"]
        self.assertEqual(set(by_host), {"old-label", "new-label"})
        new_host = by_host["new-label"]
        self.assertIsNone(new_host.get("machine_key"))
        self.assertEqual(new_host["gateway_harness_calls"], 1)
        for key in ("gap_calls", "harness_calls", "matched_calls", "unmatched_harness_calls"):
            self.assertIsNone(new_host[key])
        self.assertEqual(new_host["status"], "coverage_unknown")
        self.assertEqual(new_host["cause"], "warehouse coverage is unavailable for this host")
        output = io.StringIO()
        with redirect_stdout(output):
            digest.render_markdown(report)
        self.assertRegex(output.getvalue(),
                         r"- new-label · unknown warehouse / 1 gateway harness calls · [^\n]*gap unknown ·")
        old_host = by_host["old-label"]
        self.assertEqual(old_host["machine_key"], origin)
        self.assertEqual(old_host["gateway_harness_calls"], 0)
        self.assertEqual(old_host["status"], "coverage_unknown")
        self.assertEqual(old_host["cause"], "machine was skipped in warehouse materialization")
        self.assertEqual({row["host"] for row in report["freshness"]["harnesses"]}, {"old-label"})

    def test_refused_enrollment_sharing_an_active_label_leaves_gateway_calls_unassigned(self):
        healthy = "origin-" + "a" * 64
        refused = "origin-" + "b" * 64
        for label, origins, codex_stamp in (("new-label", [refused], "2026-12-02T10:00:00Z"),
                                            ("host-a", [], None)):
            with self.subTest(label=label), TemporaryDirectory() as tmp:
                path = Path(tmp) / "manifest.json"
                path.with_name("received-status.json").write_text(
                    json.dumps(received_status([(label, origins)]))
                )
                manifest = digest.read_analytics_manifest(path)
                machines = [(healthy, label, FACT_TS, codex_stamp)]
                if origins:
                    machines.append((refused, "old-label", FACT_TS, FACT_TS))
                steps = [step(machine_key=healthy, host=label, native_session_id="healthy", step_uid=f"step/{uid}")
                         for uid in ("resp_0", "resp_1")]
                calls = [gateway_call(host=label, stamp="2026-12-02T09:00:00Z",
                                      native_session="healthy", response_id="resp_0")]
                calls.extend(gateway_call(host=label, native_session="refused", response_id=uid)
                             for uid in ("resp_2", "resp_3"))
                report = readout(steps, machines=machines, manifest=manifest, magpie=magpie_day(calls))
                by_host = report["reconciliation"]["by_host"]
                origin = by_host[f"{label} ({healthy})"]
                caller = by_host[label]
                self.assertEqual(origin["machine_key"], healthy)
                self.assertEqual(origin["harness_calls"], 2)
                self.assertEqual(origin["matched_calls"], 1)
                self.assertEqual(origin["unmatched_harness_calls"], 1)
                self.assertIsNone(origin["gateway_harness_calls"])
                self.assertIsNone(origin["gateway_non_harness_calls"])
                self.assertIsNone(caller.get("machine_key"))
                self.assertEqual(caller["gateway_harness_calls"], 3)
                for row in (origin, caller):
                    self.assertIsNone(row["gap_calls"])
                    self.assertEqual(row["status"], "coverage_unknown")
                    self.assertIn("a skipped enrollment shares display_name", row["cause"])
                harnesses = {row["harness"]: (row["status"], row["cause"])
                             for row in report["freshness"]["harnesses"] if row.get("machine_key") == healthy}
                self.assertEqual(harnesses["codex"], (
                    "coverage_unknown", "a skipped enrollment shares display_name; callerKeyName is ambiguous"))
                self.assertEqual(harnesses["claude"], ("fresh", "recent warehouse ingest"))
                if origins:
                    old_host = by_host["old-label"]
                    self.assertEqual(old_host["machine_key"], refused)
                    self.assertEqual(old_host["status"], "coverage_unknown")
                    self.assertEqual(old_host["cause"], "machine was skipped in warehouse materialization")

    def test_skipped_machine_without_dim_row_is_reported_with_or_without_gateway_calls(self):
        label = "mac-mini"
        manifest = {**FRESH_MANIFEST, "skipped_entries": [{"label": label, "origins": []}]}
        cause = "machine was skipped in warehouse materialization"
        for calls, expected_count in (([], 0), ([gateway_call(host=label)], 1)):
            with self.subTest(gateway_calls=expected_count):
                report = readout([], manifest=manifest, magpie=magpie_day(calls))
                rows = [row for row in report["freshness"]["harnesses"] if row["host"] == label]
                self.assertEqual({row["harness"] for row in rows}, {"claude", "codex"})
                for row in rows:
                    self.assertEqual(row["machine_key"], None)
                    self.assertIsNone(row["last_ingest_utc"])
                    self.assertIsNone(row["age_minutes"])
                    self.assertEqual(row["status"], "coverage_unknown")
                    self.assertEqual(row["cause"], cause)
                host = report["reconciliation"]["by_host"][label]
                self.assertEqual(host["status"], "coverage_unknown")
                self.assertEqual(host["cause"], cause)
                self.assertEqual(host["gateway_harness_calls"], expected_count)

    def test_free_text_host_labels_match_skipped_hosts_and_gateway(self):
        manifest = {**FRESH_MANIFEST, "skipped_entries": [{"label": "New host", "origins": []}]}
        report = readout([], manifest=manifest, magpie=magpie_day([gateway_call(host="New host")]))
        by_host = report["reconciliation"]["by_host"]
        self.assertEqual(by_host["New host"]["gateway_harness_calls"], 1)
        self.assertEqual(by_host["New host"]["status"], "coverage_unknown")
        self.assertNotIn("unknown", by_host)
        host_rows = [row for row in report["freshness"]["harnesses"] if row["host"] == "New host"]
        self.assertTrue(host_rows)
        self.assertTrue(all(row["status"] == "coverage_unknown" for row in host_rows))

    def test_free_text_skipped_label_does_not_duplicate_machine_row(self):
        manifest = {**FRESH_MANIFEST, "skipped_entries": [{"label": " New  host ", "origins": []}]}
        report = readout([], machines=[("origin-a", "New host", None, None)], manifest=manifest)
        self.assertCountEqual([row["harness"] for row in report["freshness"]["harnesses"]
                               if row["host"] == "New host"],
                              ["antigravity", "claude", "codex", "t3"])
        self.assertEqual(list(report["reconciliation"]["by_host"]), ["New host (origin-a)"])

    def test_multiline_host_labels_render_as_single_line(self):
        bad = "Bad\nHost\r\nName"
        manifest = {**FRESH_MANIFEST, "skipped_entries": [{"label": bad, "origins": []}]}
        report = readout([], manifest=manifest, magpie=magpie_day([gateway_call(host=bad)]))
        self.assertIn("Bad Host Name", report["reconciliation"]["by_host"])
        self.assertNotIn(bad, json.dumps(report))
        with redirect_stdout(io.StringIO()) as output:
            digest.render_markdown(report)
        markdown = output.getvalue()
        self.assertIn("- Bad Host Name ·", markdown)
        self.assertNotIn("- Bad\nHost", markdown)

    def test_c1_control_in_host_label_is_replaced_with_space(self):
        host = "Host\u009bName"
        self.assertEqual(digest.normalize_host_label(host), "Host Name")
        report = readout([], magpie=magpie_day([gateway_call(host=host)]))
        self.assertIn("Host Name", report["reconciliation"]["by_host"])
        with redirect_stdout(io.StringIO()) as output:
            digest.render_markdown(report)
        self.assertIn("- Host Name ·", output.getvalue())
        self.assertNotIn("\u009b", output.getvalue())

    def test_freshness_uses_recent_ingest_and_trailing_flush_grace(self):
        machines = [("origin-local", "host-b", "2026-12-02T14:00:00Z", "2026-12-02T14:00:00Z")]
        manifest = {**FRESH_MANIFEST, "origin_cursors": {"origin-local": {"phase": "incremental"}}}
        def status(stamp, calls, magpie=None):
            machines_at_stamp = [("origin-local", "host-b", stamp, stamp)]
            report = readout([], machines=machines_at_stamp, manifest=manifest,
                             generated=datetime(2026, 12, 2, 15, tzinfo=timezone.utc),
                             magpie=magpie if magpie is not None else magpie_day(calls))
            return {(row["host"], row["harness"]): row for row in report["freshness"]["harnesses"]}[
                ("host-b", "codex")]

        recent = status("2026-12-02T13:00:00Z", [gateway_call(stamp="2026-12-02T14:59:00Z")])
        self.assertEqual(recent["status"], "fresh")
        grace = status("2026-12-02T12:00:00Z", [gateway_call(stamp="2026-12-02T14:57:00Z")])
        self.assertEqual(grace["status"], "fresh")
        self.assertEqual(grace["cause"], "latest gateway call is within the 10m flush grace")
        mixed = status("2026-12-02T12:00:00Z", [gateway_call(stamp="2026-12-02T14:30:00Z"),
                                                 gateway_call(stamp="2026-12-02T14:57:00Z")])
        self.assertEqual(mixed["status"], "stale")
        stale = status("2026-12-02T12:00:00Z", [gateway_call(stamp="2026-12-02T14:35:00Z")])
        self.assertEqual(stale["status"], "stale")
        quiet = status("2026-12-02T12:00:00Z", [])
        self.assertEqual(quiet["status"], "quiet")
        unavailable = status("2026-12-02T12:00:00Z", [], magpie_day([], cause="Magpie daily usage request failed"))
        self.assertEqual(unavailable["status"], "coverage_unknown")

    def test_recent_warehouse_ingest_is_fresh_despite_gateway_gap(self):
        for ingest, generated, overdue_call in (
            ("2026-12-01T23:55:00Z", datetime(2026, 12, 2, 0, 15, tzinfo=timezone.utc),
             "2026-12-02T00:01:00Z"),
            ("2026-12-02T13:30:00Z", GENERATED, "2026-12-02T14:10:00Z"),
        ):
            with self.subTest(ingest=ingest):
                recent_call = digest.utc_string(generated - timedelta(minutes=5))
                calls = [gateway_call(stamp=stamp) for stamp in (overdue_call, recent_call)]
                machines = [("origin-local", "host-b", None, ingest)]
                report = readout([], machines=machines, generated=generated, magpie=magpie_day(calls))
                codex = next(row for row in report["freshness"]["harnesses"] if row["harness"] == "codex")
                self.assertEqual((codex["status"], codex["cause"]), ("fresh", "recent warehouse ingest"))
                counts = report["reconciliation"]["by_host"]["host-b"]
                self.assertEqual((counts["status"], counts["gap_calls"], counts["matched_calls"]), ("gap", 2, 0))

    def test_cross_host_notes_survive_equal_counts_and_flush_grace(self):
        hosts = ("host-a", "host-b")
        machines = [(host, host, None, FACT_TS) for host in hosts]
        rows = [step(host="host-a", native_session_id="remote", step_uid="prefix/resp_1"),
                step(host="host-b", native_session_id="direct", step_uid="prefix/resp_2")]
        gateway = [gateway_call(native_session="remote", response_id="resp_1"),
                   gateway_call(host="host-a", stamp="2026-12-02T14:55:00Z",
                                native_session="pending", response_id="resp_3")]
        recent = [gateway_call(host=host, stamp="2026-12-02T14:59:00Z",
                               native_session=host, response_id="resp_4") for host in hosts]
        for gap, calls in ((0, gateway), (1, gateway + recent)):
            with self.subTest(gap=gap):
                counts = readout(rows, machines=machines, magpie=magpie_day(calls))["reconciliation"]["by_host"]
                for host in hosts:
                    self.assertEqual(counts[host]["gap_calls"], gap)
                    self.assertEqual(counts[host]["status"], "ok")
                self.assertIn("1 matched requests used a different caller key", counts["host-a"]["cause"])
                self.assertIn("1 gateway calls matched another host's warehouse sessions",
                              counts["host-b"]["cause"])

    def test_direct_step_cannot_mask_an_overdue_unmatched_gateway_call(self):
        machines = [("origin-local", "host-b", None, FACT_TS)]
        rows = [step(host="host-b", native_session_id="direct", step_uid="prefix/resp_1")]
        overdue = gateway_call(native_session="gateway", response_id="resp_2")
        recent = gateway_call(stamp="2026-12-02T14:55:00Z", native_session="gateway", response_id="resp_3")
        for gap, calls in ((0, [overdue]), (1, [overdue, recent])):
            with self.subTest(gap=gap):
                report = readout(rows, machines=machines, magpie=magpie_day(calls))
                counts = report["reconciliation"]["by_host"]["host-b"]
                self.assertEqual(counts["gap_calls"], gap)
                self.assertEqual(counts["status"], "gap")
                self.assertIn("1 unmatched gateway calls exceed the 10m flush grace", counts["cause"])

    def test_inventory_reports_overdue_gateway_call_with_zero_gap(self):
        cursor = {"phase": "inventory", "backfill_pct": 37}
        manifest = {**FRESH_MANIFEST, "origin_cursors": {"origin-local": cursor}}
        machines = [("origin-local", "host-b", None, FACT_TS)]
        rows = [step(host="host-b", native_session_id="direct", step_uid="prefix/resp_1")]
        overdue = gateway_call(native_session="gateway", response_id="resp_2")
        report = readout(rows, machines=machines, manifest=manifest, magpie=magpie_day([overdue]))
        counts = report["reconciliation"]["by_host"]["host-b"]
        self.assertEqual(counts["gap_calls"], 0)
        self.assertEqual(counts["status"], "backfill_in_progress")
        self.assertEqual(counts["cause"], "inventory backfill 37% done; "
                         "1 unmatched gateway calls exceed the 10m flush grace")

    def test_unknown_harness_gateway_calls_affect_metered_freshness(self):
        old = "2026-12-02T12:00:00Z"
        machines = [("origin-local", "host-b", old, old)]
        for stamp, status, cause in (
            ("2026-12-02T14:10:00Z", "coverage_unknown", "newer gateway calls lack harness identity"),
            ("2026-12-02T14:55:00Z", "fresh", "latest gateway call is within the 10m flush grace"),
        ):
            with self.subTest(stamp=stamp):
                calls = [gateway_call("openrouter", stamp=stamp)]
                report = readout([], machines=machines, magpie=magpie_day(calls))
                freshness = {(r["host"], r["harness"]): r for r in report["freshness"]["harnesses"]}
                for harness in ("claude", "codex"):
                    entry = freshness[("host-b", harness)]
                    self.assertEqual((entry["status"], entry["cause"]), (status, cause))

        calls = [gateway_call("openrouter", native_session="matched", response_id="opaque-id")]
        rows = [step(host="host-b", native_session_id="matched", step_uid="prefix/opaque-id")]
        report = readout(rows, machines=machines, magpie=magpie_day(calls))
        freshness = {(r["host"], r["harness"]): r for r in report["freshness"]["harnesses"]}
        self.assertEqual(freshness[("host-b", "claude")]["status"], "quiet")
        self.assertEqual(freshness[("host-b", "codex")]["status"], "stale")

    def test_recent_identified_call_cannot_mask_overdue_unidentified_call(self):
        machines = [("origin-local", "host-b", None, "2026-12-02T12:00:00Z")]
        calls = [gateway_call("openrouter", stamp="2026-12-02T14:10:00Z"),
                 gateway_call("codex", stamp="2026-12-02T14:55:00Z")]
        report = readout([], machines=machines, magpie=magpie_day(calls))
        codex = next(row for row in report["freshness"]["harnesses"] if row["harness"] == "codex")
        self.assertEqual(codex["status"], "coverage_unknown")
        self.assertEqual(codex["cause"], "newer gateway calls lack harness identity")

    def test_freshness_requires_ingest_in_utc_magpie_window(self):
        generated = datetime(2026, 12, 2, 0, 15, tzinfo=timezone.utc)
        prior_day = "2026-12-01T20:00:00Z"
        old_ingest_cause = "last warehouse ingest predates today's Magpie window"
        for ingest, call, status, cause in (
            (prior_day, None, "coverage_unknown", old_ingest_cause),
            (prior_day, "2026-12-02T00:10:00Z", "coverage_unknown", old_ingest_cause),
            (prior_day, "2026-12-02T00:01:00Z", "stale", "gateway calls lead warehouse ingest by up to 241m"),
            (None, None, "coverage_unknown", old_ingest_cause),
        ):
            with self.subTest(ingest=ingest, call=call):
                machines = [("origin-local", "host-b", None, ingest)]
                calls = [gateway_call("codex", stamp=call)] if call else []
                report = readout([], machines=machines, magpie=magpie_day(calls), generated=generated)
                codex = next(row for row in report["freshness"]["harnesses"] if row["harness"] == "codex")
                self.assertEqual((codex["status"], codex["cause"]), (status, cause))

    def test_recent_ingest_during_inventory_is_fresh_but_coverage_is_partial(self):
        cursor = {"phase": "inventory", "backfill_pct": 37}
        manifest = {**FRESH_MANIFEST, "warehouse_cursor_phase": cursor, "origin_cursors": {"origin-local": cursor}}
        machines = [("origin-local", "host-b", None, "2026-12-02T14:40:00Z")]
        report = readout([], machines=machines, manifest=manifest, magpie=magpie_day())
        freshness = {(r["host"], r["harness"]): r for r in report["freshness"]["harnesses"]}
        self.assertEqual(freshness[("host-b", "codex")]["age_minutes"], 20)
        self.assertEqual(freshness[("host-b", "codex")]["status"], "fresh")
        self.assertEqual(freshness[("host-b", "claude")]["status"], "coverage_unknown")
        self.assertEqual(report["freshness"]["window_coverage_label"], "partial: backfill 37% done")
        self.assertEqual(report["reconciliation"]["by_host"]["host-b"]["status"], "backfill_in_progress")

    def test_same_day_idle_probe_reports_activity_with_unknown_count(self):
        for stamp, status in (("2026-12-02T14:59:00Z", "fresh"), ("2026-12-02T10:00:00Z", "coverage_unknown")):
            with self.subTest(stamp=stamp):
                probe = gateway_call("kiro", stamp=stamp)
                report = readout([], magpie=magpie_day(probes={"kiro": probe}))
                routes = {row["route"]: row for row in report["freshness"]["routes"]}
                kiro = routes["magpie:kiro"]
                self.assertEqual(kiro["status"], status)
                self.assertIsNone(kiro["calls_today"])
                self.assertEqual(kiro["cause"], "gateway call landed on target date after daily pagination; count unknown")
                output = io.StringIO()
                with redirect_stdout(output):
                    digest.render_markdown(report)
                self.assertIn("call count unknown", output.getvalue())

    def test_unavailable_magpie_and_privacy(self):
        private_path = "/home/private/.t3/workspace"
        header_name, credential = "X-Magpie-Test-Header", "private-magpie-token"
        with TemporaryDirectory() as temp:
            secrets = Path(temp) / "magpie.hdr"
            secrets.write_text(f"{header_name}: Bearer {credential}\n")
            with mock_magpie(OSError(f"{private_path} {credential}")) as connect:
                unavailable = digest.read_magpie(TODAY, GENERATED, header_file=secrets)
            connect.return_value.close.assert_called_once_with()
        rows = [step(host=private_path, workspace_root=private_path, step_uid=private_path,
                     repo_key="unknown", native_session_id=credential)]
        machines = [("origin-local", "host-b", "2026-12-02T09:00:00Z", FACT_TS)]
        report = readout(rows, magpie=unavailable, machines=machines, local_host="host-b")
        self.assertEqual(report["by_route"][0]["route"], "unmatched:codex")
        self.assertEqual(report["reconciliation"]["by_host"]["host-b"]["status"], "coverage_unknown")
        self.assertEqual(report["reconciliation"]["cause"], "Magpie daily usage request failed")
        counts = report["reconciliation"]["by_host"]["host-b"]
        self.assertIsNone(counts["gateway_harness_calls"])
        self.assertIsNone(counts["gap_calls"])
        self.assertIsNone(counts["matched_calls"])
        self.assertIsNone(counts["unmatched_harness_calls"])
        self.assertEqual(counts["harness_calls"], 0)
        self.assertTrue(all(route["calls_today"] is None for route in report["freshness"]["routes"]
                            if route["route"].startswith("magpie:")))
        self.assertTrue(all(route["status"] == "coverage_unknown" for route in report["freshness"]["routes"]
                            if route["route"].startswith("magpie:")))
        harnesses = {r["harness"]: r for r in report["freshness"]["harnesses"]}
        self.assertEqual(harnesses["claude"]["status"], "coverage_unknown")
        self.assertEqual(harnesses["codex"]["status"], "fresh")
        output = io.StringIO()
        with redirect_stdout(output):
            digest.render_markdown(report)
        self.assertIn("unknown gateway harness calls", output.getvalue())
        self.assertIn("unknown other gateway calls", output.getvalue())
        self.assertIn("gap unknown", output.getvalue())
        for heading in ("Harnesses", "Routes", "Reconciliation"):
            self.assertIn(f"### {heading}", output.getvalue())
        for rendered in (output.getvalue(), json.dumps(report)):
            for marker in ("/home/", "/.t3/", header_name, credential, str(secrets)):
                self.assertNotIn(marker, rendered)

    def test_date_and_disabled_checks_do_not_read_header_or_call_network(self):
        with patch.object(Path, "read_text") as read, patch.object(digest, "magpie_connection") as fetch:
            historical = digest.read_magpie(TODAY - timedelta(days=1), GENERATED)
            disabled = digest.read_magpie(TODAY, GENERATED, disabled=True)
        self.assertEqual(historical["cause"], "magpie period=today does not cover historical date")
        self.assertEqual(disabled["cause"], "Magpie lookup disabled")
        read.assert_not_called()
        fetch.assert_not_called()
        with TemporaryDirectory() as temp:
            missing = digest.read_magpie(TODAY, GENERATED, header_file=Path(temp) / "missing")
        self.assertEqual(missing["cause"], "Magpie header file missing, unreadable, or invalid")

    def test_magpie_billing_pages_openrouter_api_cost_in_the_previous_utc_dates(self):
        rows = [
            gateway_call("openrouter", stamp="2026-12-01T23:59:59-01:00", access="api", cost=100),
            gateway_call("openrouter", stamp="2026-12-01T23:59:59Z", access="api", cost=0.0007),
            gateway_call("openrouter", stamp="2026-11-30T00:00:00Z", cost=100),
            gateway_call("codex", stamp="2026-11-29T00:00:00Z", access="api", cost=100),
            gateway_call("openrouter", stamp="2026-11-24T16:00:00-08:00", access="api", cost=0.000907),
            gateway_call("openrouter", stamp="2026-11-24T23:59:59Z", access="api", cost=100),
        ]
        pages = [{"rows": rows[i:i + 2], "total": len(rows)} for i in range(0, len(rows), 2)]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 2),
              mock_magpie(*pages, magpie_quota_fixture()) as connect):
            cash, quota = digest.read_magpie_billing(TODAY, GENERATED)
        self.assertEqual(set(cash), {"magpie:openrouter"})
        self.assertAlmostEqual(cash["magpie:openrouter"], 0.001607 / 7)
        requests = connect.return_value.request.call_args_list
        for offset, request in zip((0, 2, 4), requests[:3], strict=True):
            query = parse_qs(urlsplit(request.args[1]).query)
            self.assertEqual(query, {"via": ["through"], "period": ["30d"], "provider": ["openrouter"],
                                     "limit": ["2"], "offset": [str(offset)]})
        self.assertEqual(requests[-1].args, ("GET", "/v1/magpie/quotas"))
        self.assertEqual({request.kwargs["headers"]["X-Test"] for request in requests}, {"fake"})
        self.assertEqual([item["provider"] for item in quota], ["copilot", "kiro", "codex", "grok"])

    def test_magpie_openrouter_week_rejects_a_changing_page_total(self):
        latest = gateway_call("openrouter", stamp="2026-12-01T00:00:00Z", access="api", cost=1)
        earlier = gateway_call("openrouter", stamp="2026-11-30T00:00:00Z", access="api", cost=2)
        with mock_magpie({"rows": [latest], "total": 2}, {"rows": [earlier], "total": 3}) as connect:
            conn = connect.return_value
            self.assertIsNone(digest.magpie_openrouter_week(digest.MAGPIE_URL, ("X-Test", "fake"), conn, TODAY))
            self.assertEqual(conn.request.call_count, 2)

    def test_magpie_billing_keeps_quota_when_history_is_unavailable(self):
        row = gateway_call("openrouter", stamp="2026-11-30T00:00:00Z", access="api", cost=1)
        for page in ({"rows": [row], "total": 2}, {"rows": [{**row, "cost": float("inf")}], "total": 1},
                     magpie_response(b"{}", status=503)):
            with (self.subTest(page_type=type(page)), patch.object(Path, "read_text", return_value="X-Test: fake"),
                  patch.object(digest, "MAGPIE_BILLING_MAX_PAGES", 1),
                  mock_magpie(page, magpie_quota_fixture()) as connect):
                cash, quota = digest.read_magpie_billing(TODAY, GENERATED)
                self.assertIsNone(cash)
                self.assertEqual(len(quota), 4)
                self.assertEqual(connect.return_value.request.call_count, 2)

    def test_magpie_quota_unavailable_or_cross_origin_does_not_leak_credentials(self):
        with patch.object(Path, "read_text") as read, patch.object(digest, "magpie_connection") as connect:
            for options in ({"disabled": True}, {"url": "https://alternate.example/usage"}):
                self.assertEqual(digest.read_magpie_billing(TODAY, GENERATED, **options), (None, []))
            read.assert_not_called()
            connect.assert_not_called()
        empty_week = {"rows": [], "total": 0}
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              mock_magpie(empty_week, magpie_response(b"private-error", status=503)) as connect):
            self.assertEqual(digest.read_magpie_billing(TODAY, GENERATED), ({}, []))
            self.assertEqual(connect.return_value.request.call_count, 2)
        with (patch.object(Path, "read_text", return_value="X-Test: fake"), mock_magpie(empty_week) as connect):
            self.assertEqual(digest.read_magpie_billing(
                TODAY, GENERATED, quotas_url="https://alternate.example/quotas"), ({}, []))
            connect.return_value.request.assert_called_once()

    def test_historical_digest_reads_live_quota_without_using_the_current_week(self):
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              mock_magpie(magpie_quota_fixture()) as connect):
            cash, quota = digest.read_magpie_billing(TODAY - timedelta(days=1), GENERATED)
        self.assertIsNone(cash)
        self.assertEqual(len(quota), 4)
        connect.return_value.request.assert_called_once()
        self.assertEqual(connect.return_value.request.call_args.args, ("GET", "/v1/magpie/quotas"))

    def test_cli_supports_a_quota_url_on_the_usage_origin(self):
        today = datetime.now(timezone.utc).date()
        argv = ["digest", "--date", str(today), "--no-agy-poll", "--no-analytics-manifest",
                "--ag-log-glob", NO_LOGS, "--magpie-quotas-url", "https://onsager-magpie.fly.dev/custom-quotas"]
        output = io.StringIO()
        with (patch("sys.argv", argv),
              patch.object(digest, "query", side_effect=[aggregate_response("1"), {"snapshot": "1", "rows": []}]),
              patch.object(digest, "read_magpie", return_value=magpie_day()),
              patch.object(Path, "read_text", return_value="X-Test: fake"),
              mock_magpie({"rows": [], "total": 0}, magpie_quota_fixture()) as connect, redirect_stdout(output)):
            digest.main()
        self.assertEqual(connect.return_value.request.call_args.args, ("GET", "/custom-quotas"))
        report = json.loads(output.getvalue())
        self.assertEqual(report["billing_headline"]["metered_cash"],
                         {"today_usd": 0.0, "prev_7d_daily_avg_usd": 0.0, "routes": []})
        self.assertEqual(report["quota_headroom"][0]["provider"], "copilot")

    def test_magpie_rejects_non_https_and_an_alternate_default_credential_origin(self):
        with patch.object(Path, "read_text") as read, patch.object(digest, "magpie_connection") as fetch:
            for url in ("http://onsager-magpie.fly.dev/private", "ftp://onsager-magpie.fly.dev/private",
                        "https://user:secret@onsager-magpie.fly.dev/private",
                        "https://[::1]:bad/private"):
                with self.subTest(url=url):
                    data = digest.read_magpie(TODAY, GENERATED, url, header_file="explicit")
                    self.assertEqual(data["cause"],
                                     "Magpie URL must be a valid HTTPS endpoint without user information")
            for url in ("https://other.example/private", "https://onsager-magpie.fly.dev:8443/private"):
                with self.subTest(url=url):
                    data = digest.read_magpie(TODAY, GENERATED, url)
                    self.assertEqual(data["cause"],
                                     "Magpie URL uses a different origin and requires --magpie-header-file")
            read.assert_not_called()
            fetch.assert_not_called()
            with self.assertRaises(ValueError):
                digest.magpie_page("http://onsager-magpie.fly.dev/private", ("X-Test", "fake"))
            fetch.assert_not_called()

    def test_magpie_reads_credentials_for_canonical_or_explicit_origin(self):
        for url, header_file in (("https://onsager-magpie.fly.dev:443/usage", None),
                                 ("https://other.example/usage", Path("explicit"))):
            endpoint = urlsplit(url)
            with (self.subTest(url=url),
                  patch.object(Path, "read_text", return_value="X-Test: fake", autospec=True) as read,
                  mock_magpie({"rows": [], "total": 0}, *({"rows": []} for _ in digest.IDLE_PROBES),
                              host=endpoint.hostname) as connect):
                data = digest.read_magpie(TODAY, GENERATED, url, header_file)
                self.assertIsNone(data["cause"])
                read.assert_called_once_with((header_file or digest.MAGPIE_HEADER_FILE).expanduser(), encoding="utf-8")
                connect.assert_called_once_with(endpoint, ("https", endpoint.hostname, 443))
                self.assertEqual(connect.return_value.request.call_args.kwargs["headers"]["X-Test"], "fake")

    def test_magpie_uses_explicit_default_port_for_ipv6(self):
        for host in ("::1", "2001:db8::1"):
            with self.subTest(host=host), patch.object(http.client, "HTTPSConnection") as connect:
                conn = connect.return_value
                conn.sock = None
                conn.getresponse.return_value = magpie_response(b'{"rows":[],"total":0}')
                digest.magpie_page(f"https://[{host}]/v1/magpie/usage/requests", ("X-Test", "fake"))
                connect.assert_called_once_with(host, 443, timeout=15, context=ANY)

    def test_magpie_rejects_a_connection_for_another_origin(self):
        for host, port in (("other.example", 443), ("onsager-magpie.fly.dev", 8443)):
            with self.subTest(host=host, port=port), mock_magpie(host=host, port=port) as connect:
                conn = connect.return_value
                with self.assertRaisesRegex(ValueError, "Magpie connection does not match endpoint origin"):
                    digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
                conn.request.assert_not_called()

    def test_magpie_rejects_plain_http_connection_before_sending_credentials(self):
        conn = http.client.HTTPConnection("onsager-magpie.fly.dev", 443)
        with patch.object(conn, "request") as request:
            with self.assertRaisesRegex(ValueError, "Magpie requires an HTTPS connection"):
                digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
            request.assert_not_called()

    def test_magpie_rejects_tunneled_https_connection_before_sending_credentials(self):
        conn = http.client.HTTPSConnection("onsager-magpie.fly.dev", 443)
        conn.set_tunnel("other.example", 443)
        with patch.object(conn, "request") as request:
            with self.assertRaisesRegex(ValueError, "Magpie connection does not match endpoint origin"):
                digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
            request.assert_not_called()

    def test_magpie_never_follows_a_redirect_with_credentials(self):
        for target in ("https://other.example/usage", "http://onsager-magpie.fly.dev/usage"):
            with (self.subTest(target=target),
                  mock_magpie(magpie_response(b"redirect", status=302, headers=[("Location", target)])) as connect):
                conn = connect.return_value
                with self.assertRaises(ValueError):
                    digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
                conn.request.assert_called_once_with(
                    "GET", "/v1/magpie/usage/requests?via=through",
                    headers={"X-Test": "fake", "Accept-Encoding": "gzip", "Connection": "keep-alive"})
                conn.close.assert_called_once_with()

    def test_magpie_requests_gzip_and_preserves_raw_digests(self):
        body = json.dumps({"total": 1, "rows": [gateway_call(model="fixture-model")]}).encode()
        url = "https://magpie.example:8443/usage?discard=1#fragment"
        header = ("Authorization", "Bearer fixture-token")
        pages = []
        for encoding, payload in (("", body), ("identity", body), ("  GZip  ", gzip.compress(body))):
            with (self.subTest(encoding=encoding),
                  patch.object(http.client, "HTTPSConnection") as connect):
                conn = connect.return_value
                conn.sock = None
                conn.getresponse.return_value = magpie_response(payload, headers=[("Content-Encoding", encoding)])
                pages.append(digest.magpie_page(url, header, period="today"))
                connect.assert_called_once_with("magpie.example", 8443, timeout=15, context=ANY)
                conn.request.assert_called_once_with(
                    "GET", "/usage?via=through&period=today",
                    headers={"Authorization": "Bearer fixture-token",
                             "Accept-Encoding": "gzip", "Connection": "keep-alive"})
                conn.close.assert_called_once_with()
        self.assertIn("_raw_digest", pages[0]["rows"][0])
        self.assertEqual(pages, [pages[0]] * 3)

    def test_magpie_accepts_close_delimited_body_and_closes_connection(self):
        response = http.client.HTTPResponse(magpie_socket(b'HTTP/1.1 200 OK\r\n\r\n{"rows":[],"total":0}'))
        response.begin()
        with mock_magpie(response) as connect:
            conn = connect.return_value
            page = digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
        self.assertEqual(page, {"rows": [], "total": 0})
        self.assertTrue(response.isclosed())
        conn.close.assert_called_once_with()

    def test_magpie_rejects_oversized_close_delimited_body(self):
        body = b'{"rows":[],"total":0}'.ljust(digest.MAGPIE_MAX_BODY_BYTES + 1)
        response = http.client.HTTPResponse(magpie_socket(b"HTTP/1.1 200 OK\r\n\r\n" + body))
        response.begin()
        with mock_magpie(response) as connect:
            conn = connect.return_value
            with self.assertRaises(ValueError):
                digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
        conn.close.assert_called_once_with()

    def test_read_magpie_reconnects_after_close_delimited_responses(self):
        wire = b'HTTP/1.1 200 OK\r\n\r\n{"rows":[],"total":0}'
        sockets = [magpie_socket(wire) for _ in range(1 + len(digest.IDLE_PROBES))]
        conn = http.client.HTTPSConnection("onsager-magpie.fly.dev", 443)
        available = iter(sockets)

        def connect():
            conn.sock = next(available)

        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "magpie_connection", return_value=conn),
              patch.object(conn, "connect", side_effect=connect) as reconnect):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertIsNone(usage["cause"])
        self.assertEqual(usage["total"], 0)
        self.assertEqual(usage["rows"], [])
        self.assertEqual(usage["probes"], dict.fromkeys(digest.IDLE_PROBES))
        self.assertEqual(reconnect.call_count, len(sockets))
        for sock in sockets:
            sock.sendall.assert_called_once()
            sock.close.assert_called_once_with()

    def test_magpie_rejects_invalid_content_length_and_closes_connection(self):
        body = b'{"rows":[],"total":0}'
        for length in ("100", "-1", "+20", "invalid"):
            with (self.subTest(length=length),
                  mock_magpie(magpie_response(body, content_length=length)) as connect):
                conn = connect.return_value
                with self.assertRaises(ValueError):
                    digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
                conn.close.assert_called_once_with()

        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              mock_magpie(magpie_response(body, content_length=100))):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertEqual(usage["cause"], "Magpie daily usage request failed")

    def test_magpie_closes_connection_when_body_read_is_incomplete(self):
        wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\npartial"
        response = http.client.HTTPResponse(magpie_socket(wire))
        response.begin()
        with mock_magpie(response) as connect:
            conn = connect.return_value
            with self.assertRaises(ValueError) as exc:
                digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
            self.assertIsInstance(exc.exception.__cause__, http.client.IncompleteRead)
            conn.close.assert_called_once_with()

    def test_magpie_rejects_invalid_or_oversized_bodies(self):
        body = b'{"rows":[],"total":0}'
        limit = digest.MAGPIE_MAX_BODY_BYTES
        at_limit = body.ljust(limit)
        bomb = gzip.compress(at_limit + b" ")
        self.assertLess(len(bomb), limit)
        for name, encoding, payload in (
            ("oversized wire", "identity", at_limit + b" "),
            ("oversized gzip output", "gzip", bomb),
            ("truncated gzip", "gzip", gzip.compress(body)[:-1]),
            ("bad gzip", "gzip", body),
            ("trailing gzip data", "gzip", gzip.compress(body) + b"extra"),
            ("unsupported encoding", "br", body),
        ):
            with (self.subTest(name=name),
                  mock_magpie(magpie_response(payload, headers=[("Content-Encoding", encoding)])) as connect):
                conn = connect.return_value
                with self.assertRaises(ValueError):
                    digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
                conn.close.assert_called_once_with()
        for encoding, payload in (("identity", at_limit), ("gzip", gzip.compress(at_limit))):
            with (self.subTest(encoding=encoding),
                  mock_magpie(magpie_response(payload, headers=[("Content-Encoding", encoding)]))):
                self.assertEqual(digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake")),
                                 {"total": 0, "rows": []})

    def test_magpie_retries_a_stale_socket_only_once(self):
        first = gateway_call()
        second = gateway_call(stamp="2026-12-02T14:00:00Z")
        for error in (http.client.RemoteDisconnected, BrokenPipeError, ConnectionResetError):
            for retry_succeeds in (True, False):
                retry = {"rows": [second], "total": 2} if retry_succeeds else error()
                with (self.subTest(error=error, retry_succeeds=retry_succeeds),
                      patch.object(Path, "read_text", return_value="X-Test: fake"),
                      patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
                      patch.object(digest, "IDLE_PROBES", ()),
                      mock_magpie({"rows": [first], "total": 2}, error(), retry) as connect):
                    conn = connect.return_value
                    conn.request.side_effect = lambda *args, **kwargs: setattr(conn, "sock", object())
                    conn.close.side_effect = lambda: setattr(conn, "sock", None)
                    usage = digest.read_magpie(TODAY, GENERATED)
                    connect.assert_called_once()
                    first_request, second_request, retry_request = conn.request.call_args_list
                    self.assertNotEqual(first_request, second_request)
                    self.assertEqual(second_request, retry_request)
                    self.assertEqual([entry[0] for entry in conn.mock_calls],
                                     ["request", "getresponse", "request", "getresponse", "close",
                                      "request", "getresponse", "close"])
                    self.assertEqual(usage["rows"], [first, second] if retry_succeeds else [])
                    self.assertEqual(usage["cause"], None if retry_succeeds else "Magpie daily usage request failed")

    def test_magpie_does_not_retry_a_fresh_disconnect_or_reused_socket_timeout(self):
        for error, reused in ((http.client.RemoteDisconnected, False), (TimeoutError, True)):
            with self.subTest(error=error), mock_magpie(error()) as connect:
                conn = connect.return_value
                conn.sock = object() if reused else None
                with self.assertRaises(error):
                    digest.magpie_page(digest.MAGPIE_URL, ("X-Test", "fake"), conn=conn)
                conn.request.assert_called_once()

    def test_magpie_closes_failed_idle_probe_before_next_probe(self):
        openrouter = gateway_call("openrouter", stamp="2026-12-01T02:48:00Z")
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              mock_magpie({"rows": [], "total": 0}, http.client.ResponseNotReady(),
                          {"rows": [openrouter]}, {"rows": []}) as connect):
            conn = connect.return_value
            usage = digest.read_magpie(TODAY, GENERATED)
            self.assertEqual(conn.method_calls[3:6],
                             [call.getresponse(), call.close(),
                              call.request("GET", "/v1/magpie/usage/requests?via=through&provider=openrouter&limit=1",
                                           headers={"X-Test": "fake", "Accept-Encoding": "gzip",
                                                    "Connection": "keep-alive"})])
            self.assertEqual(conn.method_calls[-1], call.close())
        self.assertIsNone(usage["cause"])
        self.assertEqual(usage["probes"], {"openrouter": openrouter, "grok": None})

    def test_magpie_page_limit_overlap_idle_probes_and_sanitized_labels(self):
        latest = gateway_call()
        earlier = gateway_call("typesafe", stamp="2026-12-02T14:00:00Z")
        kiro = gateway_call("kiro", stamp="2026-12-01T02:48:00Z", host="secret-token")
        replies = [{"total": 2, "rows": [latest]}, {"total": 3, "rows": [latest]},
                   {"total": 3, "rows": [earlier]}, {"rows": [kiro]}, {"rows": []}, {"rows": []}]
        with TemporaryDirectory() as temp:
            secrets = Path(temp) / "magpie.hdr"
            secrets.write_text("X-Magpie-Test: Bearer secret-token\n")
            with (patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
                  mock_magpie(*replies) as connect):
                usage = digest.read_magpie(TODAY, GENERATED, header_file=secrets)
            with (patch.object(digest, "MAGPIE_PAGE_SIZE", 1), patch.object(digest, "MAGPIE_MAX_PAGES", 1),
                  mock_magpie(replies[0])):
                truncated = digest.read_magpie(TODAY, GENERATED, header_file=secrets)
        self.assertFalse(usage["truncated"])
        self.assertEqual(usage["rows"], [latest, earlier])
        self.assertNotIn("callerKeyName", usage["probes"]["kiro"])
        connect.assert_called_once_with(urlsplit(digest.MAGPIE_URL), ("https", "onsager-magpie.fly.dev", 443))
        conn = connect.return_value
        conn.close.assert_called_once_with()
        queries = [parse_qs(urlsplit(request.args[1]).query) for request in conn.request.call_args_list]
        self.assertEqual([query["offset"] for query in queries[:3]], [["0"], ["1"], ["2"]])
        self.assertEqual([query["provider"] for query in queries[3:]], [["kiro"], ["openrouter"], ["grok"]])
        self.assertTrue(all(query["via"] == ["through"] for query in queries))
        self.assertTrue(truncated["truncated"])
        self.assertEqual(truncated["cause"], "Magpie daily usage rows were truncated")
        self.assertEqual(truncated["probes"], {})

    def test_magpie_page_cap_leaves_apparently_unique_warehouse_step_unmatched(self):
        gateway = gateway_call(host="host-a", native_session="shared", response_id="resp_1")
        replies = [{"total": 2, "rows": [gateway]}, {"total": 2, "rows": [gateway]}]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
              patch.object(digest, "MAGPIE_MAX_PAGES", 1),
              mock_magpie(*replies) as connect):
            usage = digest.read_magpie(TODAY, GENERATED)
        connect.return_value.request.assert_called_once()
        self.assertEqual(usage["rows"], [gateway])

        report = readout([step(host="host-b", native_session_id="shared",
                               step_uid="prefix/resp_1", usd_est=0.25)], magpie=usage)
        route, = report["by_route"]
        self.assertEqual((route["route"], route["access"]), ("unmatched:codex", "unknown"))
        self.assertEqual((route["calls"], route["tokens"], route["usd_est"]), (1, 160, 0.25))

        reconciliation = report["reconciliation"]
        self.assertTrue(reconciliation["truncated"])
        self.assertEqual(reconciliation["status"], "coverage_unknown")
        self.assertEqual(reconciliation["cause"], "Magpie daily usage rows were truncated")
        for counts in reconciliation["by_host"].values():
            self.assertEqual(counts["status"], "coverage_unknown")
            self.assertEqual(counts["cause"], reconciliation["cause"])
            self.assertEqual(counts["cross_host_matches"], 0)
            for field in ("gateway_harness_calls", "gateway_non_harness_calls", "matched_calls",
                          "unmatched_harness_calls", "gap_calls"):
                self.assertIsNone(counts[field])

    def test_magpie_same_page_access_variants_leave_warehouse_step_unmatched(self):
        first = gateway_call(native_session="shared", session="alias", response_id="resp_1")
        second = {**first, "access": "api"}
        reply = {"total": 2, "rows": [first, second]}
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "IDLE_PROBES", ()),
              mock_magpie(reply)):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertFalse(usage["truncated"])
        self.assertEqual(usage["rows"], [first, second])

        report = readout([step(host="host-b", native_session_id="shared",
                               step_uid="prefix/resp_1", usd_est=0.25)], magpie=usage)
        route, = report["by_route"]
        self.assertEqual((route["route"], route["access"]), ("unmatched:codex", "unknown"))
        self.assertEqual((route["calls"], route["tokens"], route["usd_est"]), (1, 160, 0.25))
        counts = report["reconciliation"]["by_host"]["host-b"]
        self.assertEqual(counts["status"], "coverage_unknown")
        self.assertEqual(counts["cause"], "multiple gateway rows share a session and response ID")
        self.assertEqual(sum(row["total_tokens"] for row in report["by_lane"]), 160)
        headline = report["antigravity_views"]["digest_headline_view"]["today_fact_step"]
        self.assertEqual(headline["usd_est"], 0.25)

    def test_magpie_preserves_identical_same_page_rows_and_trims_shifted_overlap(self):
        latest = gateway_call(stamp="2026-12-02T14:20:00Z")
        repeated = gateway_call(native_session="shared", response_id="resp_1")
        earlier = gateway_call(stamp="2026-12-02T14:00:00Z")
        replies = [{"total": 4, "rows": [latest, repeated, repeated]},
                   {"total": 6, "rows": [repeated, repeated, earlier]}]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 3),
              patch.object(digest, "IDLE_PROBES", ()),
              mock_magpie(*replies)):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertFalse(usage["truncated"])
        self.assertEqual(usage["rows"], [latest, repeated, repeated, earlier])

        report = readout([step(host="host-b", native_session_id="shared",
                               step_uid="prefix/resp_1", usd_est=0.25)], magpie=usage)
        self.assertEqual([row["route"] for row in report["by_route"]], ["unmatched:codex"])
        counts = report["reconciliation"]["by_host"]["host-b"]
        self.assertEqual(counts["status"], "coverage_unknown")
        self.assertEqual(counts["cause"], "multiple gateway rows share a session and response ID")

    def test_magpie_preserves_identical_rows_on_static_pages(self):
        repeated = gateway_call(native_session="shared", response_id="resp_1")
        reply = {"total": 2, "rows": [repeated]}
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
              patch.object(digest, "IDLE_PROBES", ()),
              mock_magpie(reply, reply)):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertEqual(usage["rows"], [repeated, repeated])
        self.assertFalse(usage["truncated"])
        self.assertIsNone(usage["cause"])

        report = readout([step(host="host-b", native_session_id="shared",
                               step_uid="prefix/resp_1", usd_est=0.25)], magpie=usage)
        route, = report["by_route"]
        self.assertEqual((route["route"], route["calls"], route["tokens"], route["usd_est"]),
                         ("unmatched:codex", 1, 160, 0.25))
        counts = report["reconciliation"]["by_host"]["host-b"]
        self.assertEqual(counts["status"], "coverage_unknown")
        self.assertEqual(counts["cause"], "multiple gateway rows share a session and response ID")

    def test_magpie_one_arrival_trims_only_one_identical_row(self):
        latest = gateway_call(stamp="2026-12-02T14:20:00Z")
        repeated = gateway_call()
        earlier = gateway_call(stamp="2026-12-02T14:00:00Z")
        replies = [{"total": 5, "rows": [latest, repeated, repeated]},
                   {"total": 6, "rows": [repeated, repeated, earlier]}]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 3),
              patch.object(digest, "IDLE_PROBES", ()),
              mock_magpie(*replies)):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertEqual(usage["rows"], [latest, repeated, repeated, repeated, earlier])
        self.assertFalse(usage["truncated"])
        self.assertIsNone(usage["cause"])

    def test_magpie_overlap_mismatch_discards_partial_rows(self):
        first = gateway_call(native_session="shared", response_id="resp_1")
        mismatch = {**first, "response_id": "resp_2"}
        replies = [{"total": 2, "rows": [first]}, {"total": 3, "rows": [mismatch]}]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
              mock_magpie(*replies) as connect):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertEqual(connect.return_value.request.call_count, 2)
        connect.return_value.close.assert_called_once_with()
        self.assertEqual(usage["rows"], [])
        self.assertFalse(usage["truncated"])
        self.assertEqual(usage["cause"], "Magpie daily usage request failed")

        report = readout([step(host="host-b", native_session_id="shared",
                               step_uid="prefix/resp_1", usd_est=0.25)], magpie=usage)
        self.assertEqual([row["route"] for row in report["by_route"]], ["unmatched:codex"])
        self.assertEqual(report["reconciliation"]["status"], "coverage_unknown")
        self.assertEqual(report["reconciliation"]["cause"], usage["cause"])

    def test_idless_magpie_rows_differing_only_in_discarded_field_are_retained(self):
        first = {**gateway_call(), "model": "gpt-a"}
        second = {**gateway_call(), "model": "gpt-b"}
        replies = [{"total": 2, "rows": [first]}, {"total": 2, "rows": [second]},
                   {"rows": []}, {"rows": []}, {"rows": []}]
        with (TemporaryDirectory() as temp,
              patch.object(Path, "read_text", return_value="X-Test: fake"),
              mock_magpie(*replies)):
            usage = digest.read_magpie(TODAY, GENERATED, header_file=Path(temp) / "header")
        self.assertFalse(usage["truncated"])
        self.assertEqual(len(usage["rows"]), 2)
        self.assertTrue(all("_raw_digest" not in row and "model" not in row for row in usage["rows"]))

    def test_magpie_caller_credentials_are_redacted_before_and_after_normalization(self):
        credential = "fixture-token"
        calls = [gateway_call(host=host) for host in (
            "Bearer  fixture-token", "Bearer\nfixture-token", "host-fixture-token-suffix",
        )]
        idle = gateway_call("kiro", stamp="2026-12-01T02:48:00Z", host="Bearer\u009bfixture-token")
        replies = [{"total": len(calls), "rows": calls}, {"rows": [idle]}, {"rows": []}, {"rows": []}]
        with TemporaryDirectory() as temp:
            secrets = Path(temp) / "magpie.hdr"
            secrets.write_text(f"Authorization: Bearer {credential}\n")
            with mock_magpie(*replies):
                usage = digest.read_magpie(TODAY, GENERATED, header_file=secrets)
        self.assertEqual(len(usage["rows"]), len(calls))
        for row in [*usage["rows"], usage["probes"]["kiro"]]:
            self.assertNotIn("callerKeyName", row)
        report = readout([], magpie=usage)
        self.assertIn("unknown", report["reconciliation"]["by_host"])
        with redirect_stdout(io.StringIO()) as output:
            digest.render_markdown(report)
        for rendered in (json.dumps(report), output.getvalue()):
            self.assertNotIn(f"Bearer {credential}", rendered)
            self.assertNotIn(credential, rendered)

    def test_authority_and_uri_delimiters_are_excluded_from_host_labels(self):
        rejected = ["user:password@host", "token@host", "host?token=abc",
                    "host:443", "host?query", "host#fixture-fragment", "host=fixture-value"]
        valid = ["host-b", "New host", "unknown", "a" * 121 + ".example.com", "b" * 243 + ".example.com"]
        for label in rejected:
            with self.subTest(label=label):
                self.assertIsNone(digest.normalize_host_label(label))
        self.assertEqual([digest.normalize_host_label(label) for label in valid], valid)

        names = rejected + valid
        reply = {"total": len(names), "rows": [gateway_call(host=label) for label in names]}
        with TemporaryDirectory() as temp:
            header = Path(temp) / "magpie.hdr"
            header.write_text("X-Test: unrelated-fixture-token\n")
            sidecar = Path(temp) / "received-status.json"
            sidecar.write_text(json.dumps(received_status((name, []) for name in names)))
            self.assertEqual([entry["label"] for entry in digest.read_received_status(sidecar)],
                             [None] * len(rejected) + valid)
            with (patch.object(digest, "IDLE_PROBES", ()),
                  mock_magpie(reply)):
                usage = digest.read_magpie(TODAY, GENERATED, header_file=header)
        self.assertEqual([row["callerKeyName"] for row in usage["rows"]], ["unknown"] * len(rejected) + valid)

        report = readout([], magpie=usage)
        self.assertEqual(set(report["reconciliation"]["by_host"]), set(valid))
        route = next(row for row in report["freshness"]["routes"] if row["route"] == "magpie:codex")
        self.assertEqual(route["hosts"], sorted(valid))
        with redirect_stdout(io.StringIO()) as output:
            digest.render_markdown(report)
        for rendered in (json.dumps(report), output.getvalue()):
            for value in (*rejected, "password", "token=abc"):
                self.assertNotIn(value, rendered)

    def test_magpie_pagination_deduplicates_using_raw_caller_labels(self):
        first = gateway_call(host="New host")
        second = gateway_call(host="New  host")
        replies = [{"total": 2, "rows": [first]}, {"total": 2, "rows": [second]}]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
              patch.object(digest, "IDLE_PROBES", ()),
              mock_magpie(*replies)):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertEqual(usage["rows"], [first, first])
        self.assertFalse(usage["truncated"])
        self.assertIsNone(usage["cause"])
        report = readout([], magpie=usage)
        self.assertEqual(report["reconciliation"]["by_host"]["New host"]["gateway_harness_calls"], 2)

    def test_magpie_pagination_keeps_distinct_idless_rows(self):
        first = gateway_call(stamp="2026-12-02T14:10:00Z", access="api", agent="codex")
        second = gateway_call(stamp="2026-12-02T14:10:00Z", access="subscription", agent="claude")
        replies = [{"total": 2, "rows": [first]}, {"total": 2, "rows": [second]}]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
              patch.object(digest, "IDLE_PROBES", ()),
              mock_magpie(*replies)):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertEqual(usage["rows"], [first, second])
        self.assertFalse(usage["truncated"])

    def test_magpie_pagination_keeps_distinct_rows_with_empty_response_id(self):
        first = gateway_call(stamp="2026-12-02T14:10:00Z", response_id="", access="api")
        second = gateway_call(stamp="2026-12-02T14:10:00Z", response_id="", access="subscription")
        replies = [{"total": 2, "rows": [first]}, {"total": 2, "rows": [second]}]
        with (patch.object(Path, "read_text", return_value="X-Test: fake"),
              patch.object(digest, "MAGPIE_PAGE_SIZE", 1),
              patch.object(digest, "IDLE_PROBES", ()),
              mock_magpie(*replies)):
            usage = digest.read_magpie(TODAY, GENERATED)
        self.assertEqual(usage["rows"], [first, second])
        self.assertFalse(usage["truncated"])

    def test_magpie_route_timestamp_is_canonicalized_before_rendering(self):
        gateway = gateway_call(stamp="2026-12-02\n08:00:00Z")
        report = readout([], magpie=magpie_day([gateway]))
        route = next(row for row in report["freshness"]["routes"] if row["route"] == "magpie:codex")
        timestamp = route["last_call_utc"]
        self.assertEqual(timestamp, "2026-12-02T08:00:00Z")
        self.assertFalse(any(ord(char) < 32 for char in timestamp))
        rendered = io.StringIO()
        with redirect_stdout(rendered):
            digest.render_markdown(report)
        line = next(line for line in rendered.getvalue().splitlines() if "magpie:codex" in line)
        self.assertIn(timestamp, line)
        self.assertFalse(any(ord(char) < 32 for char in line))


class DigestCostReadoutTests(unittest.TestCase):
    def test_billing_headline_separates_api_cash_plans_and_subscription_usage(self):
        gateway = []
        steps = []
        for i, (provider, access, cost, harness) in enumerate((
            ("openrouter", "api", 2, "codex"), ("codex", "subscription", 14, "codex"),
            ("copilot", "subscription", 21, "claude"), ("copilot", "api", 3, "claude"),
            ("grok", "subscription", 10, "claude"),
        )):
            gateway.append(gateway_call(provider, access=access, agent=harness, native_session="s1",
                                        response_id=f"r{i}", cost=1000))
            steps.append(step(step_uid=f"native/r{i}", native_session_id="s1", harness_key=harness, usd_est=cost))
        gateway.append(gateway_call("kiro", cost=1000))
        kiro = {"harness_key": "claude", "model_key": "claude-opus-5-5", "cache_unknown": True,
                "input_tokens": 1_000_000, "output_tokens": 0, "total_tokens": 1_000_000}
        report = readout([
            *steps, anti(usd_est=28), anti(date_key=20261201, usd_est=350), step(**kiro),
            step(date_key=20261201, **kiro),
            step(date_key=20261201, harness_key="codex", usd_est=70),
            step(date_key=20261201, harness_key="claude", model_key="codex/gpt-6.2-sol", usd_est=7),
            step(date_key=20261201, harness_key="claude", model_key="claude-haiku-5-5", usd_est=210),
        ], magpie=magpie_day(gateway), openrouter_week={"magpie:openrouter": 1.25})
        headline = report["billing_headline"]
        self.assertEqual(headline["metered_cash"], {
            "today_usd": 5, "prev_7d_daily_avg_usd": 1.25, "routes": [
                {"route": "magpie:copilot", "today_usd": 3, "prev_7d_daily_avg_usd": None},
                {"route": "magpie:openrouter", "today_usd": 2, "prev_7d_daily_avg_usd": 1.25},
            ],
        })
        self.assertEqual(headline["subscription_plans"], [
            {"provider": "google_ai_ultra", "label": "Google AI Ultra", "monthly_usd": 250.0,
             "daily_amortized_usd": 250 / 31, "status": "recorded"},
            *({"provider": provider, "label": label, "monthly_usd": None, "daily_amortized_usd": None,
               "status": "price_not_recorded"}
              for provider, label in (("copilot", "Copilot"), ("kiro", "Kiro"), ("codex", "Codex"))),
        ])
        rows = headline["subscription_list_equivalent"]
        self.assertEqual([row["route"] for row in rows], ["antigravity", "codex", "copilot", "kiro", "grok"])
        self.assertEqual([(row["today_usd"], row["prev_7d_daily_avg_usd"])
                          for row in rows if row["kind"] == "point"], [(28, 50), (14, 11), (21, 30), (10, None)])
        kiro_range = report["eod_projection"]["kiro_range"]
        self.assertEqual(rows[3], {
            "route": "kiro", "label": "Kiro", "kind": "range", "today_usd_min": 0.2, "today_usd_max": 4.0,
            "prev_7d_daily_avg_usd_min": kiro_range["prev_7d_daily_usd_range"][0],
            "prev_7d_daily_avg_usd_max": kiro_range["prev_7d_daily_usd_range"][1],
        })

    def test_billing_headline_uses_native_usage_when_magpie_is_unavailable(self):
        steps = [step(usd_est=2), step(harness_key="claude", model_key="onsager/codex/gpt-6.2-sol", usd_est=3),
                 step(harness_key="claude", model_key="claude-opus-5-5", usd_est=4)]
        headline = readout(steps, monthly_plan_usd=310)["billing_headline"]
        self.assertEqual(headline["metered_cash"], {"today_usd": None, "prev_7d_daily_avg_usd": None, "routes": []})
        self.assertEqual(headline["subscription_plans"][0]["daily_amortized_usd"], 10)
        anti_usage, codex, copilot, kiro = headline["subscription_list_equivalent"]
        self.assertEqual([(row["today_usd"], row["prev_7d_daily_avg_usd"]) for row in (anti_usage, codex, copilot)],
                         [(0.0, 0.0), (5, 0.0), (4, 0.0)])
        self.assertEqual([kiro[key] for key in ("today_usd_min", "today_usd_max",
                                               "prev_7d_daily_avg_usd_min", "prev_7d_daily_avg_usd_max")], [0.0] * 4)

    def test_unattributed_api_activity_has_no_warehouse_cost(self):
        report = readout([], magpie=magpie_day([gateway_call("openrouter", access="api", cost=5)]),
                         openrouter_week={})
        self.assertEqual(report["billing_headline"]["metered_cash"], {
            "today_usd": None, "prev_7d_daily_avg_usd": 0.0,
            "routes": [{"route": "magpie:openrouter", "today_usd": None, "prev_7d_daily_avg_usd": 0.0}],
        })

    def test_non_harness_api_calls_do_not_enter_metered_cash(self):
        report = readout([], magpie=magpie_day([gateway_call("typesafe", access="api")]))
        self.assertEqual(report["billing_headline"]["metered_cash"],
                         {"today_usd": 0.0, "prev_7d_daily_avg_usd": None, "routes": []})

    def test_metered_cash_keeps_known_route_when_another_route_is_unattributed(self):
        calls = [gateway_call("openrouter", access="api", native_session="s1", response_id="r1"),
                 gateway_call("copilot", access="api")]
        report = readout([step(step_uid="native/r1", native_session_id="s1", usd_est=2)],
                         magpie=magpie_day(calls))
        self.assertEqual(report["billing_headline"]["metered_cash"], {
            "today_usd": None, "prev_7d_daily_avg_usd": None, "routes": [
                {"route": "magpie:copilot", "today_usd": None, "prev_7d_daily_avg_usd": None},
                {"route": "magpie:openrouter", "today_usd": 2, "prev_7d_daily_avg_usd": None},
            ],
        })

    def test_quota_request_counts_are_not_credits_and_negative_zero_is_normalized(self):
        payload = {"data": [{"provider": "copilot", "kind": "subscription", "windows": [
            {"name": "Premium requests", "unit": "requests", "amount": 0, "limit": 100, "used": -0.0},
        ]}]}
        entry, = digest.magpie_quota_headroom(payload)
        self.assertNotIn("credits_used", entry)
        self.assertNotIn("credits_limit", entry)
        self.assertEqual(entry["summary"], "0.0% used")
        self.assertEqual(json.dumps(entry["used_pct"]), "0.0")

    def test_billing_markdown_and_quota_only_render_public_fields(self):
        quota = digest.magpie_quota_headroom(magpie_quota_fixture())
        self.assertEqual(quota[0], {
            "provider": "copilot", "label": "Copilot", "summary": "98.1% used (1.9% remaining) until 2027-01-01",
            "used_pct": 98.146, "remaining_pct": 1.854, "reset_at_utc": "2027-01-01T00:00:00Z",
        })
        self.assertEqual((quota[1]["credits_used"], quota[1]["credits_limit"]), (688.22, 10000))
        self.assertEqual(quota[2]["used_pct"], 8)
        self.assertEqual(quota[3]["used_pct"], 0)
        self.assertIsNone(quota[3]["reset_at_utc"])
        report = readout([], magpie=magpie_day(), openrouter_week={"magpie:openrouter": 0.00022957}, quota_headroom=quota)
        self.assertEqual(report["billing_headline"]["metered_cash"]["routes"], [
            {"route": "magpie:openrouter", "today_usd": 0.0, "prev_7d_daily_avg_usd": 0.00022957},
        ])
        output = io.StringIO()
        with redirect_stdout(output):
            digest.render_markdown(report)
        markdown = output.getvalue()
        self.assertIn("Metered cash (access=api): today $0.00 · prev 7d $0.00022957/day", markdown)
        self.assertIn("Subscription plan cost: Google AI Ultra $8.06/day ($250.00/mo) · "
                      "Copilot, Kiro, Codex: price not recorded", markdown)
        self.assertIn("Subscription usage (list-equivalent): Antigravity $0.00 · Codex $0.00 · "
                      "Copilot $0.00 · Kiro $0.00–$0.00", markdown)
        self.assertIn("Quota headroom: Copilot 98.1% used (1.9% remaining) until 2027-01-01", markdown)
        self.assertIn("Kiro 688.22 / 10,000 credits used (6.9%)", markdown)
        self.assertIn("Codex 8.0% used (92.0% remaining)", markdown)
        for rendered in (markdown, report["eod_projection"]["note"],
                         report["antigravity_views"]["digest_headline_view"]["cause"]):
            self.assertNotIn("cash-burn", rendered.lower())
        for rendered in (markdown, json.dumps(report, allow_nan=False)):
            self.assertNotIn("private-", rendered)
            self.assertNotIn("private@example.invalid", rendered)

    def test_claude_freshness_sql_excludes_kiro_at_both_scopes(self):
        predicate = "s.harness_key = 'claude' AND NOT f.cache_unknown"
        self.assertIn(f"max(f.ts) FILTER (WHERE {predicate}) AS claude,", digest.MACHINE_FRESHNESS_SQL)
        self.assertIn(f"WHERE f.usage_owner = 'exclusive' AND {predicate}) AS VARCHAR)\n"
                      "       AS claude_last_ingest_utc", digest.SOURCE_FRESHNESS_SQL)

    def test_lane_resolution_from_active_peers(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "peers.md"
            path.write_text(PEERS, encoding="utf-8")
            peer_lanes = digest.read_peer_lanes(path)
        for repo, host, workspace, expected in (
            (AWB_REPO, "host-c", COASE_PROJECT, "Coase · Chief of Staff"),
            (AWB_REPO, "host-b", AWB_PROJECT, "agent-workbench"),
            (AWB_REPO, None, None, "unattributed"),
            (AWB_REPO, "host-c", "/other/agent-workbench", "unattributed"),
            (AWB_REPO, "host-b", COASE_PROJECT, "unattributed"),
            (AWB_REPO, "host-c", COASE_PROJECT + "/subdir", "unattributed"),
            (AWB_REPO, "host-c", COASE_PROJECT + "-worktree", "unattributed"),
            (AWB_REPO, "host-c", "/prefix" + COASE_PROJECT, "unattributed"),
            (SEMON_REPO, None, None, "semon"),
            (SEMON_REPO, "host-b", HAYEK_PROJECT, "hayek"),
            ("unknown", "host-b", "/work/kirzner", "kirzner"),
            ("unknown", "host-b", "/work/blog", "kirzner"),
            ("github.com/example-org/blog", None, None, "kirzner"),
            ("github.com/example-org/operator-config", None, None, "Coase · Chief of Staff"),
            ("github.com/example-org/commercial", None, None, "crawlab"),
            ("github.com/example-org/infra", None, None, "infra"),
            ("github.com/onsager-ai/duhem", None, None, "duhem"),
            ("github.com/onsager-ai/ostrom", None, None, "ostrom"),
            ("github.com/onsager-ai/perrow", None, None, "perrow"),
            ("github.com/onsager-ai/tolmap", None, None, "tolmap"),
        ):
            with self.subTest(repo=repo, host=host, workspace=workspace):
                self.assertEqual(digest.lane(repo, host, workspace, peer_lanes), expected)

    def test_multiple_workspace_claims_block_repo_fallback(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "peers.md"
            path.write_text(PEERS + (
                "| Other | host-b | env | thread | active | /work/blog | onsager-ai/kirzner |\n"
                "| Other | host-b | env | thread | active | /work/blog | |\n"
            ), encoding="utf-8")
            peer_lanes = digest.read_peer_lanes(path)
        self.assertEqual(digest.lane(SEMON_REPO, "host-b", "/work/blog", peer_lanes), "unattributed")
        self.assertEqual(digest.lane("github.com/onsager-ai/kirzner", None, None, peer_lanes), "unattributed")
        self.assertEqual(
            digest.lane("github.com/onsager-ai/kirzner", "host-b", "/work/kirzner", peer_lanes),
            "kirzner")

    def test_missing_peers_file_leaves_usage_unattributed(self):
        with TemporaryDirectory() as temp:
            peer_lanes = digest.read_peer_lanes(Path(temp) / "missing.md")
        report = readout([step(usd_est=0.14)], peer_lanes=peer_lanes)
        lane, = report["by_lane"]
        self.assertEqual((lane["lane"], lane["usd_est"]), ("unattributed", 0.14))

    def test_workspace_attribution_uses_origin_keys_with_custom_or_shared_display_names(self):
        # Keep the joins intact while adapting DuckDB syntax to the SQLite fixture.
        # Each fixture lookup has one run per origin, so QUALIFY would retain every row.
        lookups = re.sub(r"\n QUALIFY row_number\(\) OVER \(.*?\) = 1", "",
                         digest.THREAD_LOOKUPS, flags=re.DOTALL)
        period_steps = digest.AGGREGATE_SQL.split("), step_groups AS (", 1)[0]
        anti_turns = digest.ANTI_TURNS.format(start="?", end="?").replace(
            "strftime(t.started_at, '%Y%m%d')", "strftime('%Y%m%d', t.started_at)")
        sql = f"""WITH {lookups}, {period_steps}), anti_turns AS ({anti_turns})
            SELECT 'step' AS kind, host, hostname, machine_key, repo_key, workspace_root,
                   native_session_id, harness_key, usd_est FROM period_steps
            UNION ALL
            SELECT 'antigravity', host, hostname, NULL, repo_key, workspace_root, NULL,
                   'antigravity', usd_est FROM anti_turns
        """

        with TemporaryDirectory() as temp, closing(sqlite3.connect(":memory:")) as db:
            db.row_factory = sqlite3.Row
            db.create_function("concat", 2, lambda prefix, key: prefix + key)
            db.create_function("json_extract_string", 2, lambda mapping, pointer: json.loads(mapping).get(pointer[1:]))
            db.create_function("greatest", -1, max)
            db.executescript("""
                CREATE TABLE dim_machine (machine_key, display_name);
                CREATE TABLE dim_session (session_uid, machine_key, harness_key, native_session_id, repo_key);
                CREATE TABLE dim_t3_thread (machine_key, thread_id, root_thread_id, repo_key, workspace_root);
                CREATE TABLE fact_t3_run (machine_key, native_session_id, thread_id);
                CREATE TABLE fact_antigravity_run (session_uid, run_id, thread_id);
                CREATE TABLE v_turn_cost (session_uid, run_id, started_at, executed_model, selected_model,
                    input_tokens, output_tokens, cached_input_tokens, cache_creation_tokens, usd_est);
                CREATE TABLE v_step_cost (session_uid, date_key, repo_key, model_key, cache_unknown,
                    prompt_size_tokens, input_tokens, output_tokens, cache_read_tokens,
                    cache_write_5m_tokens, cache_write_1h_tokens, usd_est, usage_owner);
                INSERT INTO fact_t3_run VALUES ('host-b', 'coase', 'shared-thread');
                INSERT INTO fact_antigravity_run VALUES
                    ('a1', 'shared-run', 'shared-thread'), ('a2', 'shared-run', 'shared-thread');
                INSERT INTO v_turn_cost VALUES
                    ('a1', 'shared-run', '2026-12-02T08:00:00Z', 'gemini-4-neon', NULL, 100, 20, 30, 0, 6),
                    ('a2', 'shared-run', '2026-12-02T08:00:00Z', 'gemini-4-neon', NULL, 100, 20, 30, 0, 7);
            """)
            db.executemany("INSERT INTO dim_t3_thread VALUES (?, 'shared-thread', NULL, ?, ?)", [
                ("host-b", AWB_REPO, AWB_PROJECT), ("host-c", AWB_REPO, COASE_PROJECT),
            ])
            db.executemany("INSERT INTO dim_session VALUES (?, ?, ?, ?, ?)", [
                (uid, origin, harness, native_id, AWB_REPO)
                for uid, origin, harness, native_id in (
                    ("s1", SG_ORIGIN, "codex", "coase"), ("s2", HP_ORIGIN, "codex", "coase"),
                    ("s3", SG_ORIGIN, "codex", "ambiguous"), ("s4", SG_ORIGIN, "claude", "coase"),
                    ("s5", HP_ORIGIN, "claude", "coase"), ("a1", SG_ORIGIN, "antigravity", "a1"),
                    ("a2", HP_ORIGIN, "antigravity", "a2"),
                )
            ])
            db.executemany(
                "INSERT INTO v_step_cost VALUES (?, 20261202, ?, 'gpt-6.2-sol', 0, 0, 100, 20, 30, 0, 0, ?, 'exclusive')",
                [(uid, AWB_REPO, cost) for uid, cost in (("s1", 2), ("s2", 1), ("s3", 3), ("s4", 4), ("s5", 5))],
            )
            root = Path(temp)
            peers_path = root / "peers.md"
            peers_path.write_text(PEERS, encoding="utf-8")
            peer_lanes = digest.read_peer_lanes(peers_path)
            received_dir = root / "received-indexes"
            machine = received_dir / "machine-fixture"
            machine.mkdir(parents=True)
            write_workspace_origin(machine, SG_ORIGIN, "host-c")
            write_workspace_origin(root, HP_ORIGIN)
            write_native_index(machine / "sessions-index.sqlite3", [("codex", "coase", "/stale")], version=(66, 8))
            write_native_index(machine / "sessions-index.rebuilt-66-9.sqlite3",
                               [("codex", "coase", "/stale")], version=(66, 9))
            index = machine / "sessions-index.rebuilt-66-43.sqlite3"
            local_index = root / "local.sqlite3"
            write_native_index(index, [
                ("codex", "coase", COASE_PROJECT), ("codex", "coase", ""),
                ("codex", "ambiguous", COASE_PROJECT), ("codex", "ambiguous", COASE_PROJECT + "/subdir"),
                ("claude", "coase", COASE_PROJECT),
            ])
            write_native_index(local_index, [("claude", "coase", HAYEK_PROJECT)])
            with patch.object(digest.socket, "gethostname", return_value="host-b"):
                origins = digest.workspace_origins(received_dir, local_index)
            mapping = json.dumps({key: hostname for key, (hostname, _) in origins.items()})
            for aliases in (("custom-owner", "host-b"), ("host-b", "host-b")):
                with self.subTest(aliases=aliases):
                    db.execute("DELETE FROM dim_machine")
                    db.executemany("INSERT INTO dim_machine VALUES (?, ?)", zip((SG_ORIGIN, HP_ORIGIN), aliases))
                    queried = db.execute(sql, (mapping, 20261202, 20261202,
                                               "2026-12-02T00:00:00Z", "2026-12-03T00:00:00Z"))
                    rows = [(row["kind"], dict(row)) for row in queried]
                    with patch.object(digest.sqlite3, "connect", wraps=sqlite3.connect) as connect:
                        digest.resolve_native_workspaces(rows, peer_lanes[0], origins)
                    connect.assert_has_calls([
                        call(path.as_uri() + "?mode=ro", uri=True, timeout=5) for path in (index, local_index)
                    ], any_order=True)
                    self.assertEqual(connect.call_count, 2)
                    report = readout([(anti if kind == "antigravity" else step)(**{
                        key: value for key, value in row.items() if key != "kind"
                    }) for kind, row in rows], peer_lanes=peer_lanes)
                    self.assertEqual({row["lane"]: row["usd_est"] for row in report["by_lane"]}, {
                        "Coase · Chief of Staff": 12, "agent-workbench": 8, "hayek": 5, "unattributed": 3,
                    })

            with self.subTest(canonical_hostname_shared_by_distinct_origins=True):
                # Both origins have a Claude checkout at the exact path registered to Coase.
                with closing(sqlite3.connect(local_index)) as native, native:
                    native.execute("UPDATE files SET cwd = ?", (COASE_PROJECT,))
                db.execute("UPDATE v_step_cost SET repo_key = ? WHERE session_uid = 's5'", (SEMON_REPO,))
                with patch.object(digest.socket, "gethostname", return_value="host-c"):
                    origins = digest.workspace_origins(received_dir, local_index)
                mapping = json.dumps({key: hostname for key, (hostname, _) in origins.items()})
                queried = db.execute(sql, (mapping, 20261202, 20261202,
                                           "2026-12-02T00:00:00Z", "2026-12-03T00:00:00Z"))
                rows = [(row["kind"], dict(row)) for row in queried]
                digest.resolve_native_workspaces(rows, peer_lanes[0], origins)
                report = readout([(anti if kind == "antigravity" else step)(**{
                    key: value for key, value in row.items() if key != "kind"
                }) for kind, row in rows], peer_lanes=peer_lanes)
                self.assertEqual({row["lane"]: row["usd_est"] for row in report["by_lane"]}, {
                    "semon": 5, "unattributed": 23,
                })

    def test_enrollment_id_fallback_does_not_claim_peer_hostname(self):
        with TemporaryDirectory() as temp:
            received_dir = Path(temp)
            real = received_dir / "real-enrollment"
            fallback = received_dir / "host-c"
            for directory, namespace in ((real, SG_ORIGIN), (fallback, HP_ORIGIN)):
                directory.mkdir()
                write_workspace_origin(directory, namespace, "host-c")
                write_native_index(directory / "sessions-index.sqlite3", [])

            origins = digest.workspace_origins(received_dir, received_dir / "local.sqlite3")
            self.assertEqual(origins, {SG_ORIGIN: ("host-c", real / "sessions-index.sqlite3")})

    def test_local_index_prefers_highest_schema_then_parser_version(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            base = root / "sessions-index.sqlite3"
            write_native_index(base, [], version=(66, 8))
            self.assertEqual(digest.native_index_path(root, None), base)
            for suffix, version in (("9-99", (9, 99)), ("66-9", (66, 9)), ("66-43", (66, 43)),
                                    ("99-99", (66, 43)), ("99-99.tmp", (99, 99))):
                write_native_index(root / f"sessions-index.rebuilt-{suffix}.sqlite3", [], version=version)
            self.assertEqual(digest.native_index_path(root, str(root / "sessions-index.json")),
                             root / "sessions-index.rebuilt-66-43.sqlite3")

    def test_active_base_index_wins_over_stale_rebuild(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            base = root / "sessions-index.sqlite3"
            stale = root / "sessions-index.rebuilt-66-9.sqlite3"
            write_native_index(base, [], version=(66, 43))
            write_native_index(stale, [], version=(66, 9))
            os.utime(base, (1, 1))
            os.utime(stale, (3, 3))
            self.assertEqual(digest.native_index_path(root, None), base)

            rebuilt = root / "sessions-index.rebuilt-66-43.sqlite3"
            write_native_index(rebuilt, [], version=(66, 43))
            os.utime(rebuilt, (2, 2))
            self.assertEqual(digest.native_index_path(root, None), rebuilt)
            os.utime(base, (4, 4))
            self.assertEqual(digest.native_index_path(root, None), base)

    def test_large_received_index_attributes_coase_without_sending_native_bindings(self):
        other_ids = [f"private-session-{i:04d}-b971-4bfa-96d5-4e67194e88c2" for i in range(3500)]
        native_id = "coase-last-private-session"
        ids = [*other_ids, native_id]
        old_bulk_parameter = json.dumps([
            {"host": "host-c", "harness": "codex", "cwd": COASE_PROJECT, "ids": ids},
        ], separators=(",", ":"))
        self.assertGreater(len(old_bulk_parameter.encode()), 131_072)

        coase_step = step(host="custom-owner", hostname="host-c", machine_key=SG_ORIGIN,
                          repo_key=AWB_REPO, workspace_root=None, native_session_id=native_id, usd_est=2)
        responses = [aggregate_response("1", [coase_step]), {"snapshot": "1", "rows": []}]
        output = io.StringIO()
        with TemporaryDirectory() as temp:
            root = Path(temp)
            peers_path = root / "peers.md"
            peers_path.write_text(PEERS, encoding="utf-8")
            received_dir = root / "received-indexes"
            machine = received_dir / "machine-fixture"
            machine.mkdir(parents=True)
            write_workspace_origin(machine, SG_ORIGIN, "host-c")
            write_native_index(machine / "sessions-index.sqlite3", [("codex", key, COASE_PROJECT) for key in ids])
            argv = ["digest", "--date", str(TODAY), "--peers-file", str(peers_path),
                    "--received-indexes-dir", str(received_dir), "--local-index-db", str(root / "missing.sqlite3"),
                    "--no-agy-poll", "--agy-usage-cache", str(root / "missing.json"),
                    "--no-magpie", "--no-analytics-manifest", "--ag-log-glob", NO_LOGS]
            with (patch("sys.argv", argv), redirect_stdout(output),
                  patch.object(subprocess, "run", side_effect=[
                      subprocess.CompletedProcess([], 0, stdout=json.dumps(response)) for response in responses
                  ]) as run):
                digest.main()
        self.assertEqual(run.call_count, 2)
        for entry in run.call_args_list:
            command = entry.args[0]
            params = command[command.index("--params") + 1]
            self.assertLess(len(params.encode()), 512)
            self.assertNotIn(native_id, params)
            self.assertNotIn(COASE_PROJECT, params)
        report = json.loads(output.getvalue())
        only_lane, = report["by_lane"]
        self.assertEqual((only_lane["lane"], only_lane["usd_est"]), ("Coase · Chief of Staff", 2))
        self.assertNotIn(native_id, output.getvalue())
        self.assertNotIn(COASE_PROJECT, output.getvalue())

    def test_t3_lookup_sql_collapses_before_fact_joins_and_redacts_workspace(self):
        sql = digest.SQL
        self.assertNotIn("nullif", sql.lower())
        self.assertIn("PARTITION BY r.machine_key, r.native_session_id", sql)
        self.assertIn("PARTITION BY a.session_uid, a.run_id", sql)
        anti_qualify = sql.split("), anti_thread_lookup AS (", 1)[1].split("\n)", 1)[0]
        self.assertIn("ORDER BY a.started_at DESC NULLS LAST, a.thread_id, th.machine_key", anti_qualify)
        self.assertIn("QUALIFY row_number()", sql)
        self.assertIn("LEFT JOIN step_thread_lookup thread ON thread.machine_key = origin.unique_hostname\n"
                      "      AND thread.native_session_id = s.native_session_id", sql)
        self.assertIn("LEFT JOIN anti_thread_lookup thread ON thread.session_uid = t.session_uid AND thread.run_id = t.run_id", sql)
        self.assertNotIn(" || ", sql)
        self.assertIn("WHEN th.repo_key IS NOT NULL AND th.repo_key <> 'unknown' THEN th.repo_key", sql)
        self.assertIn("th.machine_key = r.machine_key AND th.thread_id = r.thread_id", sql)
        self.assertIn("root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id", sql)
        self.assertIn("JOIN thread_lookup th ON th.machine_key = origin.unique_hostname AND th.thread_id = a.thread_id",
                      sql)
        self.assertNotIn("thread.machine_key = s.machine_key", sql)
        self.assertNotIn("th.machine_key = ds.machine_key", sql)
        expression = ("SELECT CASE WHEN ? IS NOT NULL AND ? <> 'unknown' THEN ? "
                      "WHEN ? IS NOT NULL AND ? <> 'unknown' THEN ? ELSE 'unknown' END")
        with closing(sqlite3.connect(":memory:")) as db:
            self.assertEqual(db.execute(expression, ("known-child", "known-child", "known-child",
                                                       "unknown", "unknown", "unknown")).fetchone()[0], "known-child")
            self.assertEqual(db.execute(expression, ("unknown", "unknown", "unknown",
                                                       "known-root", "known-root", "known-root")).fetchone()[0], "known-root")
        private_path = "/home/user/.t3/scratch/2026-11-26-research-pm-private"
        report = readout([step(repo_key="unknown", workspace_root=private_path, usd_est=0.14)])
        encoded = json.dumps(report)
        output = io.StringIO()
        with redirect_stdout(output):
            digest.render_markdown(report)
        for rendered in (encoded, output.getvalue()):
            self.assertNotIn("/home/", rendered)
            self.assertNotIn("/.t3/scratch/", rendered)

    def test_cli_attributes_current_and_prior_costs_using_peers_file(self):
        groups = [
            step(repo_key=AWB_REPO, hostname="host-c", workspace_root=COASE_PROJECT, usd_est=2),
            anti(repo_key=AWB_REPO, hostname="host-c", workspace_root=COASE_PROJECT,
                 usd_est=3, has_executed_model=True),
            step(repo_key=AWB_REPO, hostname="host-c", workspace_root=COASE_PROJECT, date_key=20261201, usd_est=7),
            step(repo_key=AWB_REPO, hostname="host-b", workspace_root=AWB_PROJECT, usd_est=1),
            step(repo_key=AWB_REPO, usd_est=1),
            step(repo_key="unknown", hostname="host-b", workspace_root=HAYEK_PROJECT, usd_est=0.14),
        ]
        with TemporaryDirectory() as temp:
            path = Path(temp) / "peers.md"
            path.write_text(PEERS, encoding="utf-8")
            argv = ["digest", "--date", str(TODAY), "--no-agy-poll",
                    "--agy-usage-cache", str(path.with_suffix(".json")), "--no-magpie",
                    "--no-analytics-manifest", "--ag-log-glob", NO_LOGS]
            for env_path, flags, expected in (
                ("", [], {"unattributed": 7.14}),
                (str(path), [], {
                    "Coase · Chief of Staff": 5, "agent-workbench": 1, "unattributed": 1, "hayek": 0.14,
                }),
                (str(path.with_name("missing.md")), ["--peers-file", str(path)], {
                    "Coase · Chief of Staff": 5, "agent-workbench": 1, "unattributed": 1, "hayek": 0.14,
                }),
            ):
                with self.subTest(env_path=env_path, flags=flags):
                    output = io.StringIO()
                    with (patch("sys.argv", argv + flags), redirect_stdout(output),
                          patch.dict(os.environ, {"SEMON_PEERS_FILE": env_path}),
                          patch.object(digest, "report_rows",
                                       return_value=(aggregate_response("1", groups), [], None))):
                        digest.main()
                    report = json.loads(output.getvalue())
                    lanes = {row["lane"]: row for row in report["by_lane"]}
                    self.assertEqual({name: row["usd_est"] for name, row in lanes.items()}, expected)
                    if "Coase · Chief of Staff" in lanes:
                        self.assertEqual(lanes["Coase · Chief of Staff"]["prev_7d_daily_avg"]["usd_est"], 1)
                    self.assertEqual(report["pricing_coverage"]["total_tokens"], 800)
                    self.assertNotIn("/home/", output.getvalue())

    def test_all_sources_fresh_and_stale_threshold_boundary(self):
        report = readout([])
        freshness = report["freshness"]
        self.assertEqual(freshness["stale_threshold_minutes"], 120)
        self.assertEqual(freshness["stale_sources"], [])
        self.assertEqual(set(freshness["sources"]), set(digest.SOURCE_NAMES))
        self.assertTrue(all(source["status"] == "fresh" for source in freshness["sources"].values()))
        boundary = {**SOURCE_FRESH, "codex_last_ingest_utc": "2026-12-02T13:00:00Z"}
        at_boundary = readout([], source_data=boundary)
        self.assertEqual(at_boundary["freshness"]["sources"]["codex"]["status"], "fresh")
        over = {**boundary, "codex_last_ingest_utc": "2026-12-02T12:59:59Z"}
        stale = readout([], source_data=over)
        self.assertEqual(stale["freshness"]["sources"]["codex"]["status"], "stale")
        self.assertIn("no newer Codex steps recorded", stale["freshness"]["sources"]["codex"]["cause"])

    def test_warehouse_stale_causes_inventory_idle_and_old_manifest(self):
        stale_data = {**SOURCE_FRESH, "claude_last_ingest_utc": "2026-12-02T10:00:00Z",
                      "codex_last_ingest_utc": "2026-12-02T10:00:00Z",
                      "kiro_last_ingest_utc": "2026-12-02T10:00:00Z"}
        inventory_manifest = {**FRESH_MANIFEST, "warehouse_cursor_phase": {
            "phase": "inventory", "snapshot": 9001, "after_ordinal": 336, "through_ordinal": 500}}
        inventory = readout([], source_data=stale_data, manifest=inventory_manifest)["freshness"]
        self.assertIn("336/500", inventory["sources"]["claude"]["cause"])
        self.assertIn("336/500", inventory["sources"]["kiro"]["cause"])
        idle = readout([], source_data=stale_data, manifest=FRESH_MANIFEST)["freshness"]
        self.assertIn("materialized recently", idle["sources"]["kiro"]["cause"])
        old_manifest = {**FRESH_MANIFEST, "manifest_mtime_utc": "2026-12-02T10:00:00Z"}
        old = readout([], source_data=stale_data, manifest=old_manifest)["freshness"]
        self.assertIn("not republished in >2h", old["sources"]["claude"]["cause"])

    def test_antigravity_t3_and_missing_source_causes(self):
        stale_data = {**SOURCE_FRESH,
                      "antigravity_latest_turn_utc": "2026-12-02T10:00:00Z",
                      "antigravity_latest_transcript_step_utc": None,
                      "antigravity_transcript_step_count": 0,
                      "t3_materialized_at_utc": "2026-12-02T10:00:00Z",
                      "t3_latest_run_at_utc": "2026-12-02T14:30:00Z"}
        freshness = readout([], source_data=stale_data)["freshness"]
        self.assertIn("materializer failing or paused", freshness["sources"]["antigravity"]["cause"])
        self.assertIn("materialized_at is >2h old", freshness["sources"]["t3"]["cause"])
        missing_data = {**SOURCE_FRESH, "kiro_last_ingest_utc": None}
        missing = readout([], source_data=missing_data)["freshness"]["sources"]["kiro"]
        self.assertEqual(missing["status"], "missing")
        self.assertEqual(missing["cause"], "no ingested rows in analytics store")

    def test_warehouse_cursor_parsing_and_backfill_label(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            def manifest(after, through, phase="inventory"):
                path.write_text(json.dumps({"checkpoints": {"origin-private": {"cursor": {
                    "phase": phase, "after": after, "through": through}}}}))
                return digest.read_analytics_manifest(path)
            descending = manifest("warehouse-source-desc/00000000000000004992/09223372036854772258",
                                  "warehouse-source-desc/00000000000000004992/~")
            cursor = descending["warehouse_cursor_phase"]
            self.assertEqual(cursor["through_ordinal"], 4992)
            self.assertEqual(cursor["after_ordinal"], 1443)
            self.assertEqual(cursor["backfill_pct"], 28)
            at_start = manifest("warehouse-source-desc/00000000000000004992/~",
                                "warehouse-source-desc/00000000000000004992/~")
            self.assertEqual(at_start["warehouse_cursor_phase"]["backfill_pct"], 0)
            self.assertEqual(at_start["warehouse_cursor_phase"]["after_ordinal"], 0)
            self.assertEqual(at_start["warehouse_cursor_phase"]["through_ordinal"], 4992)
            at_start_report = readout([step(usd_est=100)], manifest=at_start)
            self.assertEqual(at_start_report["freshness"]["window_coverage_label"],
                             "partial: backfill 0% done")
            near_complete = manifest("warehouse-source-desc/00000000000000004992/09223372036854775787",
                                     "warehouse-source-desc/00000000000000004992/~")
            self.assertEqual(near_complete["warehouse_cursor_phase"]["backfill_pct"], 99)
            self.assertEqual(readout([], manifest=near_complete)["freshness"]["window_coverage_label"],
                             "partial: backfill 99% done")
            ascending = manifest("warehouse-source/00000000000000000336",
                                 "warehouse-source/00000000000000000500/price-v1")
            self.assertEqual(ascending["warehouse_cursor_phase"]["after_ordinal"], 336)
            self.assertEqual(ascending["warehouse_cursor_phase"]["through_ordinal"], 500)
            self.assertEqual(ascending["warehouse_cursor_phase"]["backfill_pct"], 67)
            report = readout([step(usd_est=100)], manifest=descending)
            self.assertEqual(report["freshness"]["backfill_pct"], 28)
            self.assertEqual(report["freshness"]["window_coverage_label"], "partial: backfill 28% done")
            output = io.StringIO()
            with redirect_stdout(output):
                digest.render_markdown(report)
            rendered = output.getvalue()
            self.assertGreaterEqual(rendered.count("partial: backfill 28% done"), 7)
            for line in rendered.splitlines():
                if any(marker in line for marker in ("Previous 7 days", "Kiro cache_unknown", "Prior 7-day average",
                                                     "Month-to-date", "Token burn proxy", "Previous 7-day daily average")):
                    self.assertIn("partial: backfill 28% done", line)
            self.assertIn("partial: backfill 28% done", report["eod_projection"]["note"])
            incremental = manifest("warehouse-source-desc/00000000000000004992/09223372036854772258",
                                   "warehouse-source-desc/00000000000000004992/~", phase="incremental")
            incremental_report = readout([step(usd_est=100), anti(usd_est=150)], manifest=incremental)
            self.assertIsNone(incremental_report["freshness"]["backfill_pct"])
            self.assertIsNone(incremental_report["freshness"]["window_coverage_label"])
            output = io.StringIO()
            with redirect_stdout(output):
                digest.render_markdown(incremental_report)
            self.assertNotIn("partial: backfill", output.getvalue())
            self.assertNotIn("partial: backfill", incremental_report["eod_projection"]["note"])

            for after, through in ((None, "warehouse-source-desc/00000000000000004992/~"),
                                   ("bad-cursor", "warehouse-source-desc/00000000000000004992/~"),
                                   ("warehouse-source-desc/00000000000000004992/~",
                                    "warehouse-source-desc/00000000000000000000/~")):
                unknown = manifest(after, through)
                unknown_report = readout([step(usd_est=100), anti(usd_est=150)], manifest=unknown)
                self.assertIsNone(unknown_report["freshness"]["backfill_pct"])
                self.assertEqual(unknown_report["freshness"]["window_coverage_label"],
                                 "partial: backfill progress unknown")
                output = io.StringIO()
                with redirect_stdout(output):
                    digest.render_markdown(unknown_report)
                rendered = output.getvalue()
                self.assertIn("Previous 7 days", rendered)
                self.assertIn("Month-to-date", rendered)
                self.assertGreaterEqual(rendered.count("(partial: backfill progress unknown)"), 2)

    def test_skipped_received_machines_mark_today_and_window_coverage(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            sidecar = path.with_name("received-status.json")
            for phase, after, backfill in (
                ("incremental", None, None),
                ("inventory", "warehouse-source/00000000000000000336", "backfill 67% done"),
                ("inventory", None, "backfill progress unknown"),
            ):
                path.write_text(json.dumps({"checkpoints": {"origin-private": {"cursor": {
                    "phase": phase, "after": after, "through": "warehouse-source/00000000000000000500",
                }}}}))
                for count in (0, 1, 2):
                    with self.subTest(phase=phase, after=after, count=count):
                        names = ["host-a", "host-c"][:count]
                        sidecar.write_text(json.dumps(received_status((name, []) for name in names)))
                        manifest = digest.read_analytics_manifest(path)
                        report = readout([step(usd_est=100)], manifest=manifest)
                        freshness = report["freshness"]
                        skipped = f"{count} machine(s) skipped" if count else None
                        today_label = f"partial: {skipped}" if skipped else None
                        causes = [cause for cause in (backfill, skipped) if cause]
                        window_label = "partial: " + "; ".join(causes) if causes else None
                        self.assertEqual(freshness["skipped_machines_count"], count)
                        self.assertEqual(freshness["skipped_machines"], names)
                        self.assertEqual(freshness["today_coverage_label"], today_label)
                        self.assertEqual(freshness["window_coverage_label"], window_label)
                        output = io.StringIO()
                        with redirect_stdout(output):
                            digest.render_markdown(report)
                        rendered = output.getvalue()
                        if count:
                            self.assertIn(today_label, json.dumps(report))
                            self.assertIn(f"Today ({today_label})", rendered)
                            self.assertIn(f"Metered cash (access=api): today ({today_label})", rendered)
                            self.assertIn(window_label, report["eod_projection"]["note"])
                            self.assertIn(window_label, readout([], manifest=manifest)["eod_projection"]["note"])
                            for line in rendered.splitlines():
                                if any(marker in line for marker in (
                                    "Previous 7 days", "Kiro cache_unknown", "Prior 7-day average",
                                    "Month-to-date", "Token burn proxy", "Previous 7-day daily average",
                                )):
                                    self.assertIn(window_label, line)
                                if line.startswith("Subscription usage (list-equivalent):"):
                                    self.assertIn(today_label, line)
                        else:
                            self.assertNotIn("machine(s) skipped", rendered)
                            self.assertNotIn("machine(s) skipped", json.dumps(report))

    def test_received_status_is_independent_of_manifest_and_invalid_status_is_ignored(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            sidecar = path.with_name("received-status.json")
            sidecar.write_text(json.dumps(received_status([("host-a", [])])))
            summary = digest.read_analytics_manifest(path)
            self.assertIsNone(summary["generation"])
            self.assertEqual(summary["skipped_machines_count"], 1)
            self.assertEqual(summary["skipped_machines"], ["host-a"])
            for raw, expected_count, expected_names in (
                ("{", 0, []),
                ("[]", 0, []),
                (json.dumps({**received_status([("host-a", [])]), "skipped_count": True}),
                 1, ["host-a"]),
                (json.dumps({**received_status([("host-a", [])]),
                             "skipped_count": 2, "skipped_machines": ["unrelated"]}), 1, ["host-a"]),
                (json.dumps(received_status([(temp, [])])), 1, []),
            ):
                with self.subTest(raw=raw):
                    sidecar.write_text(raw)
                    summary = digest.read_analytics_manifest(path)
                    self.assertEqual(summary["skipped_machines_count"], expected_count)
                    self.assertEqual(summary["skipped_machines"], expected_names)

    def test_received_status_keeps_valid_names_when_an_item_is_not_a_string(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            sidecar = path.with_name("received-status.json")
            sidecar.write_text(json.dumps(received_status([(None, []), ("host-b", [])])))
            self.assertEqual(digest.read_received_status(sidecar),
                             [{"label": None, "origins": []}, {"label": "host-b", "origins": []}])
            manifest = digest.read_analytics_manifest(path)
        report = readout([], manifest=manifest, magpie=magpie_day(),
                         machines=[("origin-a", "host-b", FACT_TS, FACT_TS)])
        self.assertEqual(report["freshness"]["skipped_machines_count"], 2)
        self.assertEqual(report["freshness"]["skipped_machines"], ["host-b"])
        harnesses = [row for row in report["freshness"]["harnesses"] if row.get("machine_key") == "origin-a"]
        self.assertEqual([row["status"] for row in harnesses], ["fresh"] * 3)
        by_host = report["reconciliation"]["by_host"]
        self.assertEqual(list(by_host), ["host-b (origin-a)"])
        self.assertEqual(by_host["host-b (origin-a)"]["status"], "coverage_unknown")

    def test_received_status_omits_unrenderable_name_but_keeps_caller_ambiguity(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            sidecar = path.with_name("received-status.json")
            sidecar.write_text(json.dumps(received_status([("/bad/path", [])])))
            self.assertEqual(digest.read_received_status(sidecar), [{"label": None, "origins": []}])
            manifest = digest.read_analytics_manifest(path)
        report = readout([], manifest=manifest, magpie=magpie_day(),
                         machines=[("origin-a", "unknown", FACT_TS, FACT_TS)])
        freshness = report["freshness"]
        self.assertEqual(freshness["skipped_machines_count"], 1)
        self.assertEqual(freshness["skipped_machines"], [])
        self.assertEqual(freshness["today_coverage_label"], "partial: 1 machine(s) skipped")
        harnesses = [row for row in freshness["harnesses"] if row.get("machine_key") == "origin-a"]
        self.assertEqual([row["status"] for row in harnesses], ["fresh"] * 3)
        origin = report["reconciliation"]["by_host"]["unknown (origin-a)"]
        self.assertEqual(origin["status"], "coverage_unknown")
        self.assertEqual(origin["cause"], "a skipped enrollment shares display_name; caller-key reconciliation is ambiguous")

    def test_received_status_matches_exact_origin_with_redacted_display_name(self):
        label = "Office: East"
        office_key = "origin-" + "a" * 64
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            path.with_name("received-status.json").write_text(json.dumps(received_status([(label, [office_key])])))
            manifest = digest.read_analytics_manifest(path)
        office = (office_key, label, FACT_TS, FACT_TS)
        unknown = ("origin-u", "unknown", FACT_TS, FACT_TS)
        cause = "machine was skipped in warehouse materialization"
        for machines in ([office], [office, unknown]):
            with self.subTest(unrelated_origin=len(machines) > 1):
                report = readout([], manifest=manifest, magpie=magpie_day(), machines=machines)
                rows = report["freshness"]["harnesses"]
                self.assertEqual({
                    row["harness"]: (row["status"], row["cause"]) for row in rows
                    if row.get("machine_key") == office_key and row["harness"] in ("claude", "codex")
                }, {"claude": ("coverage_unknown", cause), "codex": ("coverage_unknown", cause)})
                by_host = report["reconciliation"]["by_host"]
                office_label = f"unknown ({office_key})" if unknown in machines else "unknown"
                self.assertEqual(by_host[office_label]["status"], "coverage_unknown")
                self.assertEqual(by_host[office_label]["cause"], cause)
                if unknown not in machines:
                    self.assertEqual(by_host[office_label]["gateway_harness_calls"], 0)
                if unknown in machines:
                    self.assertEqual({
                        row["harness"]: row["status"] for row in rows
                        if row.get("machine_key") == "origin-u" and row["harness"] in ("claude", "codex")
                    }, {"claude": "fresh", "codex": "fresh"})
                self.assertEqual(report["freshness"]["skipped_machines"], [])
                self.assertNotIn(label, json.dumps(report))
                with redirect_stdout(io.StringIO()) as output:
                    digest.render_markdown(report)
                self.assertNotIn(label, output.getvalue())

    def test_literal_unknown_skip_does_not_mark_an_active_origin(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            path.with_name("received-status.json").write_text(json.dumps(received_status([("unknown", [])])))
            manifest = digest.read_analytics_manifest(path)
        for label in ("Office: East", "unknown"):
            with self.subTest(label=label):
                rows = [step(machine_key="origin-office", host=label,
                             native_session_id="office", step_uid="step/resp_0")]
                report = readout(rows, manifest=manifest, magpie=magpie_day(),
                                 machines=[("origin-office", label, FACT_TS, FACT_TS)])
                harnesses = report["freshness"]["harnesses"]
                self.assertEqual({
                    row["harness"]: row["status"] for row in harnesses
                    if row.get("machine_key") == "origin-office" and row["harness"] in ("claude", "codex")
                }, {"claude": "fresh", "codex": "fresh"})
                self.assertEqual({row["harness"]: row["status"] for row in harnesses
                                  if row["harness"] in ("antigravity", "t3")},
                                 {"antigravity": "fresh", "t3": "fresh"})
                origin, = [row for row in report["reconciliation"]["by_host"].values()
                           if row.get("machine_key") == "origin-office"]
                self.assertEqual(origin["harness_calls"], 1)
                self.assertEqual(origin["matched_calls"], 0)
                self.assertEqual(origin["status"], "coverage_unknown")
                self.assertEqual(origin["cause"],
                                 "a skipped enrollment shares display_name; caller-key reconciliation is ambiguous")

    def test_refused_unknown_enrollment_leaves_gateway_calls_unassigned(self):
        healthy = "origin-" + "a" * 64
        refused = "origin-" + "b" * 64
        manifest = {**FRESH_MANIFEST, "skipped_entries": [{"label": "unknown", "origins": [refused]}]}
        machines = [(healthy, "unknown", FACT_TS, "2026-12-02T10:00:00Z")]
        rows = [step(machine_key=healthy, host="unknown", native_session_id="healthy", step_uid="step/resp_0")]
        calls = [
            gateway_call(host="unknown", stamp="2026-12-02T09:00:00Z",
                         native_session="healthy", response_id="resp_0"),
            gateway_call(host="unknown", native_session="refused", response_id="resp_1"),
        ]
        report = readout(rows, machines=machines, manifest=manifest, magpie=magpie_day(calls))
        by_host = report["reconciliation"]["by_host"]
        origin = next(row for row in by_host.values() if row.get("machine_key") == healthy)
        self.assertEqual(origin["harness_calls"], 1)
        self.assertEqual(origin["matched_calls"], 1)
        self.assertIsNone(origin["gateway_harness_calls"])
        self.assertIsNone(origin["gap_calls"])
        self.assertEqual(origin["status"], "coverage_unknown")
        codex = next(row for row in report["freshness"]["harnesses"]
                     if row.get("machine_key") == healthy and row["harness"] == "codex")
        self.assertEqual(codex["status"], "coverage_unknown")
        caller = by_host["unknown"]
        self.assertIsNone(caller.get("machine_key"))
        self.assertEqual(caller["gateway_harness_calls"], 2)
        self.assertIsNone(caller["harness_calls"])
        self.assertIsNone(caller["gap_calls"])

    def test_received_status_does_not_mark_a_redacted_t3_source(self):
        label = "Office: East"
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            path.with_name("received-status.json").write_text(json.dumps(received_status([(label, [])])))
            manifest = digest.read_analytics_manifest(path)
        report = readout([], manifest=manifest, magpie=magpie_day(),
                         t3_sources=[(label, FACT_TS, FACT_TS)])
        row, = [row for row in report["freshness"]["harnesses"] if row["harness"] == "t3"]
        self.assertEqual(row["host"], "unknown")
        self.assertEqual(row["status"], "fresh")
        self.assertNotIn(label, json.dumps(report))
        with redirect_stdout(io.StringIO()) as output:
            digest.render_markdown(report)
        self.assertNotIn(label, output.getvalue())

    def test_received_status_preserves_literal_unknown_skipped_host(self):
        names = ["unknown", "New host"]
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            path.with_name("received-status.json").write_text(
                json.dumps(received_status((name, []) for name in names)))
            manifest = digest.read_analytics_manifest(path)
        report = readout([], manifest=manifest)
        freshness = report["freshness"]
        self.assertEqual(freshness["skipped_machines_count"], 2)
        self.assertEqual(freshness["skipped_machines"], names)
        self.assertEqual(freshness["today_coverage_label"], "partial: 2 machine(s) skipped")
        self.assertEqual(freshness["window_coverage_label"], "partial: 2 machine(s) skipped")

    def test_received_status_preserves_long_fqdn_and_partial_coverage(self):
        names = ["a" * 121 + ".example.com", "b" * 243 + ".example.com"]
        self.assertEqual([len(name) for name in names], [133, 255])
        with TemporaryDirectory() as temp:
            path = Path(temp) / "manifest.json"
            sidecar = path.with_name("received-status.json")
            sidecar.write_text(json.dumps(received_status((name, []) for name in names)))
            self.assertEqual(digest.read_received_status(sidecar),
                             [{"label": name, "origins": []} for name in names])
            manifest = digest.read_analytics_manifest(path)
        freshness = readout([], manifest=manifest)["freshness"]
        self.assertEqual(freshness["skipped_machines_count"], 2)
        self.assertEqual(freshness["skipped_machines"], names)
        self.assertEqual(freshness["today_coverage_label"], "partial: 2 machine(s) skipped")
        self.assertEqual(freshness["window_coverage_label"], "partial: 2 machine(s) skipped")

    def test_manifest_metadata_and_markdown_do_not_leak_paths_or_checkpoint_ids(self):
        with TemporaryDirectory(prefix="private-manifest-path-") as temp:
            path = Path(temp) / "manifest.json"
            path.write_text(json.dumps({"generation": 9, "checkpoints": {
                "origin-private-source-id": json.dumps({"cursor": {"phase": "inventory", "snapshot": 8,
                    "after": "warehouse-source/00000000000000000336",
                    "through": "warehouse-source/00000000000000000500/price-v1", "hash": "private-hash"}})}}))
            manifest = digest.read_analytics_manifest(path)
            self.assertEqual(manifest["generation"], 9)
            self.assertEqual(manifest["warehouse_cursor_phase"], {
                "phase": "inventory", "snapshot": 8, "after_ordinal": 336, "through_ordinal": 500,
                "backfill_pct": 67})
            report = readout([], source_data={**SOURCE_FRESH,
                "claude_last_ingest_utc": "2026-12-02T10:00:00Z"}, manifest=manifest)
            output = io.StringIO()
            with redirect_stdout(output):
                digest.render_markdown(report)
            rendered = output.getvalue()
            self.assertIn("Claude: 2026-12-02T10:00Z · STALE (5h 0m)", rendered)
            self.assertIn("warehouse full inventory sweep", rendered)
            for private in (temp, "origin-private-source-id", "00000000000000000336", "private-hash"):
                self.assertNotIn(private, rendered)

    def test_agy_payload_is_redacted_and_normalizes_epoch(self):
        sanitized = digest.sanitize_agy_usage(agy_fixture(), "2026-12-02T15:00:00Z")
        bucket = sanitized["groups"][0]["buckets"][0]
        self.assertEqual(bucket["used_pct"], 29.9)
        self.assertEqual(bucket["remaining_pct"], 70.1)
        self.assertIsNone(sanitized["groups"][1]["buckets"][0]["reset_time"])
        encoded = json.dumps(sanitized)
        for private in ("conversation_id", "private-conversation", "response", "private response",
                        "usage", "secret", "description", "private description"):
            self.assertNotIn(private, encoded)
        self.assertEqual(set(sanitized), {"fetched_at_utc", "groups"})
        self.assertEqual(set(bucket), {"id", "name", "window", "remaining_fraction", "used_pct",
                                       "remaining_pct", "reset_time"})

    def test_agy_cache_hit_and_expiry(self):
        now = datetime(2026, 12, 2, 15, tzinfo=timezone.utc)
        with TemporaryDirectory() as temp:
            cache = Path(temp) / "usage.json"
            initial = digest.sanitize_agy_usage(agy_fixture(), "2026-12-02T14:30:00Z")
            cache.write_text(json.dumps(initial))
            with patch.object(digest.subprocess, "run") as run:
                fresh = digest.agy_usage(cache, now=now, agy_bin="agy", no_thermal_gate=True)
                self.assertEqual(fresh["source"], "cache")
                run.assert_not_called()
                cache.write_text(json.dumps({**initial, "fetched_at_utc": "2026-12-02T13:59:59Z"}))
                run.return_value = subprocess.CompletedProcess([], 0, json.dumps(agy_fixture()), "")
                updated = digest.agy_usage(cache, now=now, agy_bin="agy", no_thermal_gate=True)
                self.assertEqual(updated["source"], "live")
                run.assert_called_once()
                self.assertEqual(stat.S_IMODE(cache.stat().st_mode), 0o600)
                stored = cache.read_text()
                self.assertNotIn("conversation_id", stored)
                self.assertEqual(set(json.loads(stored)), {"fetched_at_utc", "groups"})

    def test_agy_poll_failure_is_soft_and_does_not_leak_errors(self):
        now = datetime(2026, 12, 2, 15, tzinfo=timezone.utc)
        with TemporaryDirectory() as temp:
            cache = Path(temp) / "usage.json"
            stale = digest.sanitize_agy_usage(agy_fixture(), "2026-12-02T13:00:00Z")
            cache.write_text(json.dumps(stale))
            for result, expected in ((subprocess.CompletedProcess([], 75, "", "/private/path private stderr"),
                                      "thermal_blocked"),
                                     (subprocess.CompletedProcess([], 1, "", "private stderr"), "error"),
                                     (subprocess.TimeoutExpired("agy", 45, stderr="private stderr"), "error")):
                patch_args = ({"side_effect": result} if isinstance(result, subprocess.TimeoutExpired)
                              else {"return_value": result})
                with self.subTest(expected=expected), patch.object(digest.subprocess, "run", **patch_args):
                    usage = digest.agy_usage(cache, now=now, agy_bin="agy", no_thermal_gate=True)
                    self.assertTrue(usage["stale"])
                    self.assertEqual(usage["poll_status"], expected)
                    self.assertNotIn("private", json.dumps(usage))
            cache.unlink()
            with patch.object(digest.subprocess, "run", side_effect=subprocess.TimeoutExpired(
                    "agy", 45, stderr="private stderr")):
                unavailable = digest.agy_usage(cache, now=now, agy_bin="agy", no_thermal_gate=True)
            fields = digest.quota_usage_fields(unavailable)
            self.assertIsNone(fields["ag_quota_pct"])
            self.assertEqual(fields["quota_used_pct_status"], "unavailable (error)")
            self.assertNotIn("private", json.dumps(unavailable))

    def test_live_quota_fields_and_markdown(self):
        usage = digest.sanitize_agy_usage(agy_fixture(), "2026-12-02T15:00:00Z")
        usage.update(source="live", stale=False)
        report = readout([])
        report["antigravity_quota"].update(digest.quota_usage_fields(usage))
        quota = report["antigravity_quota"]
        self.assertEqual(quota["ag_quota_pct"], 29.9)
        self.assertEqual(quota["gemini_weekly_remaining_pct"], 70.1)
        self.assertEqual(quota["gemini_5h_remaining_pct"], 95.0)
        output = io.StringIO()
        with redirect_stdout(output):
            digest.render_markdown(report)
        rendered = output.getvalue()
        self.assertIn("Gemini quota: 70.1% weekly rem (resets 2026-12-08T05:59Z) · "
                      "95.0% 5h rem (resets 2026-12-03T00:42Z) · 3p 100% rem", rendered)
        self.assertNotIn("n/a, owner surface", rendered)

    def test_all_cohorts_priced_with_exact_proxy_and_range(self):
        cache_unknown = {"cache_unknown": True, "cache_read_tokens": 0, "cache_write_5m_tokens": 0,
                         "cache_write_tokens": 0, "total_tokens": 120}
        rows = [
            step(usd_est=0.25),
            step(model_key="onsager/codex/gpt-6.2-astra", context_threshold=272000),
            step(model_key="group/auto-claude-sonnet-5-5"),
            step(model_key="onsager/auto/gemini-4-neon"),
            step(harness_key="claude", model_key="gpt-6.2-sol"),
            step(harness_key="claude", model_key="claude-haiku-5-5", context_threshold=100000),
            step(harness_key="claude", model_key="onsager/auto/claude-opus-5-5", **cache_unknown),
            anti(), anti(usd_est=0.15), anti(usd_est=0.5, has_executed_model=True),
            step(date_key=20261130, model_key="claude-opus-5-5", **cache_unknown),
            anti(date_key=20261130),
        ]
        report = readout(rows)
        self.assertEqual(report["schema"], "semon-digest-cost/v1")
        coverage = report["pricing_coverage"]
        for period in (coverage, coverage["prev_7d"]):
            self.assertEqual(period["priced_pct"], 100.0)
            self.assertEqual(period["unpriced_tokens"], 0)
            self.assertAlmostEqual(sum(period[f"{m}_pct"] for m in ("exact", "proxy", "range")), 100)
        self.assertEqual(coverage["prev_7d_priced_pct"], 100.0)
        self.assertEqual(coverage["fact_step_priced_pct"], 100.0)
        self.assertEqual(coverage["prev_7d_fact_step_priced_pct"], 100.0)
        self.assertEqual(coverage["exact_tokens"], 320)
        self.assertEqual(coverage["proxy_tokens"], 1120)
        self.assertEqual(coverage["range_tokens"], 120)
        methods = coverage["by_method"]
        self.assertAlmostEqual(methods["exact"]["usd_est"], 0.75)
        self.assertAlmostEqual(methods["proxy:gpt-6.2-astra"]["usd_est"], (1600 + 24 + 1200) / 1e6)
        self.assertAlmostEqual(methods["proxy:claude-sonnet-5-5"]["usd_est"], (200 + 3 + 25 + 200) / 1e6)
        self.assertAlmostEqual(methods["proxy:gemini-4-neon"]["usd_est"], (300 + 4.5 + 300) / 1e6 * 2 + 0.15)
        self.assertAlmostEqual(methods["proxy:gpt-6.2-sol"]["usd_est"], (200 + 3 + 200) / 1e6)
        self.assertAlmostEqual(methods["proxy:claude-haiku-5-5"]["usd_est"], (50 + 1.5 + 6.25 + 50) / 1e6)
        self.assertEqual(methods["range"]["usd_range"], [420 / 1e6, 800 / 1e6])
        self.assertAlmostEqual(methods["range"]["usd_est"], 610 / 1e6)
        lane, = report["by_lane"]
        self.assertEqual(lane["prev_7d_daily_avg"]["tokens"], 280 / 7)
        self.assertEqual(lane["total_tokens"], coverage["total_tokens"])
        self.assertEqual(len(report["top_drivers_today"]), 3)
        self.assertEqual(report["freshness"]["dim_repo_known_pct"], 75)

    def test_cache_unknown_haiku_uses_long_context_rates(self):
        row = step(harness_key="claude", model_key="claude-haiku-5-5", cache_unknown=True,
                   context_threshold=100000)
        priced = json.loads(row[1])
        priced["kind"] = "step"
        digest.apply_price(priced)
        self.assertEqual(priced["usd_range"], [55 / 1_000_000, 100 / 1_000_000])

    def test_gemini_carbon_uses_digest_rates(self):
        self.assertEqual(digest.rates_for("gemini-4-carbon", 20261202), (4, 0.20, 0, 0, 20))
        row = json.loads(anti(model_key="gemini-4-carbon")[1])
        row["kind"] = "antigravity"
        digest.apply_price(row)
        self.assertEqual(row["method"], "proxy:gemini-4-carbon")
        self.assertAlmostEqual(row["usd_est"], 806 / 1_000_000)

    def test_recorded_gateway_estimate_keeps_proxy_label(self):
        report = readout([
            step(model_key="onsager/codex/gpt-6.2-sol", usd_est=0.25),
            step(model_key="gpt-6.2-sol", usd_est=0.5),
        ])
        methods = report["pricing_coverage"]["by_method"]
        self.assertEqual(methods["proxy:gpt-6.2-sol"]["usd_est"], 0.25)
        self.assertEqual(methods["exact"]["usd_est"], 0.5)

    def test_codex_gateway_fallback_only_prices_openai_models(self):
        rows = [
            json.loads(step(model_key=f"onsager/codex/{model}")[1])
            for model in ("claude-haiku-5-5", "gemini-4-neon", "gpt-6.2-sol",
                          "gpt-6.2-astra", "gpt-6-luna")
        ]
        for row in rows:
            row["kind"] = "step"
            digest.apply_price(row)

        by_model = {row["model_key"]: row for row in rows}
        for model in ("claude-haiku-5-5", "gemini-4-neon"):
            row = by_model[f"onsager/codex/{model}"]
            self.assertEqual(row["method"], "unpriced")
            self.assertIsNone(row["usd_est"])
        for model, expected in (("gpt-6.2-sol", 403), ("gpt-6.2-astra", 1612),
                                ("gpt-6-luna", 20.3)):
            row = by_model[f"onsager/codex/{model}"]
            self.assertEqual(row["method"], f"proxy:{model}")
            self.assertAlmostEqual(row["usd_est"], expected / 1_000_000, places=12)

    def test_unknown_rates_are_reported_without_overstating_fact_step_coverage(self):
        report = readout([anti(), step(model_key="onsager/codex/gpt-unknown"),
                          step(model_key="other", usd_est=0.25)])
        coverage = report["pricing_coverage"]
        self.assertEqual(coverage["unpriced_tokens"], 160)
        self.assertEqual(coverage["unpriced_by_cause"]["unmatched_gateway_id"], 160)
        self.assertEqual(coverage["fact_step_priced_pct"], 50)

    def test_antigravity_side_by_side_month_math_and_argon_cutover(self):
        totals = record("antigravity_totals", mtd_tokens=1_000_000, burn_5h=160, burn_7d=320,
                        burn_proxy_as_of_utc="2026-12-02 11:00:00+00")
        metas = ["2026-12-02T12:00:00Z", ANTI_TS, 75.0, "2026-12-02T12:00:00Z", ANTI_TS]
        report = readout([step(usd_est=7), anti(model_key="gemini-4-argon"),
                          anti(model_key="gemini-4-argon", date_key=20261130), totals], metas)
        views = report["antigravity_views"]
        listed, plan = views["list_equivalent"], views["plan_amortized"]
        self.assertAlmostEqual(listed["today"]["usd_est"], (400 + 6 + 400) / 1e6)
        self.assertAlmostEqual(listed["prev_7d_daily_avg"]["usd_est"], (200 + 3 + 200) / 1e6 / 7)
        self.assertEqual(listed["today"]["by_method"]["proxy:gemini-4-argon"]["tokens"], 160)
        self.assertEqual(plan["monthly_plan_usd"], 250.0)
        self.assertEqual(plan["plan_name"], "Google AI Ultra")
        self.assertEqual(plan["method"], "plan-amortized")
        self.assertEqual(plan["basis"], "owner-stated, approx")
        self.assertAlmostEqual(plan["daily_prorated_usd"], 250 / 31)
        self.assertAlmostEqual(plan["today_prorated_usd"], 125 / 31)
        self.assertAlmostEqual(plan["usd_per_1m_tokens_mtd"], 375 / 31)
        headline = views["digest_headline_view"]
        self.assertAlmostEqual(headline["today_cash_burn"]["usd_est"], 7 + 125 / 31)
        self.assertAlmostEqual(headline["today_combined_list_equivalent"]["usd_est"], 7 + 806 / 1e6)
        self.assertEqual(report["antigravity_quota"]["burn_proxy_5h_tokens"], 160)
        self.assertEqual(report["antigravity_quota"]["burn_proxy_7d_tokens"], 320)
        self.assertEqual(report["antigravity_quota"]["burn_proxy_as_of_utc"], ANTI_TS)

    def test_eod_projection_uses_target_day_duckdb_timestamp_and_matching_cohorts(self):
        report = readout([step(usd_est=100), step(date_key=20261201, usd_est=700),
                          anti(usd_est=200), anti(date_key=20261201, usd_est=1400)])
        projection = report["eod_projection"]
        fraction = (14 * 3600 + 33 * 60 + 0.63) / 86400
        self.assertAlmostEqual(projection["elapsed_day_fraction"], fraction)
        self.assertAlmostEqual(projection["fact_step_projected_eod_usd_est"], 100 / fraction)
        self.assertAlmostEqual(projection["combined_list_projected_eod_usd_est"], 300 / fraction)
        self.assertAlmostEqual(projection["projected_eod_tokens"], 320 / fraction)
        self.assertAlmostEqual(projection["fact_step_projected_vs_7d_ratio"], 1 / fraction)
        self.assertAlmostEqual(projection["combined_projected_vs_7d_ratio"], 1 / fraction)
        self.assertIn("At 14:33Z (60.6% of day)", projection["note"])
        self.assertAlmostEqual(report["freshness"]["fact_step_lag_minutes"], (27 * 60 - 0.63) / 60)

    def test_eod_projection_separates_exact_proxy_and_kiro_spend(self):
        noon = "2026-12-02T12:00:00Z"
        meta = [noon, ANTI_TS, 100.0, noon, ANTI_TS]
        rows = [step(usd_est=100), step(date_key=20261125, usd_est=700),
                anti(usd_est=150), anti(date_key=20261201, usd_est=1050)]
        proxy = {"model_key": "onsager/codex/gpt-6.2-sol", "output_tokens": 0,
                 "cache_read_tokens": 0, "cache_write_5m_tokens": 0, "cache_write_tokens": 0}
        rows.extend([step(input_tokens=1_000_000, total_tokens=1_000_000, **proxy),
                     step(date_key=20261201, input_tokens=140_000_000, total_tokens=140_000_000, **proxy)])
        kiro = {**proxy, "harness_key": "claude", "model_key": "claude-opus-5-5", "cache_unknown": True}
        report = readout(rows + [
            step(input_tokens=1_000_000, total_tokens=1_000_000, **kiro),
            step(date_key=20261201, input_tokens=700_000_000, total_tokens=700_000_000, **kiro),
        ], meta)
        projection = report["eod_projection"]
        self.assertEqual(projection["baseline_basis"], "fact_step_exact_non_kiro")
        self.assertEqual(projection["fact_step_projected_eod_usd_est"], 200)
        self.assertEqual(projection["fact_step_exact_prev_7d_daily_usd"], 100)
        self.assertEqual(projection["fact_step_projected_vs_7d_ratio"], 2)
        self.assertEqual(projection["fact_step_non_kiro_projected_eod_usd_est"], 204)
        self.assertEqual(projection["fact_step_non_kiro_prev_7d_daily_usd"], 140)
        self.assertAlmostEqual(projection["fact_step_non_kiro_vs_7d_ratio"], 204 / 140)
        self.assertEqual(projection["combined_list_projected_eod_usd_est"], 504)
        self.assertAlmostEqual(projection["combined_projected_vs_7d_ratio"], 504 / 290)
        self.assertEqual(projection["combined_projected_vs_7d_ratio"],
                         readout(rows, meta)["eod_projection"]["combined_projected_vs_7d_ratio"])

        kiro_range = projection["kiro_range"]
        self.assertEqual(kiro_range["today_tokens"], 1_000_000)
        self.assertEqual(kiro_range["today_usd_range"], [0.20, 4.00])
        self.assertAlmostEqual(kiro_range["today_usd_midpoint"], 2.10)
        self.assertEqual(kiro_range["prev_7d_daily_tokens"], 100_000_000)
        self.assertEqual(kiro_range["prev_7d_daily_usd_range"], [20, 400])
        self.assertEqual(kiro_range["prev_7d_daily_usd_midpoint"], 210)
        self.assertTrue(kiro_range["excluded_from_ratio"])

        output = io.StringIO()
        with redirect_stdout(output):
            digest.render_markdown(report)
        lines = output.getvalue().splitlines()
        headline = lines.index(projection["note"])
        self.assertIn("$200.00 vs $100.00/day 7d baseline (2.00×)", lines[headline])
        self.assertEqual(lines[headline + 1],
                         "Kiro cache_unknown (excluded from ratio): today $0.20–$4.00 ($2.10 midpoint) "
                         "· prev 7d $20.00–$400.00/day ($210.00/day midpoint).")
        self.assertEqual(lines[headline + 2],
                         "Kiro cache_unknown by day: 2026-12-01 $140.00–$2,800.00 ($1,470.00 mid), "
                         "2026-12-02 $0.20–$4.00 ($2.10 mid)")
        empty = io.StringIO()
        with redirect_stdout(empty):
            digest.render_markdown(readout(rows, meta))
        self.assertNotIn("Kiro cache_unknown by day:", empty.getvalue())

    def test_eod_projection_guards_midnight_empty_and_out_of_day(self):
        report = readout([], [FACT_TS, None, 0.0, FACT_TS, None])
        self.assertEqual(report["by_lane"], [])
        self.assertEqual(report["by_harness_model"], [])
        self.assertEqual(report["top_drivers_today"], [])
        self.assertEqual(report["pricing_coverage"]["total_tokens"], 0)
        self.assertEqual(report["freshness"]["fact_step_max_ts_utc"], FACT_TS)
        self.assertIsNone(report["eod_projection"]["elapsed_day_fraction"])
        for ts in ("2026-12-02T00:09:59.999Z", "2026-12-01T23:59:59Z", None):
            with self.subTest(ts=ts):
                report = readout([step(usd_est=1)], [FACT_TS, None, 0.0, ts, None])
                self.assertIsNone(report["eod_projection"]["elapsed_day_fraction"])
                self.assertIsNone(report["eod_projection"]["fact_step_projected_eod_usd_est"])
        self.assertAlmostEqual(digest.elapsed_fraction("2026-12-02T00:10:00Z", TODAY), 600 / 86400)

    def test_eod_projection_uses_antigravity_timestamp_without_steps(self):
        report = readout([anti()], [FACT_TS, "2026-12-03T10:00:00Z", 0.0, None, "2026-12-02T12:00:00Z"])
        self.assertEqual(report["eod_projection"]["elapsed_day_fraction"], 0.5)

    def test_antigravity_sql_subtracts_cache_writes_and_separates_catalog_estimates(self):
        # Adapt production CTEs to SQLite's date and grouping syntax.
        anti_sql = digest.SQL.split("), anti_turns AS (", 1)[1].split("), report_bounds", 1)[0]
        sql = ("WITH anti_turns AS (" + anti_sql + ") SELECT * FROM anti_groups")
        sql = sql.replace("strftime(t.started_at, '%Y%m%d')", "strftime('%Y%m%d', t.started_at)")
        sql = sql.replace("AS TIMESTAMPTZ", "AS TEXT").replace(
            "GROUP BY ALL", "GROUP BY date_key, host, hostname, repo_key, workspace_root, model_key, "
            "has_executed_model, is_priced")
        with closing(sqlite3.connect(":memory:")) as db:
            db.create_function("greatest", -1, max)
            db.executescript("""
                CREATE TABLE dim_session (session_uid, repo_key, harness_key, machine_key);
                CREATE TABLE dim_machine (machine_key, display_name);
                CREATE TABLE origin_hosts (machine_key, unique_hostname);
                CREATE TABLE anti_thread_lookup (session_uid, run_id, repo_key, workspace_root);
                CREATE TABLE v_turn_cost (
                    session_uid, started_at, run_id, executed_model, selected_model,
                    input_tokens, output_tokens, cached_input_tokens, cache_creation_tokens,
                    usd_est, reasoning_tokens
                );
                INSERT INTO dim_machine VALUES ('origin-a', 'warehouse-host');
                INSERT INTO origin_hosts VALUES ('origin-a', 'canonical-host');
                INSERT INTO dim_session VALUES
                    ('private-session', 'unknown', 'antigravity', 'origin-a'),
                    ('remote-session', 'unknown', 'antigravity', 'origin-b');
                INSERT INTO v_turn_cost VALUES
                    ('private-session', '2026-12-02T08:00:00Z', 'private-run', 'executed', 'selected',
                     100, 20, 30, 10, 1.0, 8),
                    ('private-session', '2026-12-02T09:00:00Z', 'private-run-2', NULL, 'executed',
                     5, NULL, NULL, NULL, 0.2, NULL),
                    ('private-session', '2026-12-02T10:00:00Z', 'private-run-3', NULL, 'executed',
                     7, NULL, NULL, NULL, NULL, NULL),
                    ('private-session', '2026-12-02T11:00:00Z', 'private-run-4', NULL, NULL,
                     NULL, NULL, 2, 3, NULL, NULL),
                    ('remote-session', '2026-12-02T11:00:00Z', 'remote-run', NULL, NULL,
                     NULL, NULL, 4, 2, NULL, NULL),
                    ('private-session', '2026-12-02T11:30:00Z', NULL, 'excluded', NULL,
                     100, 30, NULL, NULL, NULL, NULL);
            """)
            rows = db.execute(sql, ("2026-12-02T00:00:00Z", "2026-12-03T00:00:00Z")).fetchall()
        self.assertCountEqual(rows, [
            (20261202, "warehouse-host", "canonical-host", "unknown", None, "executed", 1, 1, 1, 60, 20, 30, 10, 120, 1.0),
            (20261202, "warehouse-host", "canonical-host", "unknown", None, "executed", 0, 1, 1, 5, 0, 0, 0, 5, 0.2),
            (20261202, "warehouse-host", "canonical-host", "unknown", None, "executed", 0, 0, 1, 7, 0, 0, 0, 7, None),
            (20261202, "warehouse-host", "canonical-host", "unknown", None, "unknown", 0, 0, 1, 0, 0, 2, 3, 5, None),
            (20261202, "origin-b", None, "unknown", None, "unknown", 0, 0, 1, 0, 0, 4, 2, 6, None),
        ])

    def test_meta_sql_weights_todays_exclusive_steps_and_preserves_global_timestamps(self):
        with closing(sqlite3.connect(":memory:")) as db:
            db.create_function("greatest", -1, max)
            db.executescript("""
                CREATE TABLE fact_step (
                    session_uid, repo_key, date_key, usage_owner, ts, input_tokens, output_tokens,
                    cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens
                );
                CREATE TABLE fact_turn (session_uid, started_at, run_id);
                CREATE TABLE dim_session (session_uid, harness_key);
                INSERT INTO dim_session VALUES ('s', 'codex'), ('a', 'antigravity');
                INSERT INTO fact_step VALUES
                    ('s', 'known', 20261202, 'exclusive', '2026-12-02T10:00:00Z', 10, 5, 10, 3, 2),
                    ('s', 'unknown', 20261202, 'exclusive', NULL, 4, 2, 2, 1, 1),
                    ('s', 'unknown', 20261202, 'copied', NULL, 30, 0, 0, 0, 0),
                    ('s', 'unknown', 20261203, 'exclusive', '2026-12-03T10:00:00Z', 30, 0, 0, 0, 0);
                INSERT INTO fact_turn VALUES ('a', '2026-12-03T10:00:00Z', 'r'),
                    ('a', '2026-12-02T11:00:00Z', 'r');
            """)
            sql = digest.META_SQL.replace("AS TIMESTAMPTZ", "AS TEXT")
            row = db.execute(sql, (20261202, "2026-12-03T00:00:00Z")).fetchone()
        self.assertEqual(row, ("2026-12-03T10:00:00Z", "2026-12-03T10:00:00Z", 75.0,
                               "2026-12-02T10:00:00Z", "2026-12-02T11:00:00Z"))

    def test_quota_logs_track_rolling_and_weekly_hits_and_bound_scan(self):
        self.assertEqual(readout([])["antigravity_quota"]["ag_cap_kind"], "none")
        with TemporaryDirectory() as logs, patch.dict("os.environ", {"TZ": "UTC"}):
            time.tzset()
            self.addCleanup(time.tzset)
            directory = Path(logs)
            glob = str(directory / "acp-server-*.log")
            prior_weekly = quota_line("1130 05:06:20", "96h14m8s")
            rolling = quota_line("1202 11:00:00", "4h30m")
            today_log = directory / "acp-server-20261202_today.log"
            today_log.write_text(rolling + rolling + quota_line("1201 23:59:59", "25m"))
            prior_log = directory / "acp-server-20261130_account-private-hash.log"
            prior_log.write_text(prior_weekly + quota_line("1202 12:00:00", "4h30m"))
            (directory / "acp-server-20261124_expired.log").write_text(quota_line("1124 10:00:00", "200h"))
            with (directory / "acp-server-20261202_large.log").open("wb") as large:
                large.write(quota_line("1202 14:00:00", "24h").encode())
                large.truncate(digest.MAX_LOG_BYTES + 1)
            quota = readout([], log_glob=glob)["antigravity_quota"]
            self.assertEqual(quota["ag_limit_hits_24h"], 2)
            self.assertEqual(quota["ag_last_limit_hit_utc"], "2026-12-02T12:00:00Z")
            self.assertEqual(quota["ag_reported_reset_at_utc"], "2026-12-02T16:30:00Z")
            self.assertEqual(quota["ag_cap_kind"], "5h_rolling")
            self.assertEqual(quota["next_known_weekly_reset_utc"], "2026-12-04T05:20:28Z")
            for prior_duration, today_duration in (("4h30m", "96h14m8s"), ("96h14m8s", "4h30m")):
                with self.subTest(prior_duration=prior_duration, today_duration=today_duration):
                    prior_log.write_text(prior_weekly + quota_line("1202 12:00:00", prior_duration))
                    today_log.write_text(quota_line("1202 12:00:00", today_duration))
                    quota = readout([], log_glob=glob)["antigravity_quota"]
                    self.assertEqual(quota["ag_limit_hits_24h"], 2)
                    self.assertEqual(quota["ag_last_limit_hit_utc"], "2026-12-02T12:00:00Z")
                    self.assertEqual(quota["ag_cap_kind"], "weekly")
                    self.assertEqual(quota["ag_reported_reset_at_utc"], "2026-12-06T12:14:08Z")

    def test_output_privacy_plan_overrides_and_cache_flag(self):
        with TemporaryDirectory(prefix="private-account-") as logs:
            log = Path(logs) / "acp-server-20261202_account-private-hash.log"
            log.write_text(quota_line("1202 11:00:00", "4h"))
            glob = str(log.parent / "acp-server-*.log")
            for output_format, flags, monthly in (
                ("json", [], 199.0), ("json", ["--antigravity-plan-usd", "300"], 300.0),
                ("markdown", [], 199.0),
            ):
                with self.subTest(output_format=output_format, flags=flags):
                    output = io.StringIO()
                    rows = [anti(repo_key="private-local-repo-id", model_key="/home/private-model", usd_est=0),
                            anti(date_key=20261201, input_tokens=700, output_tokens=0,
                                 cache_read_tokens=0, cache_write_tokens=0, total_tokens=700)]
                    argv = ["digest", "--date", str(TODAY), "--cache", "/home/private-cache",
                            "--agy-usage-cache", str(Path(logs) / "missing-agy-cache.json"),
                            "--format", output_format, "--ag-log-glob", glob, "--no-agy-poll",
                            "--no-analytics-manifest", "--no-magpie", *flags]
                    metered = sql_step("private-step", cache_write_1h_tokens=0, usd_est=5.0)
                    aggregate_step = record("step", date_key=20261202, repo_key="unknown", harness_key="codex",
                                             model_key="gpt-6.2-sol", cache_unknown=False, context_threshold=0,
                                             input_tokens=100, output_tokens=20, cache_read_tokens=30,
                                             cache_write_5m_tokens=10, cache_write_1h_tokens=0,
                                             cache_write_tokens=10, total_tokens=160, usd_est=5.0)
                    responses = [aggregate_response("4159", rows + [aggregate_step]),
                                 {"snapshot": "4159", "rows": [metered]}]
                    with (patch("sys.argv", argv), patch.dict("os.environ", {"SEMON_ANTIGRAVITY_PLAN_USD": "199"}),
                          patch.object(digest, "query", side_effect=responses) as query, redirect_stdout(output)):
                        digest.main()
                    self.assertEqual([call.args[1] for call in query.call_args_list],
                                     [digest.SQL, digest.TODAY_STEPS_SQL])
                    period_params = query.call_args_list[0].args[2]
                    self.assertEqual(period_params[3:5], (20261125, 20261202))
                    self.assertEqual(period_params[-2:], ("2026-12-01T00:00:00Z", 20261201))
                    for call in query.call_args_list:
                        self.assertEqual(call.kwargs, {"cache": "/home/private-cache"})
                    rendered = output.getvalue()
                    for private in ("session_uid", "run_id", "thread_id", "repo_key", "body",
                                    "/home/", "private-local-repo-id", logs, "account-private-hash"):
                        self.assertNotIn(private, rendered)
                    self.assertIn("4159", rendered)
                    if output_format == "markdown":
                        self.assertIn("(list-equivalent)", rendered)
                        self.assertIn("Previous 7-day daily average: 100 tokens", rendered)
                        self.assertIn("Gemini API list-equivalent | Google AI Ultra plan-amortized", rendered)
                        self.assertIn(f"${monthly:,.2f}/mo", rendered)
                    else:
                        parsed = json.loads(rendered)
                        self.assertEqual(parsed["pricing_coverage"]["total_tokens"], 320)
                        self.assertEqual(parsed["antigravity_views"]["plan_amortized"]["monthly_plan_usd"], monthly)

    def test_query_requests_maximum_warehouse_timeout(self):
        response = {"rows": [], "snapshot": "1"}
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess(
                [], 0, stdout=json.dumps(response))) as run:
            self.assertEqual(digest.query("semon", digest.META_SQL, (20261202,), cache="/local/cache"), response)
        run.assert_called_once_with(
            ["semon", "query", "sql", digest.META_SQL, "--timeout-ms", "10000", "--limit", "10000",
             "--params", "[20261202]", "--cache", "/local/cache"],
            capture_output=True, text=True, timeout=12,
        )

    def test_query_surfaces_structured_error_without_detail(self):
        response = {"error": {"code": "resource_limit", "message": "Query resource limit reached",
                              "detail": "private detail"}}
        result = subprocess.CompletedProcess([], 1, stdout=json.dumps(response), stderr="semon: query sql failed\n")
        with patch.object(subprocess, "run", return_value=result), self.assertRaises(ValueError) as failure:
            digest.query("semon", digest.META_SQL, (20261202,))
        self.assertEqual(str(failure.exception), "semon: query sql failed (resource_limit: Query resource limit reached)")

    def test_query_falls_back_to_stderr_without_a_bounded_structured_error(self):
        response = {"error": {"code": "resource_limit", "message": "Query resource limit reached"}}
        for stdout in ("", "{", "[]", '{"error": "failed"}', json.dumps(response) + " " * 4096):
            with self.subTest(stdout_length=len(stdout)), patch.object(
                subprocess, "run", return_value=subprocess.CompletedProcess(
                    [], 1, stdout=stdout, stderr="\nASI query failed to open the cache\n")
            ), self.assertRaisesRegex(ValueError, "^ASI query failed to open the cache$"):
                digest.query("semon", digest.META_SQL, (20261202,))

    def test_main_keeps_query_error_diagnostics_private(self):
        response = {"error": {"code": "resource_limit", "message": "Query resource limit reached",
                              "detail": "private detail"}}
        result = subprocess.CompletedProcess([], 1, stdout=json.dumps(response), stderr="private stderr")
        stderr = io.StringIO()
        with (patch("sys.argv", ["digest", "--cache", "/missing"]), patch.object(digest, "read_peer_lanes"),
              patch.object(digest, "workspace_origins", return_value={}),
              patch.object(subprocess, "run", return_value=result) as run, redirect_stderr(stderr),
              self.assertRaises(SystemExit) as failure):
            digest.main()
        run.assert_called_once()
        self.assertEqual(failure.exception.code, 1)
        self.assertEqual(stderr.getvalue(), "Semon cost digest unavailable: local analytics read failed\n")

    def test_manifest_path_accepts_cache_index_file(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            cache_file = root / "sessions-index.json"
            manifest = root / "analytics-store" / "analytics" / "manifest.json"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(json.dumps({"generation": 4}))
            self.assertEqual(digest.analytics_manifest_path(cache_file), manifest)
            self.assertEqual(digest.read_analytics_manifest(digest.analytics_manifest_path(cache_file))["generation"], 4)

    def test_manifest_missing_or_corrupt_is_soft(self):
        with TemporaryDirectory() as temp:
            missing = digest.read_analytics_manifest(Path(temp) / "missing.json")
            corrupt_path = Path(temp) / "corrupt.json"
            corrupt_path.write_text("{")
            corrupt = digest.read_analytics_manifest(corrupt_path)
        expected = {"manifest_mtime_utc": None, "generation": None, "warehouse_cursor_phase": None,
                    "origin_cursors": {},
                    "skipped_machines_count": 0, "skipped_machines": [], "skipped_entries": []}
        self.assertEqual(missing, expected)
        self.assertEqual(corrupt, expected)

    def test_agy_corrupt_cache_fails_soft(self):
        with TemporaryDirectory() as temp:
            cache = Path(temp) / "usage.json"
            for content in ('{"fetched_at_utc": 1700000000, "groups": []}', "{"):
                cache.write_text(content)
                self.assertIsNone(digest.read_agy_cache(cache))

    def test_agy_poll_assembles_default_thermal_gate_command(self):
        now = datetime(2026, 12, 2, 15, tzinfo=timezone.utc)
        with TemporaryDirectory() as temp, patch.object(digest.subprocess, "run", return_value=
                subprocess.CompletedProcess([], 0, json.dumps(agy_fixture()), "")) as run, \
                patch.object(digest, "write_agy_cache"):
            digest.agy_usage(Path(temp) / "cache.json", now=now, agy_bin="agy-bin", thermal_gate_bin="gate-bin")
        self.assertEqual(run.call_args.args[0], ["gate-bin", "ops", "thermal", "gate", "--",
                                                  "agy-bin", "usage", "--json"])

    def test_agy_missing_binaries_fail_soft(self):
        with TemporaryDirectory() as temp, patch.object(digest, "agy_bin_path", return_value=None):
            result = digest.agy_usage(Path(temp) / "cache.json", now=GENERATED)
            self.assertEqual(result["poll_status"], "agy_missing")
        with TemporaryDirectory() as temp, patch.object(digest, "agy_bin_path", return_value="agy"), \
                patch.object(digest, "thermal_gate_path", return_value=None):
            result = digest.agy_usage(Path(temp) / "cache.json", now=GENERATED)
            self.assertEqual(result["poll_status"], "thermal_gate_missing")

    def test_antigravity_activity_cause_and_t3_latest_run_fallback(self):
        stale_data = {**SOURCE_FRESH, "antigravity_latest_turn_utc": "2026-12-02T10:00:00Z",
                      "antigravity_latest_transcript_step_utc": None,
                      "antigravity_transcript_step_count": 5,
                      "t3_materialized_at_utc": None, "t3_latest_run_at_utc": "2026-12-02T14:30:00Z"}
        freshness = readout([], source_data=stale_data)["freshness"]
        self.assertIn("behind recent T3 activity", freshness["sources"]["antigravity"]["cause"])
        stale_t3 = readout([], source_data={**stale_data,
            "t3_latest_run_at_utc": "2026-12-02T10:00:00Z"})["freshness"]["sources"]["t3"]
        self.assertIn("latest_run_at is >2h old", stale_t3["cause"])
        custom = readout([], source_data={**stale_data, "kiro_last_ingest_utc": "2026-12-02T10:00:00Z"},
                         threshold=90)["freshness"]
        self.assertIn(">90m", custom["sources"]["kiro"]["cause"])


if __name__ == "__main__":
    unittest.main()
