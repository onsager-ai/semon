import json
from datetime import date, datetime, timezone
import unittest

import digest_cost_readout as digest


def record(kind, **values):
    return [kind, json.dumps(values)]


class DigestCostReadoutTests(unittest.TestCase):
    def test_sections_antigravity_split_causes_and_weekly_average(self):
        today = date(2026, 12, 2)
        rows = [
            record("step", date_key=20261202, repo_key="github.com/onsager-ai/semon",
                   harness_key="codex", model_key="gpt-6.2-sol", cache_unknown=False,
                   input_tokens=10, output_tokens=2, cache_read_tokens=3, cache_write_tokens=1,
                   total_tokens=16, usd_est=0.25, is_priced=True, sessions=2),
            record("step", date_key=20261202, repo_key="unknown", harness_key="claude",
                   model_key="group/auto-claude", cache_unknown=True,
                   input_tokens=4, output_tokens=2, cache_read_tokens=0, cache_write_tokens=0,
                   total_tokens=6, usd_est=None, is_priced=False, sessions=1),
            record("step", date_key=20261125, repo_key="github.com/tikazyq/infra",
                   harness_key="claude", model_key="onsager/model", cache_unknown=False,
                   input_tokens=70, output_tokens=0, cache_read_tokens=0, cache_write_tokens=0,
                   total_tokens=70, usd_est=None, is_priced=False, sessions=1),
            record("antigravity", date_key=20261202, model_key="gemini-pro",
                   input_tokens=7, output_tokens=4, cache_read_tokens=9, cache_write_tokens=2,
                   total_tokens=22, max_ts="2026-12-02T11:00:00Z"),
        ]
        meta = [["2026-12-02T11:30:00Z", "2026-12-02T10:00:00Z",
                 "2026-12-02T11:00:00Z", 75.0]]
        report = digest.cost_readout(rows, meta, today,
                                     datetime(2026, 12, 2, 12, 0, tzinfo=timezone.utc))
        self.assertEqual(report["schema"], "semon-digest-cost/v1")
        self.assertIn("semon", {r["lane"] for r in report["by_lane"]})
        anti = next(r for r in report["by_harness_model"] if r["harness"] == "antigravity")
        self.assertEqual((anti["input_tokens"], anti["cache_read_tokens"], anti["usd_est"]), (7, 9, None))
        coverage = report["pricing_coverage"]
        self.assertEqual(coverage["unpriced_by_cause"]["cache_unknown"], 6)
        self.assertEqual(coverage["unpriced_by_cause"]["antigravity_unpriced"], 22)
        self.assertEqual(coverage["unpriced_by_cause"]["unmatched_gateway_id"], 0)
        self.assertEqual(coverage["prev_7d_priced_pct"], 0.0)
        lane_row = next(r for r in report["by_lane"] if r["lane"] == "infra")
        self.assertEqual(lane_row["prev_7d_daily_avg"]["tokens"], 10.0)
        self.assertEqual(report["freshness"]["fact_step_lag_minutes"], 120.0)
        self.assertEqual(len(report["top_drivers_today"]), 2)

    def test_unpriced_cause_classification(self):
        self.assertEqual(digest.cause({"cache_unknown": True, "model_key": "gpt", "harness_key": "claude"}),
                         "cache_unknown")
        self.assertEqual(digest.cause({"model_key": "onsager/auto/x", "harness_key": "codex"}), "alias")
        self.assertEqual(digest.cause({"model_key": "onsager/x", "harness_key": "codex"}),
                         "unmatched_gateway_id")
        self.assertEqual(digest.cause({"model_key": "gpt-x", "harness_key": "claude"}),
                         "unmatched_gateway_id")
        self.assertEqual(digest.cause({"model_key": "other", "harness_key": "codex"}), "missing_rate")

    def test_zero_rows_and_stale_metadata(self):
        report = digest.cost_readout([], [["2026-11-30T00:00:00Z", None, None, 0.0]],
                                     date(2026, 12, 2), datetime(2026, 12, 2, tzinfo=timezone.utc))
        self.assertEqual(report["by_lane"], [])
        self.assertEqual(report["by_harness_model"], [])
        self.assertEqual(report["top_drivers_today"], [])
        self.assertEqual(report["pricing_coverage"]["total_tokens"], 0)
        self.assertEqual(report["freshness"]["fact_step_lag_minutes"], None)
        self.assertEqual(report["freshness"]["snapshot"], "2026-11-30T00:00:00Z")


if __name__ == "__main__":
    unittest.main()
