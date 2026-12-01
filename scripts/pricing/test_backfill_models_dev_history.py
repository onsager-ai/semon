"""Offline models.dev history fixtures with fixed commit dates."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from scripts.pricing.backfill_models_dev_history import seed


FIRST = 1792713600000  # 2026-10-23T00:00:00Z
MODEL = "providers/anthropic/models/claude-fixture.toml"
V1 = """
[cost]
input = 2
output = 8
cache_read = 0.1
cache_write = 1.25

[[cost.tiers]]
tier = { type = "context", size = 272_000 }
input = 3
output = 10

[experimental.modes.fast.cost]
input = 9
output = 16
"""
V2 = """
schema = 2

[cost.text.input]
price = 2
cache = { read = 0.1, write = { "5m" = 2.5, "1h" = 4, "30m" = 9 } }

[[cost.text.input.overrides]]
when = { context = { gt = 272_000 } }
price = 3
cache = { write = { "5m" = 3.75, "1h" = 6 } }

[cost.text.output]
price = 8

[[cost.text.output.overrides]]
when = { context = { gt = 272_000 } }
price = 10

[[cost.multipliers]]
when = { service_tier = { equals = "priority" }, date = { lt = "2027-01-01" } }
factor = 100

[[cost.multipliers]]
when = { service_tier = { equals = "priority" } }
factor = { text = { input = { price = 2, cache = 1.8 }, output = 3 } }

[experimental.modes.fast]
service_tier = "priority"
"""


class BackfillTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.git("init", "-q")

    def git(self, *args, **kwargs):
        return subprocess.check_output(
            ["git", "-C", str(self.repo), "-c", "user.name=Fixture",
             "-c", "user.email=fixture@example.com", "-c", "commit.gpgsign=false", *args],
            text=True, **kwargs,
        ).strip()

    def commit(self, day, content, path=MODEL):
        file = self.repo / path
        if content is None:
            file.unlink()
        else:
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(content, encoding="utf-8")
        date = f"2026-10-{day:02d}T00:00:00Z"
        self.git("add", "-A")
        self.git("commit", "-qm", date, env={**os.environ,
                 "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE": date})
        return self.git("rev-parse", "HEAD")

    def history(self, hours=96, models=()):
        return seed(self.repo, FIRST + hours * 3_600_000, models)

    def test_change_removal_and_reappearance_with_pinned_citations(self):
        first = self.commit(23, V1)
        self.commit(24, V1.replace("input = 2", "input = 4"))
        self.commit(25, None)
        last = self.commit(26, V1)
        self.commit(27, V1.replace("input = 2", 'input = "bad"'))

        history = self.history()
        base_input = [row for row in history if row["selector"] ==
                      {"fast": False, "threshold": None, "kind": "input"}]
        day = 86_400_000
        self.assertEqual(
            [(r["valid_from"], r["valid_to"], r["amount"]) for r in base_input],
            [(FIRST, FIRST + day, 2), (FIRST + day, FIRST + day * 2, 4),
             (FIRST + day * 3, FIRST + day * 4, 2)],
        )
        self.assertEqual(base_input[0], {
            "provider": "anthropic", "model": "claude-fixture",
            "selector": {"fast": False, "threshold": None, "kind": "input"},
            "valid_from": FIRST, "valid_to": FIRST + day, "amount": 2, "source": "models_dev",
            "effective_date_source":
                f"https://github.com/anomalyco/models.dev/blob/{first}/{MODEL}@2026-10-23T00:00:00Z",
        })
        self.assertIn(f"/{last}/", base_input[2]["effective_date_source"])
        standard_output = [r for r in history if r["selector"] ==
                           {"fast": False, "threshold": None, "kind": "output"}]
        self.assertEqual([r["valid_to"] for r in standard_output], [FIRST + day * 2, FIRST + day * 4])
        self.assertEqual({r["selector"]["threshold"] for r in history}, {None, 272_000})
        self.assertTrue(any(r["selector"]["fast"] and r["amount"] == 9 for r in history))
        self.assertFalse(any(r["selector"]["kind"].startswith("cache_write") for r in history))

        script = Path(__file__).with_name("backfill_models_dev_history.py")
        command = [sys.executable, str(script), "--models-dev-repo", str(self.repo),
                   "--model", "anthropic/claude-fixture", "--until", "2026-10-27T00:00:00Z"]
        stdout = subprocess.check_output(command)
        self.assertEqual(json.loads(stdout), history)
        self.assertEqual(subprocess.check_output(command), stdout)

    def test_v2_context_fast_and_explicit_ttls(self):
        self.commit(23, V1.replace("cache_write = 1.25", """cache_write = 1.25
cache_write_5m = 2
cache_write5m = 99
cache_write_1h = 3"""))
        second = self.commit(24, V2)
        history = self.history(models=("anthropic/claude-fixture",))
        prior_ttls = {r["selector"]["kind"]: r["amount"] for r in history
                      if r["source"] == "models_dev" and r["selector"]["kind"].startswith("cache_write")}
        self.assertEqual(prior_ttls, {"cache_write5m": 2, "cache_write1h": 3})
        active = {(r["selector"]["fast"], r["selector"]["threshold"], r["selector"]["kind"]): r
                  for r in history if r["valid_to"] == FIRST + 96 * 3_600_000}
        for size, five, hour in [(None, 2.5, 4), (272_000, 3.75, 6)]:
            for kind, amount in [("cache_write5m", five), ("cache_write1h", hour)]:
                row = active[(False, size, kind)]
                self.assertEqual((row["amount"], row["source"]), (amount, "models_dev_v2"))
                self.assertIn(f"/{second}/", row["effective_date_source"])
        self.assertEqual(active[(False, 272_000, "boundary")]["amount"], 272_000)
        self.assertEqual(active[(False, 272_000, "output")]["amount"], 10)
        self.assertEqual(active[(True, None, "input")]["amount"], 4)
        self.assertEqual(active[(True, None, "output")]["amount"], 24)
        self.assertEqual(active[(True, None, "cache_read")]["amount"], 0.18)
        self.assertFalse(any(fast and (size or kind.startswith("cache_write"))
                             for fast, size, kind in active))

        self.commit(25, V2.replace('write = { "5m" = 2.5, "1h" = 4, "30m" = 9 }', "write = 2.5"))
        closed = next(r for r in self.history() if r["source"] == "models_dev_v2" and
                      r["selector"] == {"fast": False, "threshold": None, "kind": "cache_write5m"})
        self.assertEqual(closed["valid_to"], FIRST + 2 * 86_400_000)

    def test_missing_rates_are_absent_and_invalid_numbers_refuse_output(self):
        self.commit(23, "[cost]\ninput = 0\n")
        history = self.history()
        self.assertEqual([(r["selector"]["kind"], r["amount"]) for r in history], [("input", 0)])
        for day, value in enumerate(['"2"', "true", "inf", "-1"], 24):
            with self.subTest(value=value):
                self.commit(day, f"[cost]\ninput = {value}\n")
                with self.assertRaisesRegex(ValueError, "input: expected a finite nonnegative rate"):
                    self.history(hours=(day - 22) * 24)
                self.git("reset", "--hard", "HEAD^")
        self.commit(24, V2.replace("price = 8\n", ""))
        with self.assertRaisesRegex(ValueError, "text.output.price"):
            self.history()

    def test_merge_uses_the_date_the_change_reached_the_catalog_branch(self):
        self.commit(23, V1)
        main = self.git("branch", "--show-current")
        self.git("switch", "-qc", "side")
        self.commit(24, V1.replace("input = 2", "input = 4"))
        self.git("switch", "-q", main)
        self.git("merge", "--no-ff", "-qm", "publish rate", "side", env={
            **os.environ, "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z",
            "GIT_COMMITTER_DATE": "2026-10-25T00:00:00Z",
        })
        merge = self.git("rev-parse", "HEAD")
        updated = next(r for r in self.history() if r["amount"] == 4)
        self.assertEqual(updated["valid_from"], FIRST + 2 * 86_400_000)
        self.assertIn(f"/{merge}/", updated["effective_date_source"])


if __name__ == "__main__":
    unittest.main()
