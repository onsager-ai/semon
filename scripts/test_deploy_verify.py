import contextlib
import datetime
import io
import json
import subprocess
import unittest
from email.message import Message
from pathlib import Path
from urllib.error import HTTPError, URLError
from unittest.mock import Mock, call, patch

from scripts import deploy_verify as deploy


BASE = "https://host.ts.net"
TOKEN = "example-bearer"
CANDIDATE_SHA = "a" * 64
ROLLBACK_SHA = "b" * 64
INVOCATION_ID = "c" * 32
RECEIVE = "semon-receive.service"
DAEMON = "semon-materialize-daemon.service"
PUSH = "semon-push.service"
RANGE = "/api/analytics/spend?range=7d&tz=Asia%2FShanghai"
DATED = "/api/analytics/spend?date=2026-01-02&tz=UTC"
BASELINE = [
    deploy.CHECKPOINTS, deploy.SPEND, RANGE,
]
RECEIVE_SUITE = [
    deploy.SPEND, deploy.CHECKPOINTS,
    *(deploy.SPEND + suffix for suffix, _ in deploy.CANONICAL_SPEND),
    RANGE, DATED,
    deploy.TASKS, deploy.COMMUNICATION, deploy.CHECKPOINTS, deploy.PILOT_ATTEMPTS,
]


def http_error(status, body):
    return HTTPError(BASE, status, "Example failure", {}, io.BytesIO(body))


def response(value, *, headers=()):
    result = io.BytesIO(json.dumps(value).encode())
    result.code = 200
    result.headers = Message()
    for name, value in headers:
        result.headers[name] = value
    return result


def spend_response(canonical=None):
    today = datetime.datetime(2026, 1, 3, tzinfo=datetime.timezone.utc)
    day = datetime.timedelta(days=1)
    as_of = today + datetime.timedelta(hours=1)

    def utc(value):
        return value.isoformat().replace("+00:00", "Z")

    def window(kind, start, end):
        return {"kind": kind, "tz": "UTC", "start": utc(start), "end": utc(end),
                "as_of": utc(as_of)}

    days = {"today": 1, "7d": 7, "30d": 30, None: 1}[canonical]
    report = {
        "schema": "semon-analytics-spend/v2",
        "served_from": "published_snapshot" if canonical else "live_query",
        "as_of": utc(as_of), "generated_at_utc": utc(as_of),
        "evaluated_at": utc(as_of), "generated_at": utc(as_of),
        "snapshot_age_seconds": 5, "stale_after_seconds": 900, "stale": False,
        "overlay_as_of": None, "overlay_reason": "refreshing",
        "totals": {
            "today": {"window": window("calendar", today, as_of)},
            "prev_7d": {"window": window("calendar", today - 7 * day, today)},
            "same_time_yesterday": {"window": window("calendar", today - day, as_of - day)},
            **{key: {"window": window("rolling", as_of - days * day, as_of)}
               for key, days in (("24h", 1), ("7d", 7), ("30d", 30))},
        },
        "window": {
            **window("calendar", today - (days - 1) * day, as_of),
            "range": canonical, "granularity": "hour" if days == 1 else "day",
        },
    }
    if canonical:
        report["refresh_interval_seconds"] = 300
    return report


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
        for host in ("localhost", "127.0.0.1", "[::1]", "node.example.ts.net",
                     "node.example.TS.NET.", "example.org"):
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
                body = probe(deploy.SPEND, timeout_secs=9, transient_retry_delay_secs=5,
                             max_transient_retries=2)
            self.assertEqual(json.loads(body), {"ok": True})
            self.assertEqual(clock.sleeps, [5, 5])
            self.assertEqual([entry.kwargs for entry in probe.opener.open.call_args_list],
                             [{"timeout": 9}] * 3)
            self.assertEqual(output.getvalue().count("HTTP 503"), 2)
            request = probe.opener.open.call_args.args[0]
            self.assertEqual(request.get_header("Authorization"), f"Bearer {TOKEN}")
            self.assertNotIn(TOKEN, output.getvalue())

    def test_transient_503_exhausts_explicit_two_retry_budget(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [
                http_error(503, b'{"error":{"detail":"snapshot"}}') for _ in range(3)
            ]
            with contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(deploy.ProbeError, "HTTP 503"):
                    probe(deploy.SPEND, max_transient_retries=2)
            self.assertEqual(probe.opener.open.call_count, 3)
            self.assertEqual(clock.sleeps, [3, 3])

    def test_other_http_errors_fail_immediately_and_bound_redacted_snippet(self):
        for status in (302, 400, 403, 500, 502, 503, 504):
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

    def test_readiness_retries_startup_errors_until_checkpoints_succeeds(self):
        clock = Clock()
        sleeper = Mock(side_effect=clock.sleep)
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [
                URLError(ConnectionRefusedError("refused")),
                ConnectionResetError("reset"),
                http_error(502, b"Bad Gateway"),
                http_error(504, b"Gateway Timeout"),
                response({}),
            ]
            with contextlib.redirect_stdout(io.StringIO()):
                deploy.wait_ready(probe, ready_timeout=5, probe_timeout=3, sleep_fn=sleeper)
            self.assertEqual(sleeper.call_args_list, [call(1)] * 4)
            requests = probe.opener.open.call_args_list
            self.assertEqual([entry.args[0].full_url for entry in requests],
                             [BASE + deploy.CHECKPOINTS] * 5)
            self.assertEqual([entry.kwargs["timeout"] for entry in requests], [3, 3, 3, 2, 1])

    def test_readiness_stops_at_deadline_on_startup_errors(self):
        for status in (None, 502, 504):
            clock = Clock()
            with (
                self.subTest(status=status),
                patch.object(deploy, "build_opener"),
                patch.object(deploy, "time", clock),
            ):
                probe = deploy.HttpProbe(BASE, TOKEN)
                probe.opener.open.side_effect = [
                    http_error(status, b"Gateway failure") if status is not None
                    else ConnectionRefusedError("refused")
                    for _ in range(3)
                ]
                with self.assertRaises(deploy.ProbeError) as failure:
                    deploy.wait_ready(probe, ready_timeout=3, probe_timeout=30)
                self.assertEqual(failure.exception.status, status)
                self.assertEqual(clock.sleeps, [1, 1])
                self.assertEqual([entry.kwargs["timeout"]
                                  for entry in probe.opener.open.call_args_list], [3, 2, 1])

    def test_readiness_polls_until_worker_is_ready(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [
                response({"queryWorkerReady": False}),
                response({"queryWorkerReady": False}),
                response({"queryWorkerReady": True}),
            ]
            with contextlib.redirect_stdout(io.StringIO()):
                deploy.wait_ready(probe, ready_timeout=1, probe_timeout=30, worker_ready_timeout=5)
            self.assertEqual(clock.sleeps, [1, 1])
            self.assertEqual([entry.kwargs["timeout"]
                              for entry in probe.opener.open.call_args_list], [1, 4, 3])

    def test_readiness_stops_at_worker_ready_deadline(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = lambda *a, **k: response({"queryWorkerReady": False})
            with contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(deploy.ProbeError, "query worker not ready after 3 s"):
                    deploy.wait_ready(probe, ready_timeout=1, probe_timeout=30,
                                      worker_ready_timeout=3)
            self.assertEqual(clock.sleeps, [1, 1, 1])
            self.assertEqual([entry.kwargs["timeout"]
                              for entry in probe.opener.open.call_args_list], [1, 2, 1])

    def test_readiness_requires_a_boolean_when_worker_status_is_present(self):
        probe = Mock(return_value=b'{"queryWorkerReady": "true"}')
        with self.assertRaisesRegex(deploy.ProbeError, "queryWorkerReady must be a boolean"):
            deploy.wait_ready(probe, ready_timeout=1, probe_timeout=30)
        probe.assert_called_once()

    def test_readiness_fails_immediately_on_other_http_errors(self):
        for status, detail in ((302, "Redirect"), (401, "Unauthorized"), (403, "Forbidden"),
                               (500, "Internal Server Error"),
                               (503, "store_busy"), (503, "query_timeout")):
            clock = Clock()
            with (
                self.subTest(status=status, detail=detail),
                patch.object(deploy, "build_opener"),
                patch.object(deploy, "time", clock),
            ):
                probe = deploy.HttpProbe(BASE, TOKEN)
                body = json.dumps({"error": {"detail": detail}}).encode()
                probe.opener.open.side_effect = http_error(status, body)
                with self.assertRaisesRegex(deploy.ProbeError, rf"HTTP {status}.*{detail}"):
                    deploy.wait_ready(probe, ready_timeout=10, probe_timeout=30)
                self.assertEqual(clock.sleeps, [])
                probe.opener.open.assert_called_once()


class SpendTests(unittest.TestCase):
    def test_published_headers_and_bounds_are_required(self):
        with patch.object(deploy, "build_opener"):
            probe = deploy.HttpProbe(BASE, TOKEN)
            body = spend_response("today")
            probe.opener.open.return_value = response(body)
            with self.assertRaisesRegex(deploy.ProbeError, "expected Cache-Control"):
                deploy.verify_spend(probe, deploy.SPEND, 1, "today")

            probe.opener.open.return_value = response(
                body, headers=[("Cache-Control", "no-store")] * 2,
            )
            with self.assertRaisesRegex(deploy.ProbeError, "expected Cache-Control"):
                probe(deploy.SPEND, timeout_secs=1, cache_control="no-store")

            body["window"]["end"] = "2026-01-04T00:00:00Z"
            probe.opener.open.return_value = response(
                body, headers=[("Cache-Control", "max-age=300")],
            )
            with self.assertRaisesRegex(deploy.DeployError, "incorrect declared bounds"):
                deploy.verify_spend(probe, deploy.SPEND, 1, "today")

    def test_live_path_and_freshness_are_validated(self):
        body = spend_response("7d")
        probe = Mock(return_value=json.dumps(body).encode())
        with self.assertRaisesRegex(deploy.DeployError, "served_from=live_query"):
            deploy.verify_spend(probe, RANGE, 5)
        body["served_from"] = "live_query"
        body["snapshot_age_seconds"] = 901
        probe.return_value = json.dumps(body).encode()
        with self.assertRaisesRegex(deploy.DeployError, "stale fields"):
            deploy.verify_spend(probe, RANGE, 5)


class ContextAlertsTests(unittest.TestCase):
    def fixture(self, window="24h"):
        directory = Path(__file__).resolve().parents[1] / "docs/reference/fixtures/context-alerts-v1"
        return json.loads((directory / f"{window}-utc.json").read_text())["payload"]

    def test_optional_probes_cover_cold_read_and_canonical_and_live_forms(self):
        calls = []

        def probe(path, **options):
            calls.append((path, options))
            if path == deploy.CHECKPOINTS:
                return b'{"queryWorkerReady":true}'
            if options.get("expected_status") == 403:
                return b""
            payload = self.fixture("7d" if path.endswith("7d") else "24h")
            if path.endswith("limit=100"):
                payload["served_from"] = "live_query"
            return json.dumps(payload).encode()

        deploy.wait_ready(probe, 5, 5, cold_context_alerts_timeout=1)
        self.assertEqual([path for path, _ in calls], [deploy.CONTEXT_ALERTS, deploy.CHECKPOINTS])
        self.assertEqual(calls[0][1]["timeout_secs"], 1)
        calls.clear()
        deploy.verify_context_alert_routes(probe, 5)
        self.assertEqual(calls, [
            (deploy.CONTEXT_ALERTS, {"timeout_secs": 5, "cache_control": "max-age=300"}),
            (deploy.CONTEXT_ALERTS + "?window=24h", {"timeout_secs": 5, "cache_control": "max-age=300"}),
            (deploy.CONTEXT_ALERTS + "?window=7d", {"timeout_secs": 5, "cache_control": "max-age=300"}),
            (deploy.CONTEXT_ALERTS, {"timeout_secs": 5, "expected_status": 403, "bearer": False}),
            (deploy.CONTEXT_ALERTS + "?t=invalid", {"timeout_secs": 5, "expected_status": 403}),
            (deploy.CONTEXT_ALERTS + "?limit=100", {"timeout_secs": 5, "cache_control": "no-store"}),
        ])

    def test_rejects_stale_fallback_and_wrong_window(self):
        report = self.fixture()
        report["stale"] = True
        probe = Mock(return_value=json.dumps(report).encode())
        with self.assertRaisesRegex(deploy.DeployError, "stale or has invalid freshness"):
            deploy.verify_context_alerts(probe, deploy.CONTEXT_ALERTS, 1, "24h")
        report["stale"] = False
        report["window"]["end"] = report["evaluated_at"]
        probe.return_value = json.dumps(report).encode()
        with self.assertRaisesRegex(deploy.DeployError, "incorrect declared bounds"):
            deploy.verify_context_alerts(probe, deploy.CONTEXT_ALERTS, 1, "24h")

    def test_anonymous_probe_omits_authorization(self):
        with patch.object(deploy, "build_opener"):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = http_error(403, b"{}")
            probe(deploy.CONTEXT_ALERTS, expected_status=403, bearer=False)
            self.assertIsNone(probe.opener.open.call_args.args[0].get_header("Authorization"))


class RunningBinaryTests(unittest.TestCase):
    def test_rejects_invalid_executable_path_or_checksum(self):
        binary = Path("/srv/bin/semon")
        properties = {
            "ActiveState": "active", "SubState": "running", "NRestarts": "0", "MainPID": "101",
        }
        for target, error in (
            ("/srv/bin/semon (deleted)", "executable is"),
            ("/srv/bin/other", "executable is"),
            (str(binary), "SHA-256 mismatch"),
        ):
            with (
                self.subTest(target=target),
                patch.object(deploy, "unit_properties", return_value=properties),
                patch.object(deploy.os.path, "realpath", return_value=str(binary)),
                patch.object(deploy.os, "readlink", return_value=target),
                patch.object(deploy, "digest", return_value=ROLLBACK_SHA) as digest,
            ):
                with self.assertRaisesRegex(deploy.DeployError, error):
                    deploy.verify_running_binary(RECEIVE, binary, CANDIDATE_SHA)
                if target == str(binary):
                    digest.assert_called_once_with(Path("/proc/101/exe"))
                else:
                    digest.assert_not_called()


class CutoverTests(unittest.TestCase):
    def run_cutover(self, *, fail_phase=None, fail_path=None, journal_counts=(1, 1, 1, 1),
                    dated_lane="example-lane", invocation_id=INVOCATION_ID, bad_stage=False,
                    bad_rollback_sha=False, final_substate="running",
                    failures=((500, b'{"error":{"detail":"example failure"}}'),)):
        events = []
        phase = "baseline"
        failures = iter(failures)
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
            if bad_stage and label == "staged binary":
                raise deploy.DeployError("staged binary SHA-256 mismatch")
            events.append(("sha", str(path), expected))
            if bad_rollback_sha and phase == "rollback" and path == Path("/proc/101/exe"):
                raise deploy.DeployError("rollback executable SHA-256 mismatch")

        def swap(source, binary, expected, *, before_replace=None):
            nonlocal phase
            if before_replace is not None:
                before_replace()
            phase = "receive" if source.name == "candidate" else "rollback"
            events.append(("swap", source.name, expected))

        def request(req, *, timeout):
            path = req.full_url.removeprefix(BASE)
            events.append(("probe", path))
            self.assertEqual(req.get_header("Authorization"), f"Bearer {TOKEN}")
            if phase == fail_phase and path == fail_path:
                failure = next(failures, None)
                if failure is not None:
                    if isinstance(failure, BaseException):
                        raise failure
                    raise http_error(*failure)
            if path == deploy.PILOT_ATTEMPTS:
                raise http_error(404, b"")
            if phase == "baseline" and path == deploy.CHECKPOINTS:
                return response({"queryWorkerReady": False})
            if path == deploy.TASKS:
                return response({"byLane": [{"lane": "example-lane"}]})
            if path == deploy.COMMUNICATION:
                return response({
                    "byLaneDay": [{"lane": "example-lane"}] * 2,
                    "sources": {"chiefThreadId": "example-thread"},
                })
            if path == DATED:
                return response({
                    **spend_response(),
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
            if path == RANGE:
                return response(spend_response())
            canonical = dict(deploy.CANONICAL_SPEND).get(path.removeprefix(deploy.SPEND))
            if path.startswith(deploy.SPEND) and canonical:
                return response(spend_response(canonical), headers=[("Cache-Control", "max-age=300")])
            return response({})

        def command(argv, **kwargs):
            nonlocal phase
            if argv[0] == "journalctl":
                events.append(("journal", argv[3], *argv[4:-1]))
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
                elif props == "InvocationID":
                    data = f"InvocationID={invocation_id}\n"
                elif props == "ActiveState,SubState,NRestarts":
                    data = f"ActiveState=active\nSubState={final_substate}\nNRestarts=0\n"
                else:
                    untouched = unit == DAEMON and ("restart", DAEMON) not in events
                    properties = {
                        "ActiveState": "active", "SubState": "running",
                        "NRestarts": "4" if untouched else "0",
                        "MainPID": "101" if unit == RECEIVE else "102",
                    }
                    data = "".join(f"{key}={properties[key]}\n" for key in props.split(","))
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
            if bad_stage:
                replace(Path, "open", side_effect=[io.BytesIO(), io.BytesIO()])
                replace(Path, "chmod")
                unlink = replace(Path, "unlink")
                replace_binary = replace(deploy.os, "replace")
                rollback = replace(deploy, "rollback")
            else:
                replace(deploy, "swap", side_effect=swap)
            replace(deploy.subprocess, "run", side_effect=command)
            output = stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
            errors = stack.enter_context(contextlib.redirect_stderr(io.StringIO()))
            status = deploy.main(args)
            if bad_stage:
                unlink.assert_called_once_with(missing_ok=True)
                replace_binary.assert_not_called()
                rollback.assert_not_called()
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
            fail_phase="baseline", fail_path=deploy.CHECKPOINTS,
        )
        self.assertEqual(status, 1)
        self.assertEqual(events, self.baseline_events()[:6])
        self.assertIn("Pre-swap checks failed", errors)
        self.assertIn("HTTP 500", errors)

    def test_baseline_checkpoint_non_200_fails_before_swap(self):
        for failure in ((503, b'{"error":{"detail":"store_busy"}}'),
                        (500, b'{"error":{"detail":"unavailable"}}')):
            with self.subTest(failure=failure):
                status, events, _, errors, sleeps = self.run_cutover(
                    fail_phase="baseline", fail_path=deploy.CHECKPOINTS,
                    failures=(failure,),
                )
                self.assertEqual(status, 1)
                self.assertEqual(events, self.baseline_events()[:6])
                self.assertIn("Pre-swap checks failed", errors)
                self.assertEqual(sleeps, [])

    def test_baseline_checkpoint_transport_error_fails_before_swap(self):
        status, events, _, errors, sleeps = self.run_cutover(
            fail_phase="baseline", fail_path=deploy.CHECKPOINTS,
            failures=(URLError(ConnectionRefusedError("refused")),),
        )
        self.assertEqual(status, 1)
        self.assertEqual(events, self.baseline_events()[:6])
        self.assertIn("request failed", errors)
        self.assertEqual(sleeps, [])

    def test_baseline_spend_failures_are_informational_and_swap_proceeds(self):
        for fail_path, failure in (
            (deploy.SPEND, (503, b'{"error":{"detail":"store_busy"}}')),
            (RANGE, (503, b'{"error":{"detail":"query_timeout"}}')),
            (deploy.SPEND, URLError(ConnectionRefusedError("refused"))),
            (RANGE, URLError(ConnectionResetError("reset"))),
        ):
            with self.subTest(path=fail_path, failure=failure):
                status, events, output, errors, sleeps = self.run_cutover(
                    fail_phase="baseline", fail_path=fail_path, failures=(failure,),
                )
                self.assertEqual(status, 0)
                self.assertEqual(errors, "")
                self.assertIn("Informational baseline:", output)
                self.assertIn(f"GET {fail_path}", output)
                self.assertRegex(output, r"(?:HTTP 503|request failed) in [0-9]+ ms")
                self.assertIn(("swap", "candidate", CANDIDATE_SHA), events)
                self.assertEqual(sleeps, [3, 2, 2, 2])

    def test_staged_checksum_failure_exits_without_rollback_or_restart(self):
        status, events, _, errors, _ = self.run_cutover(bad_stage=True)
        self.assertEqual(status, 1)
        self.assertEqual(events, self.baseline_events())
        self.assertIn("staged binary SHA-256 mismatch", errors)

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
            ("show", DAEMON, "InvocationID"),
            ("show", RECEIVE, state_props),
            ("sha", "/proc/101/exe", CANDIDATE_SHA),
            ("show", DAEMON, state_props),
            ("sha", "/proc/102/exe", CANDIDATE_SHA),
            ("show", PUSH, "ActiveState"),
            *([("journal", DAEMON, f"_SYSTEMD_INVOCATION_ID={INVOCATION_ID}")] * 4),
            ("probe", deploy.SPEND),
            ("probe", deploy.SPEND),
            ("show", RECEIVE, "ActiveState,SubState,NRestarts"),
            ("show", DAEMON, "ActiveState,SubState,NRestarts"),
        ])
        self.assertEqual(sleeps, [3, 2, 2, 2])
        self.assertIn('"cache_unknown_band": true', output)
        self.assertIn('"matched_lane": {"exact_usd": 12, "matched": true}', output)
        self.assertIn('Tasks {"lane_count": 1}', output)
        self.assertIn('Communication {"lane_count": 1, "chiefThreadId_present": true}', output)
        self.assertNotIn("example detail", output)
        self.assertNotIn("example-thread", output)

    def test_receive_startup_retries_before_verification(self):
        status, events, _, errors, sleeps = self.run_cutover(
            fail_phase="receive", fail_path=deploy.CHECKPOINTS,
            failures=(ConnectionRefusedError("refused"), (502, b"Bad Gateway")),
        )
        self.assertEqual(status, 0)
        self.assertEqual(errors, "")
        restart = events.index(("restart", RECEIVE))
        self.assertEqual(events[restart + 1:restart + 6], [
            ("probe", deploy.SPEND),
            *(("probe", deploy.CHECKPOINTS) for _ in range(3)),
            ("probe", deploy.SPEND),
        ])
        self.assertEqual(sleeps, [1, 1, 3, 2, 2, 2])

    def assert_verified_rollback(self, status, events, errors, *, daemon=False):
        self.assertEqual(status, 1)
        state_props = "ActiveState,SubState,NRestarts,MainPID"
        expected = [("swap", "rollback", ROLLBACK_SHA), ("restart", RECEIVE)]
        if daemon:
            expected.append(("restart", DAEMON))
        expected.extend([
            ("probe", deploy.CHECKPOINTS),
            ("probe", deploy.SPEND),
            ("show", RECEIVE, state_props),
            ("sha", "/proc/101/exe", ROLLBACK_SHA),
        ])
        if daemon:
            expected.extend([
                ("show", DAEMON, state_props),
                ("sha", "/proc/102/exe", ROLLBACK_SHA),
            ])
        else:
            expected.append(("show", DAEMON, "ActiveState,SubState"))
        self.assertEqual(events[-len(expected):], expected)
        report = json.loads(errors.splitlines()[-1])
        self.assertEqual(report["rollback"], "verified")
        return report["failure"]

    def test_receive_failure_rolls_back_with_existing_daemon_restarts(self):
        status, events, _, errors, _ = self.run_cutover(
            fail_phase="receive", fail_path=deploy.SPEND,
        )
        failure = self.assert_verified_rollback(status, events, errors)
        self.assertIn("HTTP 500", failure)
        self.assertNotIn(("restart", DAEMON), events)

    def test_post_swap_store_busy_rolls_back_without_retrying(self):
        status, events, _, errors, sleeps = self.run_cutover(
            fail_phase="receive", fail_path=deploy.SPEND,
            failures=((503, b'{"error":{"detail":"store_busy"}}'),),
        )
        failure = self.assert_verified_rollback(status, events, errors)
        next_event = events.index(("probe", deploy.SPEND), len(self.baseline_events())) + 1
        self.assertEqual(events[next_event], ("swap", "rollback", ROLLBACK_SHA))
        self.assertEqual(sleeps, [])
        self.assertIn("store_busy", failure)

    def test_post_swap_query_timeout_on_tasks_rolls_back_without_retrying(self):
        status, events, _, errors, sleeps = self.run_cutover(
            fail_phase="receive", fail_path=deploy.TASKS,
            failures=((503, b'{"error":{"detail":"query_timeout"}}'),),
        )
        failure = self.assert_verified_rollback(status, events, errors)
        self.assertEqual(sleeps, [])
        self.assertIn("query_timeout", failure)
        task_probe = events.index(("probe", deploy.TASKS), len(self.baseline_events()))
        self.assertEqual(events[task_probe + 1], ("swap", "rollback", ROLLBACK_SHA))

    def test_missing_dated_lane_triggers_rollback(self):
        status, events, _, errors, _ = self.run_cutover(dated_lane="another-example")
        failure = self.assert_verified_rollback(status, events, errors)
        self.assertIn("required lane is missing", failure)
        self.assertNotIn(("restart", DAEMON), events)

    def test_final_spend_failure_rolls_back_both_units(self):
        status, events, _, errors, sleeps = self.run_cutover(
            fail_phase="daemon", fail_path=deploy.SPEND,
            failures=((503, b'{"error":{"detail":"store"}}'),),
        )
        failure = self.assert_verified_rollback(status, events, errors, daemon=True)
        self.assertIn("HTTP 503", failure)
        self.assertEqual(events.count(("restart", DAEMON)), 2)
        self.assertIn(("journal", DAEMON, f"_SYSTEMD_INVOCATION_ID={INVOCATION_ID}"), events)
        self.assertEqual(sleeps, [3, 2, 2, 2, 3])

    def test_rollback_checkpoint_gateway_error_fails_without_retrying(self):
        status, events, _, errors, sleeps = self.run_cutover(
            dated_lane="another-example", fail_phase="rollback", fail_path=deploy.CHECKPOINTS,
            failures=((502, b"Bad Gateway"),),
        )
        self.assertEqual(status, 1)
        report = json.loads(errors.splitlines()[-1])
        self.assertEqual(report["rollback"], "failed")
        self.assertIn("HTTP 502", report["rollback_failure"])
        rollback = events.index(("swap", "rollback", ROLLBACK_SHA))
        self.assertEqual([event for event in events[rollback:] if event[0] == "probe"],
                         [("probe", deploy.CHECKPOINTS)])
        self.assertEqual(sleeps, [])

    def test_rollback_reports_failed_when_restarted_binary_has_wrong_checksum(self):
        status, _, _, errors, _ = self.run_cutover(
            fail_phase="receive", fail_path=deploy.SPEND, bad_rollback_sha=True,
        )
        self.assertEqual(status, 1)
        report = json.loads(errors.splitlines()[-1])
        self.assertEqual(report["rollback"], "failed")
        self.assertIn("rollback executable SHA-256 mismatch", report["rollback_failure"])

    def test_final_state_check_rolls_back_when_service_stops_without_restarting(self):
        status, events, _, errors, _ = self.run_cutover(final_substate="dead")
        failure = self.assert_verified_rollback(status, events, errors, daemon=True)
        self.assertIn("expected active/running, got 'active'/'dead'", failure)

    def test_sweep_without_invocation_id_uses_restart_epoch(self):
        status, events, _, _, _ = self.run_cutover(invocation_id="")
        self.assertEqual(status, 0)
        self.assertIn(("journal", DAEMON, "--since", "@123456"), events)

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
            target = io.BytesIO()
            original = io.BytesIO(b"candidate")
            monitor.open.side_effect = [target, original]
            deploy.swap(candidate, binary, CANDIDATE_SHA, before_replace=monitor.mark_replaced)

        self.assertEqual(monitor.mock_calls, [
            call.open("xb"),
            call.open("rb"),
            call.copy(original, target),
            call.chmod(0o755),
            call.sha(stage, CANDIDATE_SHA, "staged binary"),
            call.mark_replaced(),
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
