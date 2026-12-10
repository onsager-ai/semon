import contextlib
import datetime
import io
import json
import subprocess
import tempfile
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
    deploy.CHECKPOINTS, deploy.SPEND,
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
                response({"queryWorkerReady": True}),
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

    def test_readiness_waits_for_worker_before_cold_spend(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)

            remaining = iter([
                (0, response({"queryWorkerReady": True})),
                (0.025, response(spend_response("today"), headers=[("Cache-Control", "max-age=300")])),
            ])

            def open_response(req, *, timeout):
                elapsed, result = next(remaining)
                clock.now += elapsed
                if isinstance(result, HTTPError):
                    raise result
                return result

            probe.opener.open.side_effect = open_response
            with contextlib.redirect_stdout(io.StringIO()):
                cold_ms, cold_cpu_ms = deploy.wait_ready(
                    probe, ready_timeout=5, probe_timeout=3,
                    cold_spend_timeout=1, cold_spend_budget_ms=100,
                )
        self.assertAlmostEqual(cold_ms, 25)
        self.assertIsNone(cold_cpu_ms)
        self.assertEqual(clock.sleeps, [])
        self.assertEqual([entry.args[0].full_url for entry in probe.opener.open.call_args_list],
                         [BASE + path for path in (deploy.CHECKPOINTS, deploy.SPEND)])

    def test_worker_boot_may_exceed_ready_timeout_before_cold_spend(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            results = iter([
                (0, response({"queryWorkerReady": False})),
                (3, response({"queryWorkerReady": False})),
                (0, response({"queryWorkerReady": True})),
                (0, response(spend_response("today"), headers=[("Cache-Control", "max-age=300")])),
            ])

            def open_response(req, *, timeout):
                elapsed, result = next(results)
                clock.now += elapsed
                if req.full_url.endswith(deploy.SPEND):
                    self.assertEqual(timeout, 30)
                return result

            probe.opener.open.side_effect = open_response
            with contextlib.redirect_stdout(io.StringIO()):
                deploy.wait_ready(probe, ready_timeout=2, probe_timeout=30,
                                  worker_ready_timeout=10, cold_spend_timeout=30)
            self.assertEqual([entry.kwargs["timeout"] for entry in probe.opener.open.call_args_list],
                             [2, 9, 5, 30])

    def test_no_spend_budgets_uses_full_probe_timeout_for_cold_read(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [response({"queryWorkerReady": True}),
                                             response(spend_response("today"), headers=[("Cache-Control", "max-age=300")])]
            with contextlib.redirect_stdout(io.StringIO()):
                deploy.wait_ready(probe, ready_timeout=2, probe_timeout=30,
                                  cold_spend_timeout=30)
            self.assertEqual([entry.kwargs["timeout"] for entry in probe.opener.open.call_args_list],
                             [2, 30])

    def test_readiness_fails_fast_on_slow_cold_spend_timeout(self):
        clock = Clock()

        calls = iter([b'{"queryWorkerReady":true}', None])

        def probe(*args, **kwargs):
            if next(calls) is not None:
                return b'{"queryWorkerReady":true}'
            clock.now += 1
            raise deploy.ProbeError("timed out")

        with patch.object(deploy, "time", clock):
            with self.assertRaisesRegex(deploy.ProbeError, "timed out"):
                deploy.wait_ready(Mock(side_effect=probe), ready_timeout=5, probe_timeout=3,
                                  cold_spend_timeout=1, cold_spend_budget_ms=100)
        self.assertEqual(clock.sleeps, [])

    def test_cold_context_alert_latency_is_excluded_from_cold_spend_budget(self):
        clock = Clock()
        cpu_usec = 1000

        def verify_context(*args, **kwargs):
            nonlocal cpu_usec
            clock.now += 0.150
            cpu_usec += 8000

        def verify_cold_spend(*args, **kwargs):
            nonlocal cpu_usec
            clock.now += 0.020
            cpu_usec += 3200

        with patch.object(deploy, "time", clock), \
                patch.object(deploy, "read_cpu_usage_usec", side_effect=lambda _: cpu_usec), \
                patch.object(deploy, "verify_context_alerts", side_effect=verify_context), \
                patch.object(deploy, "verify_spend", side_effect=verify_cold_spend):
            cold_ms, cold_cpu_ms = deploy.wait_ready(
                Mock(return_value=b'{"queryWorkerReady":true}'), ready_timeout=5, probe_timeout=3,
                cold_context_alerts_timeout=1, cold_spend_timeout=1,
                cold_spend_budget_ms=100, cpu_stat=Path("cpu.stat"),
            )

        self.assertAlmostEqual(cold_ms, 20)
        self.assertAlmostEqual(cold_cpu_ms, 3.2)

    def test_cold_context_alert_timeout_is_unclamped_after_worker_ready(self):
        clock = Clock()
        context_calls = 0

        def verify_context(*args, **kwargs):
            nonlocal context_calls
            context_calls += 1
            clock.now += 10
            self.assertNotIn("deadline", kwargs)

        def verify_cold_spend(*args, **kwargs):
            clock.now += 0.020

        with patch.object(deploy, "time", clock), \
                patch.object(deploy, "verify_context_alerts", side_effect=verify_context), \
                patch.object(deploy, "verify_spend", side_effect=verify_cold_spend):
            cold_ms, _ = deploy.wait_ready(
                Mock(return_value=b'{"queryWorkerReady":true}'), ready_timeout=5, probe_timeout=3,
                cold_context_alerts_timeout=1, cold_spend_timeout=1,
                cold_spend_budget_ms=100,
            )

        self.assertEqual(context_calls, 1)
        self.assertEqual(clock.sleeps, [])
        self.assertAlmostEqual(cold_ms, 20)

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

    def test_readiness_checks_worker_before_the_single_cold_spend_probe(self):
        clock = Clock()
        with patch.object(deploy, "build_opener"), patch.object(deploy, "time", clock):
            probe = deploy.HttpProbe(BASE, TOKEN)
            probe.opener.open.side_effect = [
                response({"queryWorkerReady": False}),
                response({"queryWorkerReady": False}),
                response({"queryWorkerReady": True}),
                response(spend_response("today"), headers=[("Cache-Control", "max-age=300")]),
            ]
            with contextlib.redirect_stdout(io.StringIO()):
                deploy.wait_ready(probe, 5, 3, cold_spend_timeout=1)
        paths = [entry.args[0].full_url.removeprefix(BASE)
                 for entry in probe.opener.open.call_args_list]
        self.assertEqual(paths, [deploy.CHECKPOINTS] * 3 + [deploy.SPEND])
        self.assertNotIn(deploy.SPEND, paths[:2])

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
        self.assertEqual([path for path, _ in calls], [deploy.CHECKPOINTS, deploy.CONTEXT_ALERTS])
        self.assertEqual(calls[1][1]["timeout_secs"], 1)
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


class ReceiverCpuTests(unittest.TestCase):
    def test_discovers_receiver_cgroup(self):
        with patch.object(deploy, "run_command", return_value="/example/receiver.service\n") as run:
            self.assertEqual(deploy.receiver_cpu_stat(RECEIVE, 5),
                             Path("/sys/fs/cgroup/example/receiver.service/cpu.stat"))
        run.assert_called_once_with("systemctl", "--user", "show", "-p", "ControlGroup",
                                    "--value", "--", RECEIVE, timeout=5)

    def test_rejects_invalid_control_groups(self):
        for group in ("", "/", "/a/../b", "relative"):
            with self.subTest(group=group), patch.object(deploy, "run_command", return_value=group):
                self.assertIsNone(deploy.receiver_cpu_stat(RECEIVE, 5))

    def test_parses_usage_usec_and_tolerates_missing_or_invalid_cpu_stat(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "cpu.stat"
            self.assertIsNone(deploy.read_cpu_usage_usec(path))
            for data, expected in [
                ("user_usec 1100\nusage_usec 1234\nsystem_usec 134\n", 1234),
                ("user_usec 1100\n", None),
                ("usage_usec invalid\n", None),
                ("usage_usec -1\n", None),
            ]:
                with self.subTest(data=data):
                    path.write_text(data, encoding="ascii")
                    self.assertEqual(deploy.read_cpu_usage_usec(path), expected)

    def test_cpu_deltas_and_summary(self):
        self.assertEqual(deploy.cpu_delta_ms(1000, 2300), 1.3)
        self.assertEqual(deploy.cpu_delta_ms(1000, 1000), 0)
        self.assertIsNone(deploy.cpu_delta_ms(2300, 1000))
        self.assertIsNone(deploy.cpu_delta_ms(None, 2300))
        self.assertIsNone(deploy.cpu_delta_ms(1000, None))
        self.assertIsNone(deploy.summarize_reads([1.3, None, 0, 2, 3]))
        self.assertIsNone(deploy.summarize_reads([]))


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
                    dated_field="cache_unknown_usd_range", invocation_id=INVOCATION_ID, bad_stage=False,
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
                        "current": {"exact_usd": 42, dated_field: None},
                    },
                    "billing_headline": {
                        "metered_cash": {"today_usd": 10}, "subscription_plans": [],
                        "subscription_list_equivalent": [],
                    },
                    "digest": {"markdown_lines": ["Estimated (cache split from backtest): today $1.00"]},
                })
            if path == RANGE:
                return response(spend_response())
            canonical = dict(deploy.CANONICAL_SPEND).get(path.removeprefix(deploy.SPEND))
            if path.startswith(deploy.SPEND) and canonical:
                return response(spend_response(canonical), headers=[("Cache-Control", "max-age=300")])
            if path == deploy.CHECKPOINTS:
                return response({"queryWorkerReady": True})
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
        self.assertIn('"cache_estimate_label": true', output)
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
            *(("probe", deploy.CHECKPOINTS) for _ in range(3)),
            ("probe", deploy.SPEND),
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
        for field in ("cold_spend_ms", "cold_spend_cpu_ms",
                      "canonical_spend_ms", "canonical_spend_cpu_ms"):
            self.assertIn(field, report)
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

    def test_missing_dated_spend_field_triggers_rollback(self):
        status, events, _, errors, _ = self.run_cutover(dated_field="unexpected_field")
        failure = self.assert_verified_rollback(status, events, errors)
        self.assertIn("analytics response is missing window.current.cache_unknown_usd_range", failure)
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
            dated_field="unexpected_field", fail_phase="rollback", fail_path=deploy.CHECKPOINTS,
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


class SeedFirstTests(unittest.TestCase):
    FIRST_MACHINE = "machine-0000000000000001"
    SECOND_MACHINE = "machine-0000000000000002"
    PUBLICATION = ("spend_snapshot_published as_of=2026-01-03T01:00:00Z "
                   "manifest_generation=13872 duration_ms=30")
    EXECUTABLE = "/srv/semon/bin/semon"
    EXEC_ARGS = [
        EXECUTABLE, "analytics", "materialize", "--watch",
        "--machines", "/srv/semon/received copies", "--cache", "/srv/semon/analytics-store",
        "--exclude-machine", FIRST_MACHINE,
    ]

    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        self.root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        stack.enter_context(patch.dict(deploy.os.environ, XDG_CONFIG_HOME=str(self.root / "config")))
        self.clock = Clock()
        stack.enter_context(patch.object(deploy, "time", self.clock))
        self.store = self.root / "analytics-store"
        self.analytics = self.store / "analytics"
        self.watermark = self.analytics / "materialize-watermark.json"
        self.snapshots = self.analytics / "published" / "spend"
        self.snapshots.mkdir(parents=True)
        self.snapshots.chmod(0o700)
        self.drop_in = self.root / "config" / "systemd" / "user" / (
            DAEMON + ".d"
        ) / "70-spend-snapshots.conf"
        self.binary = self.root / "semon"
        self.candidate = self.root / "candidate"
        self.rollback_pin = self.root / "rollback"
        self.binary.write_bytes(b"previous binary")
        self.rollback_pin.write_bytes(self.binary.read_bytes())
        self.candidate.write_bytes(b"new binary")
        self.candidate_sha = deploy.digest(self.candidate)
        self.rollback_sha = deploy.digest(self.rollback_pin)
        self.args = [
            "--base-url", BASE, "--token-file", "/srv/semon/read.token",
            "--binary", str(self.binary), "--candidate", str(self.candidate),
            "--rollback", str(self.rollback_pin),
            "--expected-candidate-sha256", self.candidate_sha,
            "--expected-rollback-sha256", self.rollback_sha,
            "--seed-first", "--analytics-store", str(self.store),
        ]
        self.settings = [
            "--exclude-machine", self.FIRST_MACHINE, "--exclude-machine", self.SECOND_MACHINE,
            "--exclude-machine", self.SECOND_MACHINE,
            "--seed-env", 'SEMON_PEERS_FILE=/srv/semon/peer maps/"example".json',
            "--seed-env", "SEMON_EXAMPLE=100% ready",
        ]
        self.write_seed_files()

    @staticmethod
    def write_json(path, value):
        path.write_text(json.dumps(value), encoding="utf-8")
        path.chmod(0o600)

    def write_seed_files(self, *, watermark=13874, snapshots=(13872, 13872, 13872)):
        self.write_json(self.watermark, {"manifest_generation": watermark})
        for name, generation in zip(("today", "7d", "30d"), snapshots):
            payload = spend_response(name)
            self.write_json(self.snapshots / f"{name}-utc.json", {
                "schema_version": 1, "manifest_generation": generation,
                **{key: payload[key] for key in ("as_of", "evaluated_at", "generated_at")},
                "payload": payload, "route_inputs": {},
            })

    def test_seed_accepts_newer_watermark_from_store_root_or_analytics_directory(self):
        for store in (self.store, self.analytics):
            with self.subTest(store=store):
                self.assertEqual(deploy.verify_seed_files(store), 13872)

    def test_seed_rejects_mismatched_snapshot_generations_and_older_watermark(self):
        self.write_seed_files(snapshots=(13872, 13872, 13873))
        with self.assertRaisesRegex(deploy.DeployError, "generations disagree"):
            deploy.verify_seed_files(self.store)
        self.write_seed_files(watermark=13870)
        with self.assertRaisesRegex(deploy.DeployError, "watermark generation 13870 is behind"):
            deploy.verify_seed_files(self.store)

    def test_seed_rejects_wrong_modes_missing_files_and_invalid_envelopes(self):
        today = self.snapshots / "today-utc.json"
        for path, mode in ((self.watermark, 0o644), (self.snapshots, 0o755), (today, 0o644)):
            with self.subTest(path=path):
                original = path.stat().st_mode & 0o777
                path.chmod(mode)
                with self.assertRaisesRegex(deploy.DeployError, "must have mode"):
                    deploy.verify_seed_files(self.store)
                path.chmod(original)
        self.write_json(today, {"manifest_generation": 13872})
        with self.assertRaisesRegex(deploy.DeployError, "valid spend snapshot envelope"):
            deploy.verify_seed_files(self.store)
        self.write_seed_files()
        envelope = json.loads(today.read_text(encoding="utf-8"))
        envelope["payload"]["served_from"] = "live_query"
        self.write_json(today, envelope)
        with self.assertRaisesRegex(deploy.DeployError, "expected v2 spend served_from=published_snapshot"):
            deploy.verify_seed_files(self.store)
        today.write_bytes(b"{ incomplete json")
        with self.assertRaisesRegex(deploy.DeployError, "valid manifest_generation"):
            deploy.verify_seed_files(self.store)
        today.unlink()
        with self.assertRaises(FileNotFoundError):
            deploy.verify_seed_files(self.store)

    def test_exclusion_and_environment_arguments_reject_unsafe_values(self):
        for flag, values in (
            ("--exclude-machine", ("", " ", "example host", "example\nother", "foo\x00bar")),
            ("--seed-env", ("EXAMPLE=foo\nbar", "EXAMPLE=foo\rbar", "EXAMPLE=foo\x00bar")),
            ("--seed-unit", ("../example.service",)),
            ("--seed-drop-in-name", ("../example.conf", "")),
            ("--spend-warm-p50-budget-ms", ("0", "inf", "nan")),
            ("--spend-cold-cpu-budget-ms", ("-1", "inf", "nan")),
        ):
            for value in values:
                with (self.subTest(flag=flag, value=value),
                      contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit)):
                    deploy.parse_args([*self.args, flag, value])

    def test_seed_options_require_opt_in_and_store(self):
        without_seed = self.args[:-3]
        for arguments in (["--seed-first"], ["--exclude-machine", self.FIRST_MACHINE],
                          ["--seed-timeout-secs", "10"],
                          ["--spend-warm-p50-budget-ms", "10"],
                          ["--spend-cold-cpu-budget-ms", "1"],
                          ["--no-spend-budgets"]):
            with (self.subTest(arguments=arguments),
                  contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit)):
                deploy.parse_args([*without_seed, *arguments])
        options = deploy.parse_args([*self.args, "--seed-unit", "example-seed.service"])
        self.assertEqual(options.daemon_unit, "example-seed.service")
        self.assertEqual(options.seed_timeout_secs, 360)
        self.assertEqual(options.spend_cold_budget_ms, 250)
        self.assertEqual(options.spend_warm_p50_budget_ms, 10)
        self.assertEqual(options.spend_cold_cpu_budget_ms, 20)
        for flag in ("--spend-cold-budget-ms", "--spend-warm-p50-budget-ms",
                     "--spend-cold-cpu-budget-ms"):
            with (contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit)):
                deploy.parse_args([*self.args, "--no-spend-budgets", flag, "1"])
        options = deploy.parse_args([*self.args, "--no-spend-budgets"])
        self.assertIsNone(options.spend_cold_budget_ms)
        self.assertIsNone(options.spend_warm_p50_budget_ms)
        self.assertIsNone(options.spend_cold_cpu_budget_ms)

    @staticmethod
    def exec_property(executable, argv, flags=()):
        return json.dumps({"type": "a(sasasttttuii)",
                           "data": [[executable, argv, flags, 0, 0, 0, 0, 0, 0, 0]]})

    def test_exec_start_preserves_argument_boundaries_and_flags(self):
        exec_property = self.exec_property(
            self.EXECUTABLE, ["example-argv0", "two words", "", 'a"b', ";",
                              "$EXAMPLE", r"one\two", "literal%sign"],
            ["ignore-failure", "no-env-expand"],
        )
        unit_path = "/org/freedesktop/systemd1/unit/example_2eservice"
        args = deploy.parse_args([*self.args, "--exclude-machine", self.FIRST_MACHINE])
        with patch.object(deploy, "run_command", side_effect=[
            json.dumps({"type": "o", "data": [unit_path]}), exec_property,
        ]) as command:
            drop_in = deploy.prepare_seed_drop_in(args)
        self.assertEqual(command.call_args_list, [
            call("busctl", "--user", "--json=short", "call", "org.freedesktop.systemd1",
                 "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "LoadUnit",
                 "s", DAEMON),
            call("busctl", "--user", "--json=short", "get-property", "org.freedesktop.systemd1",
                 unit_path, "org.freedesktop.systemd1.Service", "ExecStartEx"),
        ])
        self.assertEqual(drop_in.updated.decode(), (
            '[Service]\nExecStart=\nExecStart=-:@"/srv/semon/bin/semon" "example-argv0" '
            '"two words" "" "a\\"b" ";" "$EXAMPLE" "one\\\\two" "literal%%sign" '
            f'"--exclude-machine" "{self.FIRST_MACHINE}"\n'
        ))

    def test_exec_start_rejects_empty_multiple_or_unsupported_commands(self):
        single = [self.EXECUTABLE, self.EXEC_ARGS, []]
        for commands in ([], [single, single], [[self.EXECUTABLE, self.EXEC_ARGS, ["unknown"]]]):
            with (self.subTest(commands=commands), patch.object(deploy, "run_command", side_effect=[
                '{"type":"o","data":["/org/freedesktop/systemd1/unit/example_2eservice"]}',
                json.dumps({"data": commands}),
            ])):
                with self.assertRaisesRegex(deploy.DeployError, "one supported ExecStart"):
                    deploy.seed_exec_start(DAEMON)

    def test_existing_exclusion_does_not_reset_exec_start_for_env_update(self):
        previous = b"[Service]\nEnvironment=EXAMPLE=previous\n"
        self.drop_in.parent.mkdir(parents=True)
        self.drop_in.write_bytes(previous)
        args = deploy.parse_args([*self.args, "--exclude-machine", self.FIRST_MACHINE,
                                  "--seed-env", "EXAMPLE=next value"])
        with patch.object(deploy, "seed_exec_start", return_value=("", self.EXECUTABLE, self.EXEC_ARGS)):
            drop_in = deploy.prepare_seed_drop_in(args)
            drop_in.install()
            self.assertIsNone(deploy.prepare_seed_drop_in(args))
        self.assertEqual(self.drop_in.read_bytes(),
                         previous + b'\n\n[Service]\nEnvironment="EXAMPLE=next value"\n')

    def test_seed_env_only_does_not_query_exec_start(self):
        args = deploy.parse_args([*self.args, "--seed-env", "EXAMPLE=example value"])
        with patch.object(deploy, "run_command") as command:
            drop_in = deploy.prepare_seed_drop_in(args)
        command.assert_not_called()
        self.assertEqual(drop_in.updated, b'[Service]\nEnvironment="EXAMPLE=example value"\n')

    def test_same_exclusions_and_environment_leave_first_drop_in_intact(self):
        args = deploy.parse_args([*self.args, *self.settings])
        installed_args = [*self.EXEC_ARGS, "--exclude-machine", self.SECOND_MACHINE]
        with patch.object(deploy, "seed_exec_start", side_effect=[
            ("", self.EXECUTABLE, self.EXEC_ARGS), ("", self.EXECUTABLE, installed_args),
        ]):
            drop_in = deploy.prepare_seed_drop_in(args)
            drop_in.install()
            self.assertIsNone(deploy.prepare_seed_drop_in(args))
        self.assertEqual(self.drop_in.read_bytes(), drop_in.updated)

    def run_cutover(self, *, previous=None, fail_at=None, cold_seconds=0.025,
                    measure_cpu=True, cold_cpu_ms=3.2, extra_args=()):
        events = []
        cold_done = False
        cpu_reads = iter([10000, 10000 + round(cold_cpu_ms * 1000), 15000, 17000, 19000, 20000,
                          21000, 24000, 25000, 29000, 30000, 35000])
        def sample_cpu(path):
            if not measure_cpu:
                self.assertIsNone(path)
                return None
            self.assertEqual(path, Path("/sys/fs/cgroup/example/receiver.service/cpu.stat"))
            return next(cpu_reads)
        if previous is not None:
            self.drop_in.parent.mkdir(parents=True, exist_ok=True)
            self.drop_in.write_bytes(previous)
            self.drop_in.chmod(0o640)
        args = deploy.parse_args([*self.args, *self.settings, "--seed-timeout-secs", "12",
                                  *extra_args])
        replace = deploy.os.replace

        def replace_file(source, target):
            if target == self.binary:
                events.append(("swap", deploy.digest(source)))
            elif target == self.drop_in:
                events.append(("write drop-in", source.read_bytes()))
            replace(source, target)

        def command(argv, **kwargs):
            status, stderr = 0, ""
            if argv[0] == "busctl":
                if "call" in argv:
                    events.append(("read seed command", self.drop_in.exists()))
                    output = '{"type":"o","data":["/org/freedesktop/systemd1/unit/example_2eservice"]}'
                else:
                    output = self.exec_property(self.EXECUTABLE, self.EXEC_ARGS)
            elif argv[0] == "journalctl":
                events.append(("poll", DAEMON))
                self.assertIn(f"_SYSTEMD_INVOCATION_ID={INVOCATION_ID}", argv)
                self.assertEqual(argv[4:6], ["--since", "@123456"])
                if events.count(("poll", DAEMON)) <= 2 or fail_at == "seed":
                    output, status = "", 1
                else:
                    output = self.PUBLICATION + "\n"
            elif argv[2] == "daemon-reload":
                content = self.drop_in.read_bytes() if self.drop_in.exists() else None
                events.append(("reload", content))
                output = ""
                if fail_at == "reload" and content != previous:
                    status, stderr = 1, "example reload failure"
            elif argv[2] == "restart":
                unit = argv[-1]
                events.append(("restart", unit))
                output = ""
                if fail_at == unit and deploy.digest(self.binary) == self.candidate_sha:
                    status, stderr = 1, f"example restart failure for {unit}"
            elif argv[2] == "show" and "--value" in argv:
                self.assertEqual(argv[-1], RECEIVE)
                status = 0 if measure_cpu else 1
                output = "/example/receiver.service\n" if measure_cpu else ""
            elif argv[2] == "show":
                self.assertEqual(argv[-1], DAEMON)
                output = ("ActiveState=active\nSubState=running\nNRestarts=0\n"
                          f"InvocationID={INVOCATION_ID}\n")
            else:
                self.fail(f"Unexpected command: {argv}")
            return subprocess.CompletedProcess(argv, status, stdout=output, stderr=stderr)

        def request(path, **kwargs):
            nonlocal cold_done
            previous_event = events[-1] if events else None
            cold_this_call = (path == deploy.SPEND and not cold_done
                              and ("restart", RECEIVE) in events
                              and ("swap", self.rollback_sha) not in events)
            events.append(("probe", path))
            if cold_this_call:
                self.assertEqual(kwargs["cache_control"], "max-age=300")
                self.clock.now += cold_seconds
                cold_done = True
            if path == deploy.COMPLETENESS and fail_at == "probe":
                raise deploy.ProbeError("example completeness probe failed", status=500)
            if path == deploy.TASKS:
                report = {"byLane": []}
            elif path == deploy.COMMUNICATION:
                report = {"byLaneDay": [], "sources": {"chiefThreadId": None}}
            elif path.startswith(deploy.SPEND):
                canonical = dict(deploy.CANONICAL_SPEND).get(path.removeprefix(deploy.SPEND))
                report = spend_response(canonical)
                if cold_done and not cold_this_call:
                    self.clock.now += 0.005
            elif path == deploy.CHECKPOINTS:
                report = {"queryWorkerReady": True}
            else:
                report = {}
            return json.dumps(report).encode()

        def verify_binary(unit, binary, expected):
            self.assertEqual(deploy.digest(binary), expected)
            events.append(("verify", unit, expected))

        with (
            patch.object(deploy.os, "replace", side_effect=replace_file),
            patch.object(deploy.subprocess, "run", side_effect=command),
            patch.object(deploy, "verify_running_binary", side_effect=verify_binary),
            patch.object(deploy, "read_cpu_usage_usec", side_effect=sample_cpu),
            contextlib.redirect_stdout(io.StringIO()) as output,
            contextlib.redirect_stderr(io.StringIO()) as errors,
        ):
            probe = Mock(side_effect=request, token=TOKEN)
            status = deploy.cutover(args, probe)
        return status, events, output.getvalue().splitlines(), errors.getvalue().splitlines()

    def test_seed_first_waits_through_empty_journal_polls_before_cold_read(self):
        status, events, output, errors = self.run_cutover()
        self.assertEqual(status, 0)
        self.assertEqual(errors, [])
        updated = self.drop_in.read_bytes()
        self.assertEqual(events[:12], [
            *(("probe", path) for path in BASELINE),
            ("read seed command", False), ("swap", self.candidate_sha),
            ("write drop-in", updated), ("reload", updated), ("restart", DAEMON),
            ("poll", DAEMON), ("poll", DAEMON), ("poll", DAEMON), ("restart", RECEIVE),
        ])
        self.assertEqual(events[12:14], [("probe", deploy.CHECKPOINTS), ("probe", deploy.SPEND)])
        self.assertEqual(events[14:-2], [
            *(("probe", path) for path in RECEIVE_SUITE[2:] if path != DATED),
            ("probe", deploy.COMPLETENESS), *([("probe", deploy.SPEND)] * 5),
        ])
        self.assertEqual(self.clock.sleeps, [5, 5])
        self.assertEqual(self.drop_in.stat().st_mode & 0o777, 0o600)
        self.assertEqual(updated.count(self.FIRST_MACHINE.encode()), 1)
        self.assertEqual(updated.count(self.SECOND_MACHINE.encode()), 1)
        self.assertIn(b'"/srv/semon/received copies"', updated)
        self.assertIn(rb'Environment="SEMON_PEERS_FILE=/srv/semon/peer maps/\"example\".json"', updated)
        self.assertIn(b'Environment="SEMON_EXAMPLE=100%% ready"', updated)
        self.assertEqual(deploy.digest(self.rollback_pin), self.rollback_sha)
        self.assertEqual(json.loads(output[-1]), {
            "status": "verified", "installed_sha256": self.candidate_sha,
            "seed_start_utc": 123456, "spend_snapshot_published": self.PUBLICATION,
            "cold_spend_ms": 25.0, "cold_spend_cpu_ms": 3.2,
            "canonical_spend_ms": {"reads": 5, "min": 5.0, "p50": 5.0, "max": 5.0},
            "canonical_spend_cpu_ms": {"reads": 5, "min": 1.0, "p50": 3.0, "max": 5.0},
        })

    def test_seed_first_enables_cold_context_alert_probe_when_requested(self):
        args = deploy.parse_args([*self.args, "--verify-context-alerts"])
        probe = Mock(return_value=b"{}", token=TOKEN)
        with (
            patch.object(deploy, "restart"),
            patch.object(deploy, "wait_seed", return_value=self.PUBLICATION),
            patch.object(deploy, "wait_ready", return_value=(25.0, None)) as wait_ready,
            patch.object(deploy, "verify_receive"),
            patch.object(deploy, "verify_spend"),
            patch.object(deploy, "verify_running_binary"),
            patch.object(deploy, "verify_push_inactive"),
            patch.object(deploy, "receiver_cpu_stat", return_value=Path("cpu.stat")),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            deploy.seed_cutover(args, probe, RANGE, {})

        self.assertEqual(wait_ready.call_args.kwargs["cold_context_alerts_timeout"],
                         args.cold_spend_timeout)

    def test_cutover_enables_cold_context_alert_probe_when_requested(self):
        args = deploy.parse_args([*self.args[:-3], "--verify-context-alerts"])
        probe = Mock(token=TOKEN)
        with (
            patch.object(deploy, "swap"),
            patch.object(deploy, "restart"),
            patch.object(deploy, "wait_ready", return_value=(25.0, None)) as wait_ready,
            patch.object(deploy, "verify_receive"),
            patch.object(deploy, "unit_properties", return_value={"InvocationID": "example"}),
            patch.object(deploy, "verify_running_binary"),
            patch.object(deploy, "verify_push_inactive"),
            patch.object(deploy, "wait_sweep"),
            patch.object(deploy, "verify_spend"),
            patch.object(deploy, "verify_context_alerts"),
            patch.object(deploy, "verify_active"),
            patch.object(deploy, "verify_restarts"),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            deploy.cutover(args, probe)

        self.assertEqual(wait_ready.call_args.kwargs["cold_context_alerts_timeout"],
                         args.cold_spend_timeout)

    def test_seed_first_measures_cpu_for_cold_and_repeated_spend_reads(self):
        status, _, output, errors = self.run_cutover(measure_cpu=True)
        self.assertEqual(status, 0)
        self.assertEqual(errors, [])
        summary = json.loads(output[-1])
        self.assertEqual(summary["cold_spend_cpu_ms"], 3.2)
        self.assertEqual(summary["canonical_spend_cpu_ms"],
                         {"reads": 5, "min": 1.0, "p50": 3.0, "max": 5.0})

    def test_seed_failure_removes_new_drop_in_and_restarts_both_units_on_old_binary(self):
        status, events, _, errors = self.run_cutover(fail_at="seed")
        self.assertFalse(self.drop_in.exists())
        self.assertEqual(self.clock.sleeps, [5, 5, 2, 3])
        self.assertEqual(events.count(("restart", RECEIVE)), 1)
        self.assert_rollback(status, events, errors, None, "seed verification timed out")

    def test_live_probe_failure_restores_preexisting_drop_in_content_and_mode(self):
        previous = b"[Service]\nEnvironment=EXAMPLE=previous\n"
        status, events, _, errors = self.run_cutover(previous=previous, fail_at="probe")
        self.assertEqual(events[3], ("read seed command", True))
        self.assertEqual(self.drop_in.read_bytes(), previous)
        self.assertEqual(self.drop_in.stat().st_mode & 0o777, 0o640)
        self.assert_rollback(status, events, errors, previous, "example completeness probe failed")

    def test_cutover_rolls_back_on_reload_or_either_restart_failure(self):
        for failure in ("reload", DAEMON, RECEIVE):
            with self.subTest(failure=failure):
                self.clock.now = 0
                status, events, _, errors = self.run_cutover(fail_at=failure)
                self.assertFalse(self.drop_in.exists())
                self.assert_rollback(status, events, errors, None, "example")

    def test_cold_budget_violation_rolls_back_before_warm_reads(self):
        status, events, _, errors = self.run_cutover(
            cold_seconds=0.12, extra_args=("--spend-cold-budget-ms", "100"))
        first_receive_restart = events.index(("restart", RECEIVE))
        self.assertEqual(events[first_receive_restart + 1:first_receive_restart + 4],
                         [("probe", deploy.CHECKPOINTS), ("probe", deploy.SPEND),
                          ("reload", None)])
        failure = self.assert_rollback(status, events, errors, None, "expected less than 100 ms")
        self.assertIn("cpu=3.200 ms", failure)

    def test_warm_median_budget_failure_includes_all_metrics(self):
        status, _, _, errors = self.run_cutover(
            extra_args=("--spend-warm-p50-budget-ms", "1"))
        self.assert_rollback(status, [], errors, None, "warm canonical spend p50")
        report = json.loads(errors[-1])
        for field in ("cold_spend_ms", "cold_spend_cpu_ms",
                      "canonical_spend_ms", "canonical_spend_cpu_ms"):
            self.assertIsNotNone(report[field])

    def test_missing_cold_cpu_measurement_fails_cpu_budget(self):
        status, _, _, errors = self.run_cutover(
            measure_cpu=False, extra_args=("--spend-cold-cpu-budget-ms", "1"))
        self.assert_rollback(status, [], errors, None, "cpu=unverified")

    def test_missing_default_cold_cpu_measurement_fails_and_reports_metrics(self):
        status, _, _, errors = self.run_cutover(measure_cpu=False)
        failure = self.assert_rollback(status, [], errors, None, "cpu=unverified")
        report = json.loads(errors[-1])
        self.assertEqual(report["cold_spend_cpu_ms"], None)
        self.assertIsNotNone(report["cold_spend_ms"])
        for field in ("cold_spend_ms", "cold_spend_cpu_ms",
                      "canonical_spend_ms", "canonical_spend_cpu_ms"):
            self.assertIn(field, report)

    def test_seed_first_no_spend_budgets_measures_without_threshold_failures(self):
        status, _, output, errors = self.run_cutover(
            measure_cpu=False, cold_seconds=0.3,
            extra_args=("--no-spend-budgets",))
        self.assertEqual(status, 0, errors)
        summary = json.loads(output[-1])
        self.assertGreater(summary["cold_spend_ms"], 250)
        self.assertIsNone(summary["cold_spend_cpu_ms"])
        self.assertEqual(summary["canonical_spend_ms"]["reads"], 5)
        self.assertIsNone(summary["canonical_spend_cpu_ms"])

    def test_default_cold_cpu_budget_rejects_more_than_twenty_ms(self):
        status, _, _, errors = self.run_cutover(cold_cpu_ms=20.1)
        report = json.loads(errors[-1])
        self.assertEqual(status, 1)
        self.assertEqual(report["cold_spend_cpu_ms"], 20.1)
        self.assertIn("expected at most 20 ms", report["failure"])

    def test_seed_fails_immediately_when_unit_is_failed_or_auto_restarted(self):
        healthy = {"ActiveState": "active", "SubState": "running", "NRestarts": "0",
                   "InvocationID": INVOCATION_ID}
        for state, error in (
            ({"ActiveState": "failed", "SubState": "failed"}, "expected active/running"),
            ({"NRestarts": "1"}, "expected NRestarts=0"),
        ):
            with (self.subTest(state=state),
                  patch.object(deploy, "unit_properties", return_value=healthy | state),
                  patch.object(deploy.subprocess, "run") as journal):
                with self.assertRaisesRegex(deploy.DeployError, error):
                    deploy.wait_seed(DAEMON, self.store, 123456, 12)
                journal.assert_not_called()

    def test_seed_waits_for_journal_generation_to_match_verified_files(self):
        properties = {"ActiveState": "active", "SubState": "running", "NRestarts": "0",
                      "InvocationID": INVOCATION_ID}
        with (patch.object(deploy, "unit_properties", return_value=properties),
              patch.object(deploy.subprocess, "run", side_effect=[
                  subprocess.CompletedProcess([], 0, self.PUBLICATION.replace("13872", "13870"), ""),
                  subprocess.CompletedProcess([], 0, self.PUBLICATION, ""),
              ])):
            self.assertEqual(deploy.wait_seed(DAEMON, self.store, 123456, 12), self.PUBLICATION)
        self.assertEqual(self.clock.sleeps, [5])

    def assert_rollback(self, status, events, errors, previous, reason):
        self.assertEqual(status, 1)
        self.assertEqual(deploy.digest(self.binary), self.rollback_sha)
        self.assertEqual(deploy.digest(self.rollback_pin), self.rollback_sha)
        report = json.loads(errors[-1])
        self.assertEqual(report["rollback"], "verified")
        self.assertIn(reason, report["failure"])
        for field in ("cold_spend_ms", "cold_spend_cpu_ms",
                      "canonical_spend_ms", "canonical_spend_cpu_ms"):
            self.assertIn(field, report)
        if events:
            self.assertEqual(events[-8:], [
            ("reload", previous), ("swap", self.rollback_sha),
            ("restart", DAEMON), ("restart", RECEIVE),
            ("probe", deploy.CHECKPOINTS), ("probe", deploy.SPEND),
            ("verify", DAEMON, self.rollback_sha), ("verify", RECEIVE, self.rollback_sha),
            ])
        return report["failure"]


if __name__ == "__main__":
    unittest.main()
