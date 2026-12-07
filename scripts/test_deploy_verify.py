import contextlib
import io
import json
import subprocess
import unittest
from pathlib import Path
from urllib.error import HTTPError, URLError
from unittest.mock import Mock, call, patch

from scripts import deploy_verify as deploy


BASE = "https://host.ts.net"
TOKEN = "example-bearer"
CANDIDATE_SHA = "a" * 64
ROLLBACK_SHA = "b" * 64
RECEIVE = "semon-receive.service"
DAEMON = "semon-materialize-daemon.service"
PUSH = "semon-push.service"
RANGE = "/api/analytics/spend?range=7d&tz=Asia%2FShanghai"
DATED = "/api/analytics/spend?date=2026-01-02&tz=UTC"
BASELINE = [
    deploy.CHECKPOINTS, deploy.SPEND, RANGE, deploy.TASKS, deploy.COMMUNICATION,
    deploy.PILOT_ATTEMPTS,
]
RECEIVE_SUITE = [
    deploy.CHECKPOINTS, deploy.SPEND, deploy.SPEND, RANGE, RANGE, DATED,
    deploy.TASKS, deploy.COMMUNICATION, deploy.CHECKPOINTS, deploy.PILOT_ATTEMPTS,
]


def http_error(status, body):
    return HTTPError(BASE, status, "Example failure", {}, io.BytesIO(body))


def response(value):
    result = io.BytesIO(json.dumps(value).encode())
    result.code = 200
    return result


class Clock:
    def __init__(self):
        self.now = 0
        self.sleeps = []

    def time(self):
        return 123456 + self.now

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.now += seconds


class ProbeTests(unittest.TestCase):
    def test_proxy_bypass(self):
        for host in ("localhost", "127.0.0.1", "[::1]", "node.example.ts.net", "example.org"):
            for override in (False, True):
                with (
                    self.subTest(host=host, no_proxy=override),
                    patch.object(deploy, "build_opener") as build,
                ):
                    deploy.HttpProbe(f"http://{host}:8080", TOKEN, override)
                    handlers = build.call_args.args
                    proxies = [handler.proxies for handler in handlers
                               if isinstance(handler, deploy.ProxyHandler)]
                    self.assertEqual(proxies, [{}] if override or host != "example.org" else [])

    def test_transient_503s_retry_then_succeed_with_configured_timeout_and_delay(self):
        errors = [http_error(503, json.dumps({"error": {"detail": detail}}).encode())
                  for detail in ("snapshot", "store")]
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [*errors, response({"ok": True})]
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                body = probe(deploy.SPEND, timeout_secs=9, transient_retry_delay_secs=5)
            self.assertEqual(json.loads(body), {"ok": True})
            self.assertEqual(clock.sleeps, [5, 5])
            self.assertEqual([entry.kwargs for entry in probe.opener.open.call_args_list],
                             [{"timeout": 9}] * 3)
            self.assertEqual(output.getvalue().count("HTTP 503"), 2)
            request = probe.opener.open.call_args.args[0]
            self.assertEqual(request.get_header("Authorization"), f"Bearer {TOKEN}")
            self.assertNotIn(TOKEN, output.getvalue())

    def test_transient_503_exhausts_default_retry_budget(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [
                http_error(503, b'{"error":{"detail":"snapshot"}}') for _ in range(3)
            ]
            with contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(deploy.ProbeError, "HTTP 503"):
                    probe(deploy.SPEND)
            self.assertEqual(probe.opener.open.call_count, 3)
            self.assertEqual(clock.sleeps, [3, 3])

    def test_other_http_errors_fail_immediately_and_bound_redacted_snippet(self):
        for status in (302, 400, 403, 500, 503):
            with self.subTest(status=status), patch.object(deploy, "build_opener"):
                probe = deploy.HttpProbe(BASE, TOKEN)
                body = json.dumps({"error": {"detail": TOKEN + "z" * 600}}).encode()
                probe.opener.open.side_effect = http_error(status, body)
                with self.assertRaisesRegex(deploy.ProbeError, rf"HTTP {status} in [0-9]+ ms") as failure:
                    probe(deploy.SPEND)
                self.assertEqual(probe.opener.open.call_count, 1)
                self.assertNotIn(TOKEN, str(failure.exception))
                self.assertLessEqual(len(str(failure.exception).split("; body ")[1]), 300)

    def test_transport_errors_fail_immediately_with_details(self):
        for error in (TimeoutError("timed out"), URLError(ConnectionRefusedError("refused"))):
            with self.subTest(error=error), patch.object(deploy, "build_opener"):
                probe = deploy.HttpProbe(BASE, TOKEN)
                probe.opener.open.side_effect = error
                with self.assertRaisesRegex(deploy.ProbeError, str(getattr(error, "reason", error))):
                    probe(deploy.SPEND)
                self.assertEqual(probe.opener.open.call_count, 1)

    def test_readiness_polls_once_per_second_and_bounds_socket_timeout(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [
                URLError(ConnectionRefusedError("refused")),
                http_error(503, b'{"error":{"detail":"store"}}'),
                response({}),
            ]
            with contextlib.redirect_stdout(io.StringIO()):
                deploy.wait_ready(probe, ready_timeout=3, probe_timeout=30)
            self.assertEqual(clock.sleeps, [1, 1])
            self.assertEqual(
                [entry.kwargs["timeout"] for entry in probe.opener.open.call_args_list], [3, 2, 1]
            )


class CutoverTests(unittest.TestCase):
    def run_cutover(self, *, fail_phase=None, fail_path=None, journal_counts=(1, 1, 1, 1),
                    dated_lane="example-lane"):
        events = []
        phase = "baseline"
        injected = False
        clock = Clock()
        journal_counts = iter(journal_counts)
        args = [
            "--base-url", BASE, "--token-file", "/srv/example.token",
            "--binary", "/srv/bin/semon",
            "--candidate", "/srv/bin/candidate", "--rollback", "/srv/bin/rollback",
            "--expected-candidate-sha256", CANDIDATE_SHA,
            "--expected-rollback-sha256", ROLLBACK_SHA,
            "--push-unit", PUSH, "--require-env", "SEMON_EXAMPLE=enabled value",
            "--spend-date", "2026-01-02",
            "--require-spend-date-path", "window.current.cache_unknown_usd_range",
            "--require-spend-lane", "example-lane",
        ]

        def verify_sha(path, expected, label):
            events.append(("sha", str(path), expected))

        def swap(source, binary, expected):
            nonlocal phase
            phase = "receive" if source.name == "candidate" else "rollback"
            events.append(("swap", source.name, expected))

        def request(req, *, timeout):
            nonlocal injected
            path = req.full_url.removeprefix(BASE)
            events.append(("probe", path))
            self.assertEqual(req.get_header("Authorization"), f"Bearer {TOKEN}")
            if phase == fail_phase and path == fail_path and not injected:
                injected = True
                raise http_error(500, b'{"error":{"detail":"example failure"}}')
            if path == deploy.PILOT_ATTEMPTS:
                raise http_error(404, b"")
            if path == deploy.TASKS:
                return response({"byLane": [{"lane": "example-lane"}]})
            if path == deploy.COMMUNICATION:
                return response({
                    "byLaneDay": [{"lane": "example-lane"}] * 2,
                    "sources": {"chiefThreadId": "example-thread"},
                })
            if path == DATED:
                return response({
                    "window": {
                        "current": {"exact_usd": 42, "cache_unknown_usd_range": None},
                        "by_lane": [{"lane": dated_lane, "exact_usd": 12}],
                    },
                    "billing_headline": {
                        "metered_cash": {"today_usd": 10}, "subscription_plans": [],
                        "subscription_list_equivalent": [],
                    },
                    "digest": {"markdown_lines": ["cache_unknown cost band: example detail"]},
                })
            return response({})

        def command(argv, **kwargs):
            nonlocal phase
            if argv[0] == "journalctl":
                events.append(("journal", argv[3], argv[5]))
                data = "T3 telemetry materialized\n" * next(journal_counts, 0)
            elif argv[2] == "restart":
                unit = argv[-1]
                events.append(("restart", unit))
                if unit == DAEMON and phase == "receive":
                    phase = "daemon"
                data = ""
            else:
                props = ",".join(argv[4:-2:2])
                unit = argv[-1]
                events.append(("show", unit, props))
                if props == "Environment":
                    data = 'Environment=OTHER=value "SEMON_EXAMPLE=enabled value"\n'
                elif props == "ActiveState":
                    data = "ActiveState=inactive\n"
                elif props == "NRestarts":
                    data = "NRestarts=0\n"
                else:
                    pid = 101 if unit == RECEIVE else 102
                    data = f"ActiveState=active\nSubState=running\nNRestarts=0\nMainPID={pid}\n"
            return subprocess.CompletedProcess(argv, 0, stdout=data, stderr="")

        with contextlib.ExitStack() as stack:
            def replace(obj, name, **kwargs):
                return stack.enter_context(patch.object(obj, name, **kwargs))

            opener = replace(deploy, "build_opener").return_value
            opener.open.side_effect = request
            replace(deploy, "time", new=clock)
            replace(Path, "read_text", return_value=f"  {TOKEN}\n")
            replace(Path, "resolve", new=lambda path: path)
            replace(deploy.os.path, "lexists", return_value=False)
            replace(deploy.os.path, "realpath", side_effect=str)
            replace(deploy.os, "readlink", return_value="/srv/bin/semon")
            replace(deploy.os, "open", return_value=42)
            replace(deploy.os, "close")
            replace(deploy.fcntl, "flock")
            replace(deploy, "verify_sha", side_effect=verify_sha)
            replace(deploy, "swap", side_effect=swap)
            replace(deploy.subprocess, "run", side_effect=command)
            output = stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
            errors = stack.enter_context(contextlib.redirect_stderr(io.StringIO()))
            status = deploy.main(args)
        self.assertNotIn(TOKEN, output.getvalue() + errors.getvalue())
        return status, events, output.getvalue(), errors.getvalue(), clock.sleeps

    def baseline_events(self):
        return [
            ("sha", "/srv/bin/candidate", CANDIDATE_SHA),
            ("sha", "/srv/bin/rollback", ROLLBACK_SHA),
            ("sha", "/srv/bin/semon", ROLLBACK_SHA),
            ("show", RECEIVE, "Environment"),
            ("show", PUSH, "ActiveState"),
            *(("probe", path) for path in BASELINE),
        ]

    def test_baseline_failure_aborts_before_swap_or_restart(self):
        status, events, _, errors, _ = self.run_cutover(
            fail_phase="baseline", fail_path=deploy.COMMUNICATION,
        )
        self.assertEqual(status, 1)
        self.assertEqual(events, self.baseline_events()[:-1])
        self.assertIn("Pre-swap checks failed", errors)
        self.assertIn("HTTP 500", errors)

    def test_exact_split_restart_and_verification_order(self):
        status, events, output, errors, sleeps = self.run_cutover()
        state_props = "ActiveState,SubState,NRestarts,MainPID"
        self.assertEqual(status, 0)
        self.assertEqual(errors, "")
        self.assertEqual(events, [
            *self.baseline_events(),
            ("swap", "candidate", CANDIDATE_SHA),
            ("restart", RECEIVE),
            *(("probe", path) for path in RECEIVE_SUITE),
            ("restart", DAEMON),
            ("show", RECEIVE, state_props),
            ("sha", "/proc/101/exe", CANDIDATE_SHA),
            ("show", DAEMON, state_props),
            ("sha", "/proc/102/exe", CANDIDATE_SHA),
            ("show", PUSH, "ActiveState"),
            *([("journal", DAEMON, "@123456")] * 4),
            ("probe", deploy.SPEND),
            ("probe", deploy.SPEND),
            ("show", RECEIVE, "NRestarts"),
            ("show", DAEMON, "NRestarts"),
        ])
        self.assertEqual(sleeps, [3, 2, 2, 2])
        self.assertIn('"cache_unknown_band": true', output)
        self.assertIn('"matched_lane": {"exact_usd": 12, "matched": true}', output)
        self.assertIn('Tasks {"lane_count": 1}', output)
        self.assertIn('Communication {"lane_count": 1, "chiefThreadId_present": true}', output)
        self.assertNotIn("example detail", output)
        self.assertNotIn("example-thread", output)

    def assert_verified_rollback(self, status, events, errors, *, daemon=False):
        self.assertEqual(status, 1)
        expected = [("swap", "rollback", ROLLBACK_SHA), ("restart", RECEIVE)]
        if daemon:
            expected.append(("restart", DAEMON))
        expected.extend([
            ("probe", deploy.CHECKPOINTS),
            ("probe", deploy.SPEND),
            ("show", RECEIVE, "NRestarts"),
            ("show", DAEMON, "NRestarts"),
        ])
        self.assertEqual(events[-len(expected):], expected)
        report = json.loads(errors.splitlines()[-1])
        self.assertEqual(report["rollback"], "verified")
        return report["failure"]

    def test_receive_failure_rolls_back_without_restarting_daemon(self):
        status, events, _, errors, _ = self.run_cutover(
            fail_phase="receive", fail_path=deploy.SPEND,
        )
        failure = self.assert_verified_rollback(status, events, errors)
        self.assertIn("HTTP 500", failure)
        self.assertNotIn(("restart", DAEMON), events)

    def test_missing_dated_lane_triggers_rollback(self):
        status, events, _, errors, _ = self.run_cutover(dated_lane="another-example")
        failure = self.assert_verified_rollback(status, events, errors)
        self.assertIn("required lane is missing", failure)
        self.assertNotIn(("restart", DAEMON), events)

    def test_final_spend_failure_rolls_back_both_units(self):
        status, events, _, errors, _ = self.run_cutover(
            fail_phase="daemon", fail_path=deploy.SPEND,
        )
        failure = self.assert_verified_rollback(status, events, errors, daemon=True)
        self.assertIn("HTTP 500", failure)
        self.assertEqual(events.count(("restart", DAEMON)), 2)
        self.assertIn(("journal", DAEMON, "@123456"), events)

    def test_sweep_timeout_allows_final_spend(self):
        status, events, output, _, _ = self.run_cutover(journal_counts=())
        self.assertEqual(status, 0)
        self.assertIn("Startup sweep timed out after 90 s", output)
        self.assertEqual(events[-4:-2], [("probe", deploy.SPEND)] * 2)


class SwapTests(unittest.TestCase):
    def test_swap_copies_chmods_and_verifies_before_atomic_replace(self):
        binary = Path("/srv/bin/semon")
        candidate = Path("/srv/bin/candidate")
        stage = Path("/srv/bin/semon.next")
        monitor = Mock()
        with (
            patch.object(Path, "open", monitor.open),
            patch.object(Path, "chmod", monitor.chmod),
            patch.object(Path, "unlink", monitor.unlink),
            patch.object(deploy.shutil, "copyfileobj", monitor.copy),
            patch.object(deploy, "verify_sha", monitor.sha),
            patch.object(deploy.os, "replace", monitor.replace),
        ):
            target = contextlib.nullcontext()
            original = contextlib.nullcontext()
            monitor.open.side_effect = [target, original]
            deploy.swap(candidate, binary, CANDIDATE_SHA)

        self.assertEqual(monitor.mock_calls, [
            call.open("xb"),
            call.open("rb"),
            call.copy(None, None),
            call.chmod(0o755),
            call.sha(stage, CANDIDATE_SHA, "staged binary"),
            call.replace(stage, binary),
            call.sha(binary, CANDIDATE_SHA, "installed binary"),
        ])

    def test_failed_staged_checksum_removes_stage_without_replacing_binary(self):
        binary = Path("/srv/bin/semon")
        source = Path("/srv/bin/candidate")
        with (
            patch.object(Path, "open", side_effect=[io.BytesIO(), io.BytesIO()]),
            patch.object(Path, "chmod"),
            patch.object(Path, "unlink") as unlink,
            patch.object(deploy.os, "replace") as replace,
            patch.object(deploy, "verify_sha", side_effect=deploy.DeployError("bad stage")),
        ):
            with self.assertRaisesRegex(deploy.DeployError, "bad stage"):
                deploy.swap(source, binary, CANDIDATE_SHA)
        unlink.assert_called_once_with(missing_ok=True)
        replace.assert_not_called()


if __name__ == "__main__":
    unittest.main()
