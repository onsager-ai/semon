import hashlib
import json
from pathlib import Path
import tempfile
import unittest

import requested_route_pilot as pilot


def rate(kind, amount, *, start=100, end=None, threshold=None, fast=False, source="models_dev"):
    return {
        "selector": {"kind": kind, "threshold": threshold, "fast": fast},
        "intervals": [{
            "amount": amount, "source": source, "valid_from": start, "valid_to": end,
            "learned_at": start,
        }],
    }


def step(label, harness_key="codex", **overrides):
    return {
        "harness_key": harness_key, "model_key": label, "execution_ms": 100,
        "tokens": 180, "prompt_size_tokens": 150,
        "input_tokens": 100, "cache_read_tokens": 50, "output_tokens": 30,
        "cache_write_5m_tokens": 0, "cache_write_1h_tokens": 0, "web_search_requests": 0,
        "split_unknown": False, "speed": None, "service_tier": None, **overrides,
    }


CODEX = "onsager/codex/gpt-6.2-sol"
AUTO = "group/auto-claude-opus-5-5"
STANDARD = [rate("input", 2), rate("cache_read", 0.1), rate("output", 10)]


def write_rate_history(path):
    # Preserve this exponent spelling to exercise the writer's serialized bytes.
    providers = '{"anthropic":{"example":{"price":{"input":1e-7},"provenance":{}}}}'
    published_providers = providers.replace('"provenance":{}', '"provenance":{},"v2_fetched_at":100')
    history = json.dumps({"openai": {"gpt-6.2-sol": STANDARD}}, separators=(",", ":"))
    fingerprint = hashlib.sha256(f"[6,{providers},{history}]".encode()).hexdigest()
    path.write_text(
        f'{{"version":2,"fetched_at":110,"fingerprint":"{fingerprint}",'
        f'"history":{history},"providers":{published_providers}}}'
    )
    return fingerprint


class RequestedRoutePilotTests(unittest.TestCase):
    def test_exact_interval_speed_and_context_tier(self):
        history = {"openai": {"gpt-6.2-sol": [
            rate("input", 9, start=50, end=100), *STANDARD, rate("input", 80, fast=True),
            rate("boundary", 150, threshold=150), rate("input", 4, threshold=150),
            rate("cache_read", 0.2, threshold=150),
        ]}}
        self.assertAlmostEqual(pilot.estimate_step(step(CODEX), history), 0.000505)
        self.assertIsNone(pilot.estimate_step(step(CODEX, prompt_size_tokens=151), history))
        self.assertAlmostEqual(pilot.estimate_step(
            step(CODEX, prompt_size_tokens=151, input_tokens=101, output_tokens=0), history
        ), 0.000414)
        self.assertIsNone(pilot.estimate_step(step(CODEX, execution_ms=99), history))
        self.assertIsNone(pilot.estimate_step(step(CODEX, speed="fast"), history))
        self.assertIsNone(pilot.estimate_step(step(CODEX, service_tier="priority"), history))
        self.assertIsNone(pilot.estimate_step(step("onsager/codex/gpt-6.2-sol-20261130"), history))

    def test_auto_cache_writes_and_missing_categories(self):
        history = {"anthropic": {"claude-opus-5-5": [
            *STANDARD, rate("cache_write5m", 4), rate("cache_write1h", 8, source="models_dev_v2"),
        ]}}
        billed = step(AUTO, "claude", cache_write_5m_tokens=20, cache_write_1h_tokens=10,
                      prompt_size_tokens=180)
        self.assertAlmostEqual(pilot.estimate_step(billed, history), 0.000665)
        self.assertIsNone(pilot.estimate_step(dict(billed, split_unknown=True), history))
        self.assertIsNone(pilot.estimate_step(dict(billed, web_search_requests=1), history))
        self.assertAlmostEqual(pilot.estimate_step(step(AUTO, "claude", split_unknown=True), history),
                               0.000505)
        history["anthropic"]["claude-opus-5-5"][-1]["intervals"][0]["source"] = "bundled"
        self.assertIsNone(pilot.estimate_step(billed, history))

    def test_cross_harness_routes_require_compatible_counters(self):
        history = {"openai": {"gpt-6.2-sol": STANDARD}, "anthropic": {"claude-opus-5-5": STANDARD}}
        self.assertAlmostEqual(pilot.estimate_step(step(CODEX, "claude", split_unknown=True), history),
                               0.000505)
        self.assertIsNone(pilot.estimate_step(step(CODEX, "claude", cache_write_5m_tokens=1), history))
        self.assertIsNone(pilot.estimate_step(step(AUTO, "codex"), history))
        cached = step(AUTO, "codex", input_tokens=0, prompt_size_tokens=50, tokens=80)
        self.assertAlmostEqual(pilot.estimate_step(cached, history), 0.000305)

    def test_incremental_coverage_and_empty_denominator(self):
        summary = {"eligible_steps": 3, "eligible_tokens": 500, "verified_tokens": 200,
                   "verified_native_list_usd": 0.001}
        rows = [["summary", json.dumps(summary)], ["candidate", json.dumps(step(CODEX))],
                ["candidate", json.dumps(step(AUTO, "claude"))]]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            fingerprint = write_rate_history(path)
            report = pilot.summarize({"rows": rows, "snapshot": "1"}, path)
            self.assertEqual(report["verified_token_coverage_pct"], 40)
            self.assertEqual(report["verified_or_scenario_token_coverage_pct"], 76)
            self.assertEqual(report["incremental_scenario_steps"], 1)
            self.assertAlmostEqual(report["requested_route_standard_list_scenario_usd"], 0.000505)
            self.assertEqual(report["scenario_rate_history_fingerprint"], fingerprint)
            self.assertEqual(report["verified_native_list_usd"], 0.001)
            self.assertIsNone(report["reported_usd"])

        empty = {"eligible_steps": 0, "eligible_tokens": 0, "verified_tokens": 0}
        report = pilot.summarize({"rows": [["summary", json.dumps(empty)]], "snapshot": "2"}, path)
        self.assertIsNone(report["verified_token_coverage_pct"])
        self.assertIsNone(report["verified_or_scenario_token_coverage_pct"])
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

    def test_fixed_responses_use_gateway_execution_rate_and_count_once(self):
        summary = {"eligible_steps": 5, "eligible_tokens": 920, "verified_tokens": 200,
                   "verified_native_list_usd": 0.001}
        rows = [["summary", json.dumps(summary)], *[
            ["candidate", json.dumps(step(label))] for label in (CODEX, CODEX, AUTO, CODEX)
        ]]
        response = {"rows": rows, "snapshot": "1"}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recorded.json"
            write_rate_history(path)
            report = pilot.summarize(response, path, lambda *_: {
                "revision": 2, "matched": {"0": {"execution_ms": 100, "tier": "default"},
                                             "1": {"execution_ms": 100, "tier": "priority"}},
            })
            self.assertEqual(report["verified_tokens"], 380)
            self.assertEqual(report["verified_fixed_gateway_steps"], 1)
            self.assertAlmostEqual(report["verified_fixed_gateway_list_usd"], 0.000505)
            self.assertEqual(report["incremental_scenario_tokens"], 180)
            self.assertEqual(report["verified_or_scenario_tokens"], 560)
            self.assertEqual(report["fixed_gateway_feed"], {"revision": 2})
            self.assertIsNone(report["reported_usd"])

    def test_priority_requires_exact_mode_and_context(self):
        series = [*STANDARD, rate("boundary", 150, threshold=150),
                  rate("input", 4, fast=True), rate("output", 20, fast=True),
                  rate("cache_read", 0.2, fast=True)]
        history = {"openai": {"gpt-6.2-sol": series}}
        self.assertAlmostEqual(
            pilot.value_step(step(CODEX), history, "openai", "gpt-6.2-sol", 100, fast=True),
            0.00101,
        )
        self.assertIsNone(pilot.value_step(
            step(CODEX, prompt_size_tokens=151), history, "openai", "gpt-6.2-sol", 100, fast=True,
        ))

    def test_decode_published_native_step_uid(self):
        sess = "origin/claude/session"
        self.assertEqual(pilot.fixed_response_candidate(step(
            CODEX, session_uid=sess, step_uid=f"{sess}/s/claude/msg%2Fwith%25",
        ))["identity"], ["msg/with%"])
        self.assertIsNone(pilot.fixed_response_candidate(step(AUTO)))


if __name__ == "__main__":
    unittest.main()
