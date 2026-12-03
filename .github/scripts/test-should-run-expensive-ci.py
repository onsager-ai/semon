import ast
from contextlib import chdir
import importlib.util
from io import BytesIO
import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.error import URLError
from urllib.response import addinfourl

SCRIPT = Path(__file__).with_name("should-run-expensive-ci.py")
SPEC = importlib.util.spec_from_file_location("ci_classifier", SCRIPT)
CLASSIFIER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CLASSIFIER)

API = "https://api.github.example"
ACTIONS = f"{API}/repos/onsager-ai/semon/actions"
RUNS = f"{ACTIONS}/workflows/release-binary.yml/runs?branch=main&status=success&per_page=30"
VERIFY_JOB = "Verify /manage with Duhem"
GITHUB_ENV = {
    "GITHUB_API_URL": API,
    "GITHUB_REPOSITORY": "onsager-ai/semon",
    "GITHUB_REF_NAME": "main",
    "GITHUB_TOKEN": "mock-token",
    "MANAGE_WORKFLOW_FILE": "release-binary.yml",
    "MANAGE_VERIFY_JOB": VERIFY_JOB,
}


def workflow_run(sha, run_id=1, event="push"):
    return {"head_sha": sha, "id": run_id, "event": event}


class ClassifierTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.repo = Path(self.temp.name)
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        subprocess.run(["git", "-C", str(self.repo), "config", "user.name", "CI"], check=True)
        subprocess.run(["git", "-C", str(self.repo), "config", "user.email", "ci@example.invalid"], check=True)
        (self.repo / "README.md").write_text("base\n")
        self.base = self.commit("base")

    def tearDown(self):
        self.temp.cleanup()

    def commit(self, message):
        subprocess.run(["git", "-C", str(self.repo), "add", "-A"], check=True)
        subprocess.run(["git", "-C", str(self.repo), "commit", "-qm", message], check=True)
        return subprocess.run(
            ["git", "-C", str(self.repo), "rev-parse", "HEAD"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

    def classify(self, event="pull_request", *, base=None):
        head = subprocess.run(
            ["git", "-C", str(self.repo), "rev-parse", "HEAD"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()
        with chdir(self.repo):
            return CLASSIFIER.classify(event, self.base if base is None else base, head)

    def mock_actions(self, runs, job_conclusions):
        responses = {RUNS: {"workflow_runs": runs}}
        for run_id, conclusion in job_conclusions.items():
            responses[f"{ACTIONS}/runs/{run_id}/jobs?per_page=100"] = {
                "jobs": [
                    {"name": "Publish release binary", "conclusion": "success"},
                    {"name": VERIFY_JOB, "conclusion": conclusion},
                ],
            }

        def respond(request, *, timeout):
            self.assertEqual(timeout, 15)
            self.assertEqual(request.get_header("Authorization"), "Bearer mock-token")
            self.assertEqual(request.get_header("Accept"), "application/vnd.github+json")
            payload = responses[request.full_url]
            return addinfourl(BytesIO(json.dumps(payload).encode()), {}, request.full_url)

        return patch.object(CLASSIFIER, "urlopen", side_effect=respond)

    def manage_change_then_docs(self):
        (self.repo / "Cargo.lock").write_text("manage input\n")
        predecessor = self.commit("change a manage input")
        (self.repo / "README.md").write_text("documentation\n")
        head = self.commit("change only docs")
        return predecessor, head

    def test_no_duplicate_test_method_names(self):
        tree = ast.parse(Path(__file__).read_text())
        for node in tree.body:
            if isinstance(node, ast.ClassDef):
                names = [
                    item.name for item in node.body
                    if isinstance(item, ast.FunctionDef) and item.name.startswith("test_")
                ]
                self.assertCountEqual(names, set(names), node.name)

    def test_docs_only_and_mixed_changes(self):
        (self.repo / "guide name\nwith newline.md").write_text("docs\n")
        (self.repo / "docs").mkdir()
        (self.repo / "docs" / "readme.txt").write_text("docs tree\n")
        self.commit("documentation")
        self.assertFalse(self.classify()[0])
        (self.repo / "src.rs").write_text("code\n")
        self.commit("mixed")
        self.assertTrue(self.classify()[0])

    def test_shell_contract_markdown_runs_expensive_suites(self):
        (self.repo / "docs").mkdir()
        contract = self.repo / "docs" / "shell.md"
        contract.write_text("## Classes\noriginal\n")
        self.base = self.commit("add compiled shell contract")
        contract.write_text("## Classes\nchanged\n")
        self.commit("edit only compiled shell contract")
        self.assertTrue(self.classify()[0])

    def test_deletions_and_renames_retain_code_classification(self):
        (self.repo / "old.rs").write_text("code\n")
        self.base = self.commit("add code")
        (self.repo / "old.rs").unlink()
        self.commit("delete code")
        self.assertTrue(self.classify()[0])
        (self.repo / "old.rs").write_text("code\n")
        self.base = self.commit("restore code")
        (self.repo / "docs").mkdir()
        (self.repo / "old.rs").rename(self.repo / "docs" / "renamed.rs")
        self.commit("move code to docs")
        self.assertTrue(self.classify()[0])

    def test_events_and_empty_diff_run_expensive_suites(self):
        self.assertTrue(self.classify()[0])
        self.assertTrue(self.classify("workflow_dispatch")[0])

    def test_viewer_tiers(self):
        def tier(*paths):
            return CLASSIFIER.viewer_tier([path.encode() for path in paths])

        self.assertEqual(tier(), "full")
        self.assertEqual(tier("docs/guide.md", "README.md"), "none")
        self.assertEqual(tier("crates/semon-asi/src/lib.rs", "docs/asi.md"), "smoke")
        for path in (
            "ui/src/app.tsx",
            "tests/ui/fixture-data/sample.json",
            "crates/semon-sessions/src/viewer.rs",
            "crates/semon-sessions/tests/viewer_server.rs",
            ".github/workflows/ui.yml",
            ".github/scripts/should-run-expensive-ci.py",
        ):
            self.assertEqual(tier(path, "crates/semon-asi/src/lib.rs"), "full", path)
        self.assertEqual(tier("docs/shell.md"), "smoke")
        self.assertEqual(tier("Cargo.lock"), "smoke")
        self.assertEqual(tier("crates/semon-asi/src/lib.rs", "crates/semon-cli/src/main.rs"), "smoke")

    def test_events_select_full_viewer_tier(self):
        self.assertEqual(CLASSIFIER.classify("push", "", ""), (True, "full", True))
        self.assertEqual(CLASSIFIER.classify("workflow_dispatch", "", ""), (True, "full", True))

    def test_manage_inputs(self):
        for path in (
            b"ui/src/app/manage.tsx",
            b"crates/semon-push/src/manage.rs",
            b"crates/semon-push/src/read_token.rs",
            b"crates/semon-push/src/serve.rs",
            b"crates/semon-push/src/lib.rs",
            b"crates/semon-push/Cargo.toml",
            b"crates/semon-sessions/src/viewer.rs",
            b"crates/semon-sessions/src/viewer.css",
            b"crates/semon-sessions/src/viewer.generated.js",
            b"crates/semon-sessions/src/lib.rs",
            b"crates/semon-sessions/src/shell.rs",
            b"crates/semon-sessions/src/select.css",
            b"crates/semon-sessions/src/query/catalog.rs",
            b"crates/semon-sessions/src/union.rs",
            b"crates/semon-sessions/src/origin_projection.rs",
            b"crates/semon-sessions/Cargo.toml",
            b"crates/semon-cli/src/main.rs",
            b"crates/semon-cli/Cargo.toml",
            b"vendor/tiny_http/src/lib.rs",
            b"Cargo.toml",
            b"Cargo.lock",
            b"tests/ui/manage-dashboard.mjs",
            b"tests/ui/lib.mjs",
            b"tests/ui/launch-options.mjs",
            b"tests/ui/fixtures/manage-snapshot.json",
            b"tests/ui/package.json",
            b"tests/ui/package-lock.json",
            b".github/manage-deploy.yml",
            b".github/scripts/verify-manage-deploy.sh",
            b".github/scripts/should-run-expensive-ci.py",
            b".github/workflows/release-binary.yml",
        ):
            with self.subTest(path=path):
                self.assertTrue(CLASSIFIER.is_manage_path(path))

    def test_manage_pr_runs_for_fixture_and_font_config_changes(self):
        (self.repo / "tests/ui").mkdir(parents=True)
        base = self.base
        for path in ("tests/ui/fixture.mjs", "tests/ui/fontconfig.conf"):
            with self.subTest(path=path):
                (self.repo / path).write_text("manage input\n")
                head = self.commit(f"change {path}")
                self.assertTrue(self.classify(base=base)[2])
                base = head

    def test_manage_ignores_unrelated_inputs(self):
        for path in (
            b"scripts/pricing/digest_cost_readout.py",
            b"docs/design/manage-dashboard.md",
            b"crates/semon-asi/src/schema.rs",
            b".duhem/native-homes/duhem.yml",
            b"ui/README.md",
            b"crates/semon-sessions/src/query/README.md",
            b"vendor/tiny_http/SEMON-PATCH.md",
            b"tests/ui/navigation.mjs",
        ):
            with self.subTest(path=path):
                self.assertFalse(CLASSIFIER.is_manage_path(path))

    def test_manage_pr_workflow_paths_match_classifier(self):
        workflow = SCRIPT.parent.parent / "workflows" / "release-binary.yml"
        pr_section = workflow.read_text().split("  pull_request:\n    paths:\n", 1)[1]
        paths_block = pr_section.split("\n  workflow_dispatch:", 1)[0]
        paths = re.findall(r"^      - '?([^'\n]+)'?$", paths_block, re.MULTILINE)
        inclusions = [path.decode() + "**" for path in CLASSIFIER.MANAGE_PREFIXES]
        inclusions.extend(path.decode() for path in CLASSIFIER.MANAGE_PATHS)
        # GitHub path filters apply exclusions in order after inclusions.
        self.assertCountEqual(paths[:-3], inclusions)
        self.assertCountEqual(paths[-3:], ["!ui/**/*.md", "!crates/**/*.md", "!vendor/tiny_http/**/*.md"])

    def test_manage_pr_uses_pr_base_and_never_queries_actions(self):
        predecessor, _ = self.manage_change_then_docs()
        with patch.object(CLASSIFIER, "urlopen") as api:
            self.assertTrue(self.classify()[2])
            self.assertFalse(self.classify(base=predecessor)[2])
        api.assert_not_called()

    def test_manage_docs_push_after_failed_or_pending_predecessor(self):
        predecessor, _ = self.manage_change_then_docs()
        # GitHub omits failed and pending runs from the success-filtered listing.
        for status in ("failure", "in_progress"):
            with self.subTest(predecessor=status), patch.dict(os.environ, GITHUB_ENV), self.mock_actions(
                [workflow_run(self.base)], {1: "success"}
            ):
                self.assertEqual(self.classify("push", base=predecessor), (True, "full", True))

    def test_manage_docs_push_after_green_predecessor(self):
        predecessor, head = self.manage_change_then_docs()
        runs = [workflow_run(head, 3), workflow_run(predecessor, 2, "workflow_dispatch"), workflow_run(self.base)]
        with patch.dict(os.environ, GITHUB_ENV), self.mock_actions(runs, {3: "skipped", 2: "success"}):
            self.assertEqual(self.classify("push", base=predecessor), (True, "full", False))

    def test_manage_push_with_verified_head_or_empty_diff_skips_gate(self):
        head = self.commit_empty()
        for verified in (head, self.base):
            with self.subTest(verified=verified), patch.dict(os.environ, GITHUB_ENV), self.mock_actions(
                [workflow_run(verified)], {1: "success"}
            ):
                self.assertFalse(self.classify("push")[2])

    def commit_empty(self):
        subprocess.run(["git", "-C", str(self.repo), "commit", "--allow-empty", "-qm", "empty"], check=True)
        return subprocess.check_output(["git", "-C", str(self.repo), "rev-parse", "HEAD"], text=True).strip()

    def test_manage_push_with_no_verified_ancestor_runs_gate(self):
        self.manage_change_then_docs()
        with patch.dict(os.environ, GITHUB_ENV), self.mock_actions([], {}):
            self.assertTrue(self.classify("push")[2])

    def test_manage_push_with_api_error_runs_gate(self):
        self.manage_change_then_docs()
        with patch.dict(os.environ, GITHUB_ENV), patch.object(CLASSIFIER, "urlopen", side_effect=URLError("unavailable")):
            self.assertTrue(self.classify("push")[2])

    def test_manage_push_rejects_insecure_or_incomplete_api_settings(self):
        for invalid in ({"GITHUB_API_URL": "http://api.github.example"}, {"GITHUB_TOKEN": ""}):
            with self.subTest(invalid=invalid), patch.dict(os.environ, GITHUB_ENV | invalid), patch.object(
                CLASSIFIER, "urlopen"
            ) as api:
                self.assertTrue(self.classify("push")[2])
                api.assert_not_called()

    def test_manage_push_ignores_verified_non_ancestor(self):
        (self.repo / "Cargo.lock").write_text("manage input\n")
        previous_tip = self.commit("add a manage input")
        subprocess.run(
            ["git", "-C", str(self.repo), "switch", "--detach", self.base],
            check=True,
            capture_output=True,
        )
        (self.repo / "README.md").write_text("documentation\n")
        self.commit("change only docs")
        with patch.dict(os.environ, GITHUB_ENV), self.mock_actions([workflow_run(previous_tip)], {}) as api:
            self.assertTrue(self.classify("push", base=previous_tip)[2])
            api.assert_called_once()

    def test_manage_manual_dispatch_runs_gate_without_querying_actions(self):
        predecessor, _ = self.manage_change_then_docs()
        with patch.dict(os.environ, GITHUB_ENV), patch.object(CLASSIFIER, "urlopen") as api:
            self.assertTrue(self.classify("workflow_dispatch", base=predecessor)[2])
        api.assert_not_called()

    def test_classifier_failure_propagates(self):
        with self.assertRaises(subprocess.CalledProcessError):
            CLASSIFIER.should_run("pull_request", "missing-base", "missing-head")


if __name__ == "__main__":
    unittest.main()
