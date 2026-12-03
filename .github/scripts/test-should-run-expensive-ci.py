from contextlib import chdir
import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("should-run-expensive-ci.py")
SPEC = importlib.util.spec_from_file_location("ci_classifier", SCRIPT)
CLASSIFIER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CLASSIFIER)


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
        self.assertTrue(self.classify("push")[0])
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
            b"crates/semon-sessions/src/query/catalog.rs",
            b"crates/semon-sessions/src/union.rs",
            b"crates/semon-sessions/src/origin_projection.rs",
            b"crates/semon-sessions/Cargo.toml",
            b"crates/semon-cli/src/main.rs",
            b"crates/semon-cli/Cargo.toml",
            b"Cargo.toml",
            b"Cargo.lock",
            b"tests/ui/manage-dashboard.mjs",
            b"tests/ui/lib.mjs",
            b"tests/ui/fixtures/manage-snapshot.json",
            b"tests/ui/package.json",
            b"tests/ui/package-lock.json",
            b".github/manage-deploy.yml",
            b".github/scripts/verify-manage-deploy.sh",
            b".github/scripts/should-run-expensive-ci.py",
            b".github/workflows/release-binary.yml",
        ):
            with self.subTest(path=path):
                self.assertTrue(CLASSIFIER.run_manage([b"docs/guide.md", path]))

    def test_manage_ignores_unrelated_inputs(self):
        for path in (
            b"scripts/pricing/digest_cost_readout.py",
            b"docs/design/manage-dashboard.md",
            b"crates/semon-asi/src/schema.rs",
            b".duhem/native-homes/duhem.yml",
            b"ui/README.md",
            b"tests/ui/navigation.mjs",
        ):
            with self.subTest(path=path):
                self.assertFalse(CLASSIFIER.run_manage([path]))

    def test_manage_pr_and_push_use_their_respective_bases(self):
        (self.repo / "Cargo.lock").write_text("manage input\n")
        before = self.commit("change a manage input")
        (self.repo / "README.md").write_text("documentation\n")
        self.commit("change only docs")
        self.assertTrue(self.classify()[2])
        self.assertFalse(self.classify(base=before)[2])
        self.assertTrue(self.classify("push")[2])
        self.assertFalse(self.classify("push", base=before)[2])
        self.assertTrue(self.classify("workflow_dispatch", base=before)[2])

    def test_manage_push_without_a_usable_diff_runs_gate(self):
        for base in ("", "0" * 40, "1" * 40, self.base):
            with self.subTest(base=base):
                self.assertTrue(self.classify("push", base=base)[2])
        self.assertTrue(self.classify()[2])

    def test_manage_push_compares_both_tips_when_they_diverge(self):
        (self.repo / "Cargo.lock").write_text("manage input\n")
        previous_tip = self.commit("add a manage input")
        subprocess.run(
            ["git", "-C", str(self.repo), "switch", "--detach", self.base],
            check=True,
            capture_output=True,
        )
        (self.repo / "README.md").write_text("documentation\n")
        self.commit("change only docs")
        self.assertFalse(self.classify(base=previous_tip)[2])
        self.assertTrue(self.classify("push", base=previous_tip)[2])

    def test_classifier_failure_propagates(self):
        with self.assertRaises(subprocess.CalledProcessError):
            CLASSIFIER.should_run("pull_request", "missing-base", "missing-head")


if __name__ == "__main__":
    unittest.main()
