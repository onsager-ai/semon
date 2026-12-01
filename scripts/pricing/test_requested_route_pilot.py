from contextlib import redirect_stdout
import hashlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import requested_route_pilot as pilot


def rate(kind, amount, *, start=100, end=None, learned=None, threshold=None, fast=False,
         source="models_dev"):
    return {
        "selector": {"kind": kind, "threshold": threshold, "fast": fast},
        "intervals": [{
            "amount": amount, "source": source, "valid_from": start, "valid_to": end,
            "learned_at": start if learned is None else learned,
        }],
    }


def step(label, harness_key="claude", **overrides):
    data = {
        "harness_key": harness_key, "model_key": label, "execution_ms": 100,
        "input_tokens": 100, "cache_read_tokens": 50, "output_tokens": 30,
        "cache_write_5m_tokens": 0, "cache_write_1h_tokens": 0, "web_search_requests": 0,
        "split_unknown": False, "speed": None, "service_tier": None,
        "usd_est": None, "price_version": "1" * 64, **overrides,
    }
    data["tokens"] = sum(data[counter] for counter in pilot.TOKEN_COUNTERS.values())
    data["prompt_size_tokens"] = data["tokens"] - data["output_tokens"]
    return data


CODEX = "onsager/codex/gpt-6.2-sol"
OPUS = "claude-opus-5-5"
AUTO = "group/auto-" + OPUS
STANDARD = [rate("input", 2), rate("cache_read", 0.1), rate("output", 10)]
HISTORY = {"openai": {"gpt-6.2-sol": STANDARD}, "anthropic": {OPUS: STANDARD}}


def write_rate_history(path, history=HISTORY):
    # Preserve this exponent spelling to exercise the writer's serialized bytes.
    providers = '{"anthropic":{"example":{"price":{"input":1e-7},"provenance":{}}}}'
    published_providers = providers.replace('"provenance":{}', '"provenance":{},"v2_fetched_at":100')
    serialized = json.dumps(history, separators=(",", ":"))
    fingerprint = hashlib.sha256(f"[6,{providers},{serialized}]".encode()).hexdigest()
    path.write_text(
        f'{{"version":2,"fetched_at":110,"fingerprint":"{fingerprint}",'
        f'"history":{serialized},"providers":{published_providers}}}'
    )
    return fingerprint


class RequestedRoutePilotTests(unittest.TestCase):
    def assert_value(self, measured, history, kind, amount):
        result, usd = pilot.classify_step(measured, history)
        self.assertEqual(result, kind)
        self.assertAlmostEqual(usd, amount)

    def test_one_selector_applies_interval_and_context_to_both_paths(self):
        series = [
            rate("input", 9, start=50, end=100), *STANDARD,
            rate("boundary", 150, threshold=150), rate("input", 4, threshold=150),
            rate("cache_read", 0.2, threshold=150), rate("output", 11, learned=101, threshold=150),
        ]
        history = {"openai": {"gpt-6.2-sol": series}, "anthropic": {OPUS: series}}
        for label, kind in [(CODEX, "scenario"), (OPUS, "verified")]:
            with self.subTest(label=label):
                self.assert_value(step(label, usd_est=0.000505), history, kind, 0.000505)
                self.assert_value(step(label, input_tokens=101, output_tokens=0, usd_est=0.000414),
                                  history, kind, 0.000414)
                self.assertEqual(pilot.classify_step(step(label, input_tokens=101), history),
                                 ("observed_tier_missing_required_rate", None))
                self.assertEqual(pilot.classify_step(step(label, execution_ms=99), history),
                                 ("missing_observed_rate", None))
                self.assertEqual(pilot.classify_step(step(label, service_tier="priority"), history),
                                 ("unsupported_speed_or_service_tier", None))

    def test_speed_evidence_and_boundary_only_fast_rates(self):
        boundary_only = {"anthropic": {OPUS: [*STANDARD, rate("boundary", 100, threshold=100, fast=True)]}}
        self.assertEqual(pilot.classify_step(step(OPUS, speed="fast"), boundary_only),
                         ("observed_tier_missing_required_rate", None))
        self.assertEqual(pilot.classify_step(step(OPUS), boundary_only), ("missing_speed_evidence", None))
        self.assert_value(step(AUTO), boundary_only, "scenario", 0.000505)
        fast_rates = [rate(kind, amount, fast=True) for kind, amount in
                      [("input", 4), ("cache_read", 0.2), ("output", 20)]]
        history = {"anthropic": {OPUS: [*STANDARD, *fast_rates]}}
        self.assert_value(step(OPUS, speed="fast", usd_est=0.00101), history, "verified", 0.00101)
        self.assertEqual(pilot.classify_step(step(AUTO, speed="fast"), history),
                         ("speed_outside_standard_scenario", None))

    def test_auto_route_rate_gap_stays_in_verified_denominator(self):
        history = {"anthropic": {OPUS: [*STANDARD, rate("boundary", 150, threshold=150)]}}
        verified = step(OPUS, usd_est=0.000505)
        auto = step(AUTO, cache_write_5m_tokens=20)
        rows = [[json.dumps(measured)] for measured in (verified, auto)]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            write_rate_history(path, history)
            report = pilot.summarize({"rows": rows, "snapshot": "1"}, path)
        self.assertEqual(report["supported_tokens"], 380)
        self.assertEqual(report["unsupported_tokens"], 0)
        self.assertEqual(report["supported_unpriced_tokens"], 200)
        self.assertEqual(report["unvalued_tokens_by_cause"], {
            "missing_auto_route_scenario_rate": {"tokens": 200, "steps": 1, "supported": True},
        })
        self.assertFalse(report["verified_or_scenario_95_pct_gate_met"])

    def test_native_fast_cache_writes_require_applicable_rates_without_boundary(self):
        for kind, counter in [("cache_write5m", "cache_write_5m_tokens"),
                              ("cache_write1h", "cache_write_1h_tokens")]:
            with self.subTest(kind=kind):
                series = [*STANDARD, rate(kind, 8), rate("input", 4, fast=True)]
                measured = step(OPUS, speed="fast", **{counter: 20})
                history = {"anthropic": {OPUS: series}}
                self.assertEqual(pilot.classify_step(measured, history),
                                 ("missing_fast_cache_write_rate", None))
                series.extend([rate(kind, 0, fast=True), rate("cache_read", 0.2, fast=True),
                               rate("output", 20, fast=True)])
                self.assert_value(dict(measured, usd_est=0.00101), history, "verified", 0.00101)
                series.append(rate("boundary", 150, threshold=150, fast=True))
                self.assertEqual(pilot.classify_step(measured, history),
                                 ("missing_fast_cache_write_rate", None))

    def test_measured_cache_writes_and_exact_rate_sources(self):
        history = {"anthropic": {OPUS: [
            *STANDARD, rate("cache_write5m", 4), rate("cache_write1h", 8, source="models_dev_v2"),
        ]}}
        billed = step(AUTO, cache_write_5m_tokens=20, cache_write_1h_tokens=10)
        self.assert_value(billed, history, "scenario", 0.000665)
        self.assertEqual(pilot.classify_step(dict(billed, split_unknown=True), history),
                         ("unknown_cache_write_ttl", None))
        self.assertEqual(pilot.classify_step(dict(billed, web_search_requests=1), history),
                         ("missing_auto_route_scenario_rate", None))
        history["anthropic"][OPUS][-1]["intervals"][0]["source"] = "bundled"
        self.assertEqual(pilot.classify_step(billed, history), ("invalid_observed_rate", None))

    def test_namespace_and_projection_missing_independent_cache_writes(self):
        self.assert_value(step(CODEX, split_unknown=True), HISTORY, "scenario", 0.000505)
        self.assert_value(step(AUTO), HISTORY, "scenario", 0.000505)
        self.assertEqual(pilot.classify_step(step(CODEX, cache_write_5m_tokens=1), HISTORY),
                         ("incompatible_cache_write_ttl", None))
        for route in (CODEX, AUTO):
            # Zero uncached input and zero projected TTL buckets do not make an
            # independently counted Codex cache write observable.
            projected = step(route, "codex", input_tokens=0)
            self.assertEqual(pilot.classify_step(projected, HISTORY),
                             ("codex_cache_write_counter_unavailable", None))
        self.assertEqual(pilot.classify_step(step("gpt-6.1-terra", "codex", usd_est=0.000505), HISTORY),
                         ("missing_response_model_evidence", None))
        self.assertEqual(pilot.classify_step(step("onsager/auto/gemini-4-neon"), HISTORY),
                         ("model_or_route_outside_pilot", None))
        self.assertEqual(pilot.classify_step(step("codex/gpt-6.2-astra"), HISTORY),
                         ("unsupported_route_namespace", None))
        self.assertEqual(pilot.classify_step(step(CODEX + "-20261130"), HISTORY),
                         ("missing_exact_catalog_model", None))

    def test_verified_requires_a_matching_recorded_list_amount(self):
        self.assert_value(step(OPUS, usd_est=0.000505), HISTORY, "verified", 0.000505)
        self.assertEqual(pilot.classify_step(step(OPUS, usd_est=0.0004), HISTORY),
                         ("recorded_native_estimate_mismatch", None))
        self.assertEqual(pilot.classify_step(step(OPUS, usd_est=0.000505, price_version="custody-v5:x"), HISTORY),
                         ("missing_recorded_native_estimate", None))

    def test_unknown_cache_breakdown_is_unsupported_without_changing_report_fields(self):
        flagged = step(OPUS, cache_unknown=True, usd_est=0.000505)
        self.assertEqual(pilot.classify_step(flagged, HISTORY), ("cache_unknown", None))
        response = {"rows": [[json.dumps(flagged)]], "snapshot": "1"}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            write_rate_history(path)
            stdout = io.StringIO()
            with (
                patch("sys.argv", ["pilot", "--rates", str(path), "--until", "2026-12-01T02:00:00Z"]),
                patch.object(pilot, "read_query", return_value=response),
                redirect_stdout(stdout),
            ):
                pilot.main()
        report = json.loads(stdout.getvalue())
        self.assertEqual(set(report), {
            "cohort", "scenario", "since_utc", "until_utc", "asi_snapshot", "eligible_steps",
            "eligible_tokens", "supported_tokens", "unsupported_tokens", "unsupported_token_share_pct",
            "supported_unpriced_tokens", "verified_tokens", "verified_native_list_usd",
            "verified_token_coverage_pct", "raw_verified_token_coverage_pct",
            "requested_route_standard_list_scenario_usd", "incremental_scenario_steps",
            "incremental_scenario_tokens", "plain_codex_estimate_label", "plain_codex_estimate_usd",
            "plain_codex_estimate_steps", "plain_codex_estimate_tokens", "verified_or_scenario_tokens",
            "verified_or_scenario_token_coverage_pct", "verified_or_scenario_95_pct_gate_met",
            "raw_verified_or_scenario_token_coverage_pct", "unvalued_tokens_by_cause",
            "rate_history_fingerprint", "billing_mode", "reported_usd",
        })
        self.assertEqual(report["unsupported_tokens"], 180)
        self.assertEqual(report["verified_tokens"], 0)
        self.assertIsNone(report["verified_native_list_usd"])
        self.assertEqual(report["unvalued_tokens_by_cause"], {
            "cache_unknown": {"tokens": 180, "steps": 1, "supported": False},
        })

    def test_claude_codex_request_alias_uses_existing_routed_estimate(self):
        alias = step("codex/gpt-6.2-sol", usd_est=999)
        self.assert_value(alias, HISTORY, "scenario", 0.000505)
        self.assertEqual(pilot.classify_step(dict(alias, cache_write_5m_tokens=1), HISTORY),
                         ("incompatible_cache_write_ttl", None))
        self.assertEqual(pilot.classify_step(dict(alias, execution_ms=99), HISTORY),
                         ("missing_observed_rate", None))
        self.assertEqual(pilot.classify_step(dict(alias, harness_key="codex"), HISTORY),
                         ("model_or_route_outside_pilot", None))
        rows = [[json.dumps(measured)] for measured in (alias, step(OPUS, usd_est=0.000505))]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            write_rate_history(path)
            report = pilot.summarize({"rows": rows, "snapshot": "1"}, path)
        self.assertEqual(report["incremental_scenario_steps"], 1)
        self.assertEqual(report["incremental_scenario_tokens"], 180)
        self.assertAlmostEqual(report["requested_route_standard_list_scenario_usd"], 0.000505)
        self.assertEqual(report["verified_tokens"], 180)
        self.assertEqual(report["verified_or_scenario_tokens"], 360)
        self.assertEqual(report["verified_native_list_usd"], 0.000505)
        self.assertIsNone(report["reported_usd"])

    def test_plain_codex_catalog_estimates_use_measured_counters(self):
        models = ["gpt-6.1-sol", "gpt-6.2-sol", "gpt-6.2-astra", "gpt-6-luna"]
        history = {"openai": dict.fromkeys(models, STANDARD)}
        for model in models:
            with self.subTest(model=model):
                # ASI's fresh input is already net of its measured cache reads.
                measured = step(model, "codex", usd_est=999, service_tier=None)
                self.assert_value(measured, history, "plain_codex_estimate", 0.000505)
                self.assertEqual(pilot.classify_step(dict(measured, execution_ms=99), history),
                                 ("missing_observed_rate", None))
                self.assertEqual(pilot.classify_step(dict(measured, cache_write_5m_tokens=1), history),
                                 ("incompatible_cache_write_ttl", None))
                self.assertEqual(pilot.classify_step(dict(measured, service_tier="priority"), history),
                                 ("unsupported_speed_or_service_tier", None))
                self.assertEqual(pilot.classify_step(dict(measured, harness_key="claude"), history),
                                 ("model_or_route_outside_pilot", None))
        self.assertEqual(pilot.classify_step(step("gpt-6.2-sol-preview", "codex"), history),
                         ("missing_response_model_evidence", None))

    def test_plain_estimate_gate_is_separate_from_verified_and_reported_dollars(self):
        plain = [json.dumps(step("gpt-6.2-sol", "codex", usd_est=999))]
        verified = [json.dumps(step(OPUS, usd_est=0.000505))]
        unvalued = [json.dumps(step("gpt-6.1-terra", "codex"))]
        unsupported = [json.dumps(step("codex/gpt-6.2-astra"))]
        rows = [verified, *([plain] * 18), unvalued, unsupported]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            write_rate_history(path)
            report = pilot.summarize({"rows": rows, "snapshot": "1"}, path)
            below_gate = pilot.summarize({"rows": rows + [unvalued], "snapshot": "1"}, path)
        self.assertEqual(report["plain_codex_estimate_label"],
                         "estimate: requested-model list rate, served model unverified")
        self.assertEqual(report["plain_codex_estimate_tokens"], 3240)
        self.assertAlmostEqual(report["plain_codex_estimate_usd"], 18 * 0.000505)
        self.assertEqual(report["verified_native_list_usd"], 0.000505)
        self.assertEqual(report["verified_token_coverage_pct"], 5)
        self.assertEqual(report["verified_or_scenario_token_coverage_pct"], 95)
        self.assertTrue(report["verified_or_scenario_95_pct_gate_met"])
        self.assertFalse(below_gate["verified_or_scenario_95_pct_gate_met"])
        self.assertIsNone(report["reported_usd"])
        self.assertIsNone(report["requested_route_standard_list_scenario_usd"])

    def test_reconciled_gate_and_empty_denominators(self):
        rows = [[json.dumps(measured)] for measured in [
            step(OPUS, usd_est=0.000505),
            step(CODEX),
            step(CODEX, "codex"),
            step("gpt-6.1-terra", "codex"),
            step("codex/gpt-6.2-astra"),
        ]]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            fingerprint = write_rate_history(path)
            report = pilot.summarize({"rows": rows, "snapshot": "1"}, path)
            self.assertEqual(report["eligible_tokens"], 900)
            self.assertEqual(report["supported_tokens"], 540)
            self.assertEqual(report["unsupported_token_share_pct"], 40)
            self.assertEqual(report["supported_unpriced_tokens"], 180)
            self.assertAlmostEqual(report["verified_token_coverage_pct"], 100 / 3)
            self.assertFalse(report["verified_or_scenario_95_pct_gate_met"])
            self.assertEqual(report["raw_verified_token_coverage_pct"], 20)
            self.assertAlmostEqual(report["verified_or_scenario_token_coverage_pct"], 200 / 3)
            self.assertEqual(report["raw_verified_or_scenario_token_coverage_pct"], 40)
            self.assertEqual(report["incremental_scenario_steps"], 1)
            self.assertAlmostEqual(report["requested_route_standard_list_scenario_usd"], 0.000505)
            self.assertEqual(report["rate_history_fingerprint"], fingerprint)
            self.assertEqual(report["verified_native_list_usd"], 0.000505)
            self.assertIsNone(report["reported_usd"])
            self.assertEqual(sum(reason["tokens"] for reason in report["unvalued_tokens_by_cause"].values()),
                             report["eligible_tokens"] - report["verified_or_scenario_tokens"])
            met = pilot.summarize({"rows": rows[:1] + rows[2:3], "snapshot": "1"}, path)
            self.assertTrue(met["verified_or_scenario_95_pct_gate_met"])
            self.assertEqual(met["raw_verified_token_coverage_pct"], 50)
            unsupported_only = pilot.summarize({"rows": rows[2:3], "snapshot": "1"}, path)
            self.assertIsNone(unsupported_only["verified_or_scenario_95_pct_gate_met"])
            self.assertEqual(unsupported_only["raw_verified_token_coverage_pct"], 0)

        report = pilot.summarize({"rows": [], "snapshot": "2"}, path)
        self.assertIsNone(report["verified_token_coverage_pct"])
        self.assertIsNone(report["verified_or_scenario_token_coverage_pct"])
        self.assertIsNone(report["raw_verified_token_coverage_pct"])
        self.assertIsNone(report["requested_route_standard_list_scenario_usd"])

    def test_fingerprint_rejects_rate_edits_with_the_old_seal(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            fingerprint = write_rate_history(path)
            self.assertEqual(pilot.read_history(path)["fingerprint"], fingerprint)
            content = path.read_text()
            for old, new in [('"amount":2', '"amount":3'), ('"input":1e-7', '"input":2e-7')]:
                with self.subTest(edited=old):
                    path.write_text(content.replace(old, new))
                    with self.assertRaisesRegex(ValueError, "fingerprint mismatch"):
                        pilot.read_history(path)


if __name__ == "__main__":
    unittest.main()
