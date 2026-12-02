from contextlib import redirect_stdout
from datetime import date, datetime, timezone
import io
import json
import sqlite3
import subprocess
import unittest
from unittest.mock import patch

from scripts.pricing import digest_cost_readout as digest


TODAY = date(2026, 12, 2)
GENERATED = datetime(2026, 12, 2, 12, tzinfo=timezone.utc)
META = ["2026-12-02T10:00:00Z", "2026-12-02T11:00:00Z", 75.0]
SEMON_REPO = "github.com/onsager-ai/semon"


def record(kind, **values):
    return [kind, json.dumps(values)]


def step(**values):
    return record("step", **{
        "date_key": 20261202, "repo_key": SEMON_REPO, "harness_key": "codex",
        "model_key": "gpt-6.2-sol", "cache_unknown": False, "is_priced": True,
        "haiku_long_context": False, "input_tokens": 10, "output_tokens": 2,
        "cache_read_tokens": 3, "cache_write_tokens": 1, "total_tokens": 16,
        "usd_est": 0.25, **values,
    })


def anti(**values):
    return record("antigravity", **{
        "date_key": 20261202, "repo_key": SEMON_REPO, "model_key": "gemini-pro",
        "input_tokens": 7, "output_tokens": 4, "cache_read_tokens": 9,
        "cache_write_tokens": 2, "total_tokens": 22, **values,
    })


class DigestCostReadoutTests(unittest.TestCase):
    def test_sections_and_same_cohort_daily_average(self):
        rows = [
            step(),
            step(repo_key="unknown", harness_key="claude", model_key="group/auto-claude",
                 cache_unknown=True, input_tokens=4, output_tokens=2, cache_read_tokens=0,
                 cache_write_tokens=0, total_tokens=6, usd_est=None, is_priced=False),
            step(date_key=20261125, repo_key="github.com/tikazyq/infra", harness_key="claude",
                 model_key="onsager/model", input_tokens=70, output_tokens=0,
                 cache_read_tokens=0, cache_write_tokens=0, total_tokens=70,
                 usd_est=None, is_priced=False),
            anti(), anti(date_key=20261201),
        ]
        report = digest.cost_readout(rows, META, TODAY, snapshot="4159", generated=GENERATED)
        self.assertEqual(report["schema"], "semon-digest-cost/v1")
        lanes = {r["lane"]: r for r in report["by_lane"]}
        anti_row = next(r for r in report["by_harness_model"] if r["harness"] == "antigravity")
        self.assertEqual((anti_row["input_tokens"], anti_row["cache_read_tokens"], anti_row["usd_est"]),
                         (7, 9, None))
        coverage = report["pricing_coverage"]
        self.assertEqual(coverage["unpriced_by_cause"]["cache_unknown"], 6)
        self.assertEqual(coverage["unpriced_by_cause"]["antigravity_unpriced"], 22)
        self.assertEqual(coverage["prev_7d_priced_pct"], 0.0)
        self.assertEqual(lanes["infra"]["prev_7d_daily_avg"]["tokens"], 10.0)
        self.assertEqual(lanes["semon"]["prev_7d_daily_avg"]["tokens"], 22 / 7)
        self.assertEqual(lanes["semon"]["total_tokens"], 38)
        self.assertEqual(coverage["total_tokens"], sum(r["total_tokens"] for r in lanes.values()))
        self.assertEqual(report["freshness"]["fact_step_lag_minutes"], 120.0)
        self.assertEqual(report["freshness"]["dim_repo_known_pct"], 75.0)
        self.assertEqual(len(report["top_drivers_today"]), 3)

    def test_top_driver_preserves_priced_and_unpriced_haiku_tokens(self):
        haiku = {"harness_key": "claude", "model_key": "claude-haiku-5-5"}
        rows = [
            step(**haiku),
            step(**haiku, is_priced=False, usd_est=None, haiku_long_context=True,
                 input_tokens=100_001, total_tokens=100_007),
            step(**haiku, is_priced=False, usd_est=None, cache_unknown=True),
        ]
        report = digest.cost_readout(rows, META, TODAY, snapshot="4159", generated=GENERATED)
        driver, = report["top_drivers_today"]
        self.assertEqual(driver["cause"], "partially_priced")
        self.assertEqual(driver["usd_est"], 0.25)
        self.assertEqual(driver["priced_tokens"], 16)
        self.assertEqual(driver["tokens"], 100_039)
        self.assertEqual(driver["unpriced_by_cause"], {"haiku_long_context": 100_007, "cache_unknown": 16})
        causes = report["pricing_coverage"]["unpriced_by_cause"]
        self.assertEqual(causes["haiku_long_context"], 100_007)
        self.assertEqual(causes["missing_rate"], 0)

    def test_unpriced_cause_classification(self):
        for model, harness, expected in [
            ("onsager/auto/x", "codex", "alias"),
            ("onsager/x", "codex", "unmatched_gateway_id"),
            ("gpt-x", "claude", "unmatched_gateway_id"),
            ("other", "codex", "missing_rate"),
        ]:
            with self.subTest(model=model):
                self.assertEqual(digest.cause({"kind": "step", "model_key": model, "harness_key": harness}),
                                 expected)

    def test_zero_rows_and_null_metadata(self):
        report = digest.cost_readout([], [None, None, 0.0], TODAY, snapshot="4159", generated=GENERATED)
        self.assertEqual(report["by_lane"], [])
        self.assertEqual(report["by_harness_model"], [])
        self.assertEqual(report["top_drivers_today"], [])
        self.assertEqual(report["pricing_coverage"]["total_tokens"], 0)
        self.assertIsNone(report["freshness"]["fact_step_lag_minutes"])
        self.assertEqual(report["freshness"]["snapshot"], "4159")

    def test_antigravity_sql_subtracts_cache_writes_and_handles_nulls(self):
        # Exercise the production CTEs with SQLite's date and grouping syntax.
        anti_sql = digest.SQL.split("), anti_turns AS (", 1)[1].split("SELECT 'step'", 1)[0]
        sql = ("WITH anti_turns AS (" + anti_sql + "SELECT * FROM anti_groups")
        sql = sql.replace("strftime(t.started_at, '%Y%m%d')", "strftime('%Y%m%d', t.started_at)")
        sql = sql.replace("AS TIMESTAMPTZ", "AS TEXT").replace(
            "GROUP BY ALL", "GROUP BY date_key, repo_key, model_key")
        with sqlite3.connect(":memory:") as db:
            db.create_function("greatest", -1, max)
            db.executescript("""
                CREATE TABLE dim_session (session_uid, repo_key, harness_key);
                CREATE TABLE fact_turn (
                    session_uid, started_at, run_id, executed_model, selected_model,
                    input_tokens, output_tokens, cached_input_tokens, cache_creation_tokens
                );
                INSERT INTO dim_session VALUES ('private-session', 'unknown', 'antigravity');
                INSERT INTO fact_turn VALUES
                    ('private-session', '2026-12-02T08:00:00Z', 'private-run', 'executed', 'selected',
                     100, 20, 30, 10),
                    ('private-session', '2026-12-02T09:00:00Z', 'private-run-2', NULL, 'executed',
                     5, NULL, NULL, NULL),
                    ('private-session', '2026-12-02T10:00:00Z', 'private-run-3', NULL, NULL,
                     NULL, NULL, NULL, NULL),
                    ('private-session', '2026-12-02T11:00:00Z', 'private-run-4', NULL, NULL,
                     NULL, NULL, 2, 3);
            """)
            rows = db.execute(sql, ("2026-12-02T00:00:00Z", "2026-12-03T00:00:00Z")).fetchall()
        self.assertCountEqual(rows, [
            (20261202, "unknown", "executed", 65, 20, 30, 10, 125),
            (20261202, "unknown", "unknown", 0, 0, 2, 3, 5),
        ])

    def test_meta_sql_weights_todays_exclusive_steps_by_tokens(self):
        with sqlite3.connect(":memory:") as db:
            db.create_function("greatest", -1, max)
            db.executescript("""
                CREATE TABLE fact_step (
                    repo_key, date_key, usage_owner, ts, input_tokens, output_tokens,
                    cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens
                );
                CREATE TABLE fact_turn (session_uid, started_at, run_id);
                CREATE TABLE dim_session (session_uid, harness_key);
                INSERT INTO fact_step VALUES
                    ('known', 20261202, 'exclusive', '2026-12-02 10:00:00+00', 10, 5, 10, 3, 2),
                    ('unknown', 20261202, 'exclusive', NULL, 4, 2, 2, 1, 1),
                    ('unknown', 20261202, 'copied', NULL, 30, 0, 0, 0, 0),
                    ('unknown', 20261201, 'exclusive', NULL, 30, 0, 0, 0, 0);
            """)
            row = db.execute(digest.META_SQL, (20261202,)).fetchone()
        self.assertEqual(row, ("2026-12-02 10:00:00+00", None, 75.0))

    def test_output_privacy_and_cache_flag(self):
        for output_format in ("json", "markdown"):
            with self.subTest(output_format=output_format):
                output = io.StringIO()
                rows = [step(repo_key="/home/private-repo"), anti(repo_key="private-local-repo-id"),
                        anti(date_key=20261201, repo_key="private-local-repo-id", input_tokens=700,
                             output_tokens=0, cache_read_tokens=0, cache_write_tokens=0, total_tokens=700)]
                argv = ["digest", "--date", str(TODAY), "--cache", "/home/private-cache",
                        "--format", output_format]
                responses = [{"snapshot": "4159", "rows": rows}, {"snapshot": "4160", "rows": [META]}]
                with patch("sys.argv", argv), patch.object(digest, "query", side_effect=responses) as query:
                    with redirect_stdout(output):
                        digest.main()
                self.assertEqual([call.args[1] for call in query.call_args_list], [digest.SQL, digest.META_SQL])
                for call in query.call_args_list:
                    self.assertEqual(call.kwargs, {"cache": "/home/private-cache"})
                rendered = output.getvalue()
                for private in ("session_uid", "run_id", "thread_id", "machine_key", "repo_key", "body",
                                "/home/", "private-local-repo-id", "4160"):
                    self.assertNotIn(private, rendered)
                self.assertIn("4159", rendered)
                if output_format == "markdown":
                    self.assertIn("Previous 7-day daily average: 100 tokens", rendered)
                else:
                    self.assertEqual(json.loads(rendered)["pricing_coverage"]["total_tokens"], 38)

    def test_query_surfaces_stderr_without_decoding_failed_stdout(self):
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess(
                [], 1, stdout="", stderr="\nASI query failed to open the cache\n")) as run:
            with self.assertRaisesRegex(ValueError, "^ASI query failed to open the cache$"):
                digest.query("semon", digest.META_SQL, (20261202,), cache="/local/cache")
        self.assertEqual(run.call_args.args[0][-2:], ["--cache", "/local/cache"])


if __name__ == "__main__":
    unittest.main()
