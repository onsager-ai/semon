#!/usr/bin/env python3
"""Replace a live Semon binary, verify the split restart, and roll back on failure."""

import argparse
import datetime
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import time
from http.client import HTTPException
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


ANALYTICS = "/api/analytics"
CHECKPOINTS = f"{ANALYTICS}/checkpoints"
SPEND = f"{ANALYTICS}/spend"
CONTEXT_ALERTS = f"{ANALYTICS}/context-alerts"
CANONICAL_SPEND = (
    ("", "today"),
    ("?range=today", "today"),
    ("?tz=UTC", "today"),
    ("?range=today&tz=UTC", "today"),
    ("?range=today&granularity=hour&tz=UTC", "today"),
    ("?range=7d", "7d"),
    ("?range=7d&granularity=day&tz=UTC", "7d"),
    ("?range=30d", "30d"),
    ("?range=30d&granularity=day&tz=UTC", "30d"),
)
TASKS = f"{ANALYTICS}/tasks?days=30"
COMMUNICATION = f"{ANALYTICS}/communication?days=30"
PILOT_ATTEMPTS = f"{ANALYTICS}/pilot-attempts"
COST_FIELDS = (
    "exact_usd", "metered_exact_plus_proxy_usd", "antigravity_list_usd",
    "exact_plus_proxy_usd", "usd_est", "usd_range", "cache_unknown_usd_range",
    "cache_unknown_tokens", "cache_unknown_steps", "total_tokens",
)


class DeployError(Exception):
    pass


class ProbeError(DeployError):
    def __init__(self, message, *, status=None):
        super().__init__(message)
        self.status = status


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def bypass_proxy(url, no_proxy=False):
    host = (urlsplit(url).hostname or "").rstrip(".").lower()
    return no_proxy or host in {"localhost", "127.0.0.1", "::1"} or host.endswith(".ts.net")


def redact(message, token):
    if not token:
        return message
    return message.replace(token, "[redacted]").replace(
        json.dumps(token)[1:-1], "[redacted]"
    )


def load_token(path):
    try:
        token = path.read_text(encoding="utf-8").strip()
    except (OSError, UnicodeError):
        raise DeployError("could not read the token file as UTF-8") from None
    if not re.fullmatch(r"[!-~]+", token):
        raise DeployError("token file must contain a nonempty bearer token")
    return token


def json_object(body):
    try:
        value = json.loads(body)
    except (ValueError, RecursionError):
        return {}
    return value if isinstance(value, dict) else {}


class HttpProbe:
    def __init__(self, base_url, token, no_proxy=False):
        self.base_url = base_url.rstrip("/")
        self.token = token
        handlers = [NoRedirect()]
        if bypass_proxy(base_url, no_proxy):
            handlers.append(ProxyHandler({}))
        self.opener = build_opener(*handlers)

    def __call__(
        self, path, *, timeout_secs=30, expected_status=200,
        max_transient_retries=0, transient_retry_delay_secs=3, deadline=None,
        cache_control=None, bearer=True,
    ):
        request = Request(self.base_url + path, headers={"Accept": "application/json"})
        if bearer:
            request.add_unredirected_header("Authorization", f"Bearer {self.token}")
        label = redact(f"GET {path}", self.token)
        for attempt in range(max_transient_retries + 1):
            started = time.monotonic()
            timeout = timeout_secs if deadline is None else min(timeout_secs, deadline - started)
            if timeout <= 0:
                raise ProbeError(f"{label} exceeded readiness deadline")
            status = None
            try:
                try:
                    response = self.opener.open(request, timeout=timeout)
                except HTTPError as error:
                    response = error
                with response:
                    status = response.code
                    body = response.read()
                    if cache_control is not None and status == expected_status:
                        if response.headers.get_all("Cache-Control") != [cache_control]:
                            raise ProbeError(
                                f"{label} expected Cache-Control: {cache_control}", status=status,
                            )
            except (OSError, HTTPException) as error:
                elapsed = (time.monotonic() - started) * 1000
                reason = error.reason if isinstance(error, URLError) else error
                detail = redact(str(reason), self.token)
                prefix = f"HTTP {status}" if status is not None else "request failed"
                raise ProbeError(
                    f"{label} {prefix} in {elapsed:.0f} ms ({type(reason).__name__}): {detail}",
                    status=status,
                ) from None

            elapsed = (time.monotonic() - started) * 1000
            message = f"{label} HTTP {status} in {elapsed:.0f} ms"
            if status == expected_status:
                if elapsed > timeout * 1000:
                    raise ProbeError(f"{message}; exceeded {timeout:g} s deadline", status=status)
                print(message, flush=True)
                return body

            error = json_object(body).get("error") if status == 503 else None
            detail = error.get("detail") if isinstance(error, dict) else None
            transient = detail in ("snapshot", "store")
            body_text = body.decode("utf-8", errors="replace")
            if "authorization" in body_text.lower():
                body_text = "[redacted]"
            snippet = json.dumps(redact(body_text, self.token), ensure_ascii=True)[:300]
            message += f"; expected HTTP {expected_status}; body {snippet}"
            can_wait = deadline is None or time.monotonic() + transient_retry_delay_secs < deadline
            if not transient or attempt == max_transient_retries or not can_wait:
                raise ProbeError(message, status=status)
            print(f"{message}; retrying in {transient_retry_delay_secs:g} s", flush=True)
            time.sleep(transient_retry_delay_secs)


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.hexdigest()


def verify_sha(path, expected, label):
    actual = digest(path)
    if actual != expected:
        raise DeployError(f"{label} SHA-256 mismatch: expected {expected}, got {actual}")


def staging_path(binary):
    return binary.with_name(binary.name + ".next")


def swap(source, binary, expected, *, before_replace=None):
    staging = staging_path(binary)
    target = staging.open("xb")
    try:
        with target:
            with source.open("rb") as original:
                shutil.copyfileobj(original, target)
        staging.chmod(0o755)
        verify_sha(staging, expected, "staged binary")
        if before_replace is not None:
            before_replace()
        os.replace(staging, binary)
    except BaseException:
        staging.unlink(missing_ok=True)
        raise
    verify_sha(binary, expected, "installed binary")


def run_command(*command, timeout=None):
    result = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    if result.returncode:
        raise DeployError(
            f"{command[0]} exited {result.returncode}: {result.stderr.strip()[:300]}"
        )
    return result.stdout


def unit_properties(unit, *keys):
    command = ["systemctl", "--user", "show"]
    for key in keys:
        command.extend(("-p", key))
    output = run_command(*command, "--", unit)
    return dict(line.split("=", 1) for line in output.splitlines() if "=" in line)


def restart(unit):
    run_command("systemctl", "--user", "restart", "--", unit)


def verify_push_inactive(unit):
    if unit:
        active = unit_properties(unit, "ActiveState").get("ActiveState")
        if active != "inactive":
            raise DeployError(f"{unit} expected ActiveState=inactive, got {active!r}")


def verify_restarts(unit, properties):
    restarts = properties.get("NRestarts")
    if restarts != "0":
        raise DeployError(f"{unit} expected NRestarts=0, got {restarts!r}")


def verify_active(unit, properties):
    active, sub = properties.get("ActiveState"), properties.get("SubState")
    if (active, sub) != ("active", "running"):
        raise DeployError(f"{unit} expected active/running, got {active!r}/{sub!r}")


def verify_running_binary(unit, binary, expected_sha):
    properties = unit_properties(unit, "ActiveState", "SubState", "NRestarts", "MainPID")
    verify_active(unit, properties)
    verify_restarts(unit, properties)
    pid = properties.get("MainPID", "")
    if not re.fullmatch(r"[1-9][0-9]*", pid):
        raise DeployError(f"{unit} has no valid MainPID")
    exe = Path("/proc") / pid / "exe"
    target = os.readlink(exe)
    if target.endswith(" (deleted)") or target != os.path.realpath(binary):
        raise DeployError(f"{unit} MainPID {pid} executable is {target!r}, expected {binary}")
    verify_sha(exe, expected_sha, f"{unit} MainPID {pid} executable")


def wait_ready(probe, ready_timeout, probe_timeout, *, worker_ready_timeout=60,
               cold_spend_timeout=None, cold_context_alerts_timeout=None, sleep_fn=None):
    if sleep_fn is None:
        sleep_fn = time.sleep
    startup_deadline = time.monotonic() + ready_timeout
    worker_deadline = None
    while True:
        try:
            if cold_context_alerts_timeout is not None:
                verify_context_alerts(probe, CONTEXT_ALERTS, cold_context_alerts_timeout,
                                      "24h", deadline=startup_deadline)
                cold_context_alerts_timeout = None
            if cold_spend_timeout is not None:
                verify_spend(probe, SPEND, cold_spend_timeout, "today", deadline=startup_deadline)
                cold_spend_timeout = None
            body = probe(CHECKPOINTS, timeout_secs=probe_timeout, max_transient_retries=0,
                         deadline=(worker_deadline if worker_deadline is not None
                                   else startup_deadline))
        except ProbeError as error:
            if (worker_deadline is not None or error.status not in (None, 502, 504)
                    or time.monotonic() + 1 >= startup_deadline):
                raise
            sleep_fn(1)
            continue

        try:
            report = json.loads(body)
        except (ValueError, RecursionError):
            raise ProbeError(f"GET {CHECKPOINTS} expected a JSON object", status=200) from None
        if not isinstance(report, dict):
            raise ProbeError(f"GET {CHECKPOINTS} expected a JSON object", status=200)
        ready = report.get("queryWorkerReady", True)
        if ready is True:
            return
        if ready is not False:
            raise ProbeError(f"GET {CHECKPOINTS} queryWorkerReady must be a boolean", status=200)
        now = time.monotonic()
        if worker_deadline is None:
            worker_deadline = now + worker_ready_timeout
        if now >= worker_deadline:
            raise ProbeError(f"GET {CHECKPOINTS} query worker not ready after "
                             f"{worker_ready_timeout:g} s", status=200)
        sleep_fn(min(1, worker_deadline - now))
        if time.monotonic() >= worker_deadline:
            raise ProbeError(f"GET {CHECKPOINTS} query worker not ready after "
                             f"{worker_ready_timeout:g} s", status=200)


def wait_sweep(unit, invocation_id, restart_epoch, timeout, quiet):
    journal_filter = (
        (f"_SYSTEMD_INVOCATION_ID={invocation_id}",) if invocation_id
        else ("--since", f"@{restart_epoch}")
    )
    deadline = time.monotonic() + timeout
    last_count = 0
    last_change = time.monotonic()
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            journal = run_command(
                "journalctl", "--user", "-u", unit, *journal_filter,
                "--no-pager", timeout=remaining,
            )
        except subprocess.TimeoutExpired:
            break
        count = sum("T3 telemetry materialized" in line for line in journal.splitlines())
        now = time.monotonic()
        if count != last_count:
            last_count, last_change = count, now
        if count and now - last_change >= quiet:
            print(f"Startup sweep quiet after {count} materialization lines", flush=True)
            return
        if now >= deadline:
            break
        time.sleep(min(2, deadline - now))
    print(f"Startup sweep timed out after {timeout:g} s "
          f"({last_count} materialization lines observed); continuing to final probes", flush=True)


def report_path(report, path):
    value = report
    for segment in path.split("."):
        if not isinstance(value, dict) or segment not in value:
            raise DeployError(f"analytics response is missing {path}")
        value = value[segment]
    return value


def report_list(report, path):
    value = report_path(report, path)
    if not isinstance(value, list):
        raise DeployError(f"analytics response field {path} must be an array")
    return value


def numeric_summary(row, fields):
    if not isinstance(row, dict):
        raise DeployError("analytics cost summary must be an object")
    summary = {}
    for key in fields:
        if key not in row:
            continue
        value = row[key]
        if value is None or type(value) in (int, float):
            summary[key] = value
        elif isinstance(value, list) and all(type(item) in (int, float) for item in value):
            summary[key] = value
    return summary


def summarize_spend(body, args):
    report = json_object(body)
    for path in args.require_spend_date_path:
        report_path(report, path)
    lane_summary = None
    if args.require_spend_lane:
        lanes = report_list(report, "window.by_lane")
        for lane in lanes:
            if isinstance(lane, dict) and lane.get("lane") == args.require_spend_lane:
                lane_summary = {"matched": True, **numeric_summary(lane, COST_FIELDS)}
                break
        else:
            raise DeployError("required lane is missing from window.by_lane")

    lines = report_list(report, "digest.markdown_lines")
    summary = {
        "window.current": numeric_summary(report_path(report, "window.current"), COST_FIELDS),
        "billing_headline": {
            "metered_cash": numeric_summary(
                report_path(report, "billing_headline.metered_cash"),
                ("today_usd", "prev_7d_daily_avg_usd"),
            ),
            "subscription_plans": len(report_list(report, "billing_headline.subscription_plans")),
            "subscription_list_equivalent": len(
                report_list(report, "billing_headline.subscription_list_equivalent")
            ),
        },
        "matched_lane": lane_summary,
        "digest.markdown_lines": {
            "count": len(lines),
            "cache_unknown_band": any(
                isinstance(line, str) and line.startswith("cache_unknown cost band:")
                for line in lines
            ),
        },
    }
    print(f"Dated spend {json.dumps(summary, sort_keys=True)}", flush=True)


def run_baseline(probe, range_path, timeout_secs):
    print("Running live baseline", flush=True)
    probe(CHECKPOINTS, timeout_secs=timeout_secs, max_transient_retries=0)
    # The baseline proves the old build is alive and captures /spend timings/status for comparison, without requiring the old build to pass /spend checks it is known to fail.
    for path in (SPEND, range_path):
        try:
            probe(path, timeout_secs=timeout_secs, max_transient_retries=0)
        except ProbeError as error:
            print(f"Informational baseline: {error}", flush=True)


def preflight(args, probe, range_path):
    verify_sha(args.candidate, args.expected_candidate_sha256, "candidate")
    verify_sha(args.rollback, args.expected_rollback_sha256, "rollback")
    verify_sha(args.binary, args.expected_rollback_sha256, "live binary")
    if args.rollback.resolve() == args.binary.resolve():
        raise DeployError("rollback must be independent of the live binary")
    if os.path.lexists(staging_path(args.binary)):
        raise DeployError("binary staging path already exists")
    if args.require_env:
        raw = unit_properties(args.receive_unit, "Environment").get("Environment", "")
        env = dict(item.split("=", 1) for item in shlex.split(raw) if "=" in item)
        for key, expected in args.require_env:
            if env.get(key) != expected:
                raise DeployError(f"{args.receive_unit} does not have the required value for {key}")
    verify_push_inactive(args.push_unit)

    run_baseline(probe, range_path, args.probe_timeout)


def utc_stamp(report, path, label="spend"):
    value = report_path(report, path)
    try:
        if isinstance(value, str) and value.endswith("Z"):
            return datetime.datetime.fromisoformat(value[:-1] + "+00:00")
    except ValueError:
        pass
    raise DeployError(f"{label} {path} must be an ISO 8601 UTC timestamp")


def verify_spend(probe, path, timeout, canonical=None, *, deadline=None):
    kwargs = {"timeout_secs": timeout}
    if deadline is not None:
        kwargs["deadline"] = deadline
    if canonical:
        kwargs["cache_control"] = "max-age=300"
    body = probe(path, **kwargs)
    report = json_object(body)
    source = "published_snapshot" if canonical else "live_query"
    if report.get("schema") != "semon-analytics-spend/v2" or report.get("served_from") != source:
        raise DeployError(f"GET {path} expected v2 spend served_from={source}")
    as_of = utc_stamp(report, "as_of")
    evaluated_at = utc_stamp(report, "evaluated_at")
    utc_stamp(report, "generated_at")
    if utc_stamp(report, "generated_at_utc") != as_of:
        raise DeployError("spend generated_at_utc must match as_of")
    age = report.get("snapshot_age_seconds")
    if (type(age) is not int or age < 0 or report.get("stale_after_seconds") != 900
            or report.get("stale") is not (age > 900)):
        raise DeployError("spend snapshot age and stale fields are inconsistent")
    overlay_at = report_path(report, "overlay_as_of")
    reason = report_path(report, "overlay_reason")
    if reason not in (None, "refreshing", "unavailable", "unconfigured"):
        raise DeployError("spend overlay_reason is invalid")
    if overlay_at is not None:
        utc_stamp(report, "overlay_as_of")
    if (overlay_at is None) != (reason is not None):
        raise DeployError("spend overlay_as_of and overlay_reason are inconsistent")

    today = evaluated_at.replace(hour=0, minute=0, second=0, microsecond=0)
    day = datetime.timedelta(days=1)
    def check_window(path, kind, start, end):
        if (report_path(report, f"{path}.kind"), report_path(report, f"{path}.tz"),
                utc_stamp(report, f"{path}.start"), utc_stamp(report, f"{path}.end"),
                utc_stamp(report, f"{path}.as_of")) != (kind, "UTC", start, end, as_of):
            raise DeployError(f"spend {path} has incorrect declared bounds")

    for name, kind, start, end in (
        ("today", "calendar", today, as_of),
        ("prev_7d", "calendar", today - 7 * day, today),
        ("same_time_yesterday", "calendar", today - day, as_of - day),
        ("24h", "rolling", as_of - day, as_of),
        ("7d", "rolling", as_of - 7 * day, as_of),
        ("30d", "rolling", as_of - 30 * day, as_of),
    ):
        check_window(f"totals.{name}.window", kind, start, end)
    if canonical:
        if report.get("refresh_interval_seconds") != 300:
            raise DeployError("canonical spend refresh_interval_seconds must be 300")
        granularity = "hour" if canonical == "today" else "day"
        days = {"today": 1, "7d": 7, "30d": 30}[canonical]
        check_window("window", "calendar", today - (days - 1) * day, min(today + day, as_of))
        if (report_path(report, "window.range"), report_path(report, "window.granularity")) != (
            canonical, granularity,
        ):
            raise DeployError("canonical spend window has unexpected range or granularity")
    return body


def verify_context_alerts(probe, path, timeout, window, *, deadline=None, live=False):
    options = {"timeout_secs": timeout, "cache_control": "no-store" if live else "max-age=300"}
    if deadline is not None:
        options["deadline"] = deadline
    report = json_object(probe(path, **options))
    source = "live_query" if live else "published_snapshot"
    if (report.get("schema") != "semon-analytics-context-alerts/v1"
            or report.get("served_from") != source
            or type(report.get("asi_schema_version")) is not int
            or report["asi_schema_version"] < 10):
        raise DeployError(f"GET {path} expected v1 context alerts served_from={source}")
    as_of, evaluated, generated, start, end = (
        utc_stamp(report, field, "context alerts")
        for field in ("as_of", "evaluated_at", "generated_at", "window.start", "window.end")
    )
    days = 1 if window == "24h" else 7
    if (report_path(report, "window.kind"), report_path(report, "window.tz"),
            report_path(report, "window.range"), start, end) != (
                "rolling", "UTC", window, as_of - datetime.timedelta(days=days), as_of,
            ):
        raise DeployError("context alerts window has incorrect declared bounds")
    age = report.get("snapshot_age_seconds")
    if (type(age) is not int or not 0 <= age <= 900 or report.get("stale") is not False
            or report.get("stale_after_seconds") != 900
            or report.get("refresh_interval_seconds") != 300 or generated < evaluated):
        raise DeployError("context alerts snapshot is stale or has invalid freshness fields")
    for field, count in (("sessions", "alerting_sessions"), ("compactions", "compactions")):
        records = report_list(report, field)
        total = report_path(report, f"summary.{count}")
        if len(records) > 100 or type(total) is not int or total < len(records):
            raise DeployError(f"context alerts {field} exceed the advertised bounds")
    return report


def verify_context_alert_routes(probe, timeout):
    default = verify_context_alerts(probe, CONTEXT_ALERTS, timeout, "24h")
    alias = verify_context_alerts(probe, CONTEXT_ALERTS + "?window=24h", timeout, "24h")
    verify_context_alerts(probe, CONTEXT_ALERTS + "?window=7d", timeout, "7d")
    probe(CONTEXT_ALERTS, timeout_secs=timeout, expected_status=403, bearer=False)
    probe(CONTEXT_ALERTS + "?t=invalid", timeout_secs=timeout, expected_status=403)
    live = verify_context_alerts(probe, CONTEXT_ALERTS + "?limit=100", timeout, "24h", live=True)
    for report in (alias, live):
        if report["as_of"] == default["as_of"] and any(
            report[field] != default[field]
            for field in ("window", "thresholds", "summary", "coverage", "sessions", "compactions")
        ):
            raise DeployError("context alert results differ at the same cutoff")


def verify_receive(args, probe, range_path):
    print("Verifying receive service", flush=True)
    if args.verify_context_alerts:
        verify_context_alert_routes(probe, args.probe_timeout)
    for suffix, canonical in CANONICAL_SPEND:
        verify_spend(probe, SPEND + suffix, args.probe_timeout, canonical)
    verify_spend(probe, range_path, args.probe_timeout)
    if args.spend_date:
        date_path = f"{SPEND}?{urlencode({'date': args.spend_date, 'tz': 'UTC'})}"
        summarize_spend(verify_spend(probe, date_path, args.probe_timeout), args)
    tasks = json_object(probe(TASKS, timeout_secs=args.probe_timeout))
    print(f"Tasks {json.dumps({'lane_count': len(report_list(tasks, 'byLane'))})}", flush=True)
    communication = json_object(probe(COMMUNICATION, timeout_secs=args.probe_timeout))
    lanes = {report_path(row, "lane") for row in report_list(communication, "byLaneDay")}
    chief = report_path(communication, "sources.chiefThreadId")
    summary = {"lane_count": len(lanes), "chiefThreadId_present": chief is not None}
    print(f"Communication {json.dumps(summary)}", flush=True)
    probe(CHECKPOINTS, timeout_secs=args.probe_timeout)
    probe(PILOT_ATTEMPTS, timeout_secs=args.probe_timeout, expected_status=404)


def rollback(args, probe, daemon_restart_attempted):
    swap(args.rollback, args.binary, args.expected_rollback_sha256)
    units = [args.receive_unit]
    if daemon_restart_attempted:
        units.append(args.daemon_unit)
    errors = []
    for unit in units:
        try:
            restart(unit)
        except Exception as error:
            errors.append(f"{unit} restart: {error}")
    if daemon_restart_attempted:
        time.sleep(3)
    try:
        probe(CHECKPOINTS, timeout_secs=min(args.probe_timeout, args.ready_timeout))
        probe(SPEND, timeout_secs=args.probe_timeout)
    except Exception as error:
        errors.append(f"rollback probes: {error}")
    for unit in units:
        try:
            verify_running_binary(unit, args.binary, args.expected_rollback_sha256)
        except Exception as error:
            errors.append(f"{unit}: {error}")
    if not daemon_restart_attempted:
        try:
            properties = unit_properties(args.daemon_unit, "ActiveState", "SubState")
            verify_active(args.daemon_unit, properties)
        except Exception as error:
            errors.append(f"{args.daemon_unit}: {error}")
    if errors:
        raise DeployError("; ".join(errors))


def cutover(args, probe):
    parameters = {"range": "7d", "tz": args.range_tz}
    if args.range_tz == "UTC":
        parameters["granularity"] = "hour"
    range_path = f"{SPEND}?{urlencode(parameters)}"
    preflight(args, probe, range_path)
    binary_replaced = False
    daemon_restart_attempted = False

    def mark_binary_replaced():
        nonlocal binary_replaced
        binary_replaced = True

    try:
        swap(args.candidate, args.binary, args.expected_candidate_sha256,
             before_replace=mark_binary_replaced)
        restart(args.receive_unit)
        wait_ready(probe, args.ready_timeout, args.probe_timeout,
                   worker_ready_timeout=args.worker_ready_timeout,
                   cold_spend_timeout=args.cold_spend_timeout,
                   cold_context_alerts_timeout=(args.cold_spend_timeout
                                                if args.verify_context_alerts else None))
        verify_receive(args, probe, range_path)

        print("Restarting materialization daemon", flush=True)
        restart_epoch = int(time.time())
        # A failing systemctl restart can have already stopped or started the unit.
        daemon_restart_attempted = True
        restart(args.daemon_unit)
        invocation_id = unit_properties(args.daemon_unit, "InvocationID").get("InvocationID", "")
        time.sleep(3)
        for unit in (args.receive_unit, args.daemon_unit):
            verify_running_binary(unit, args.binary, args.expected_candidate_sha256)
        verify_push_inactive(args.push_unit)
        wait_sweep(args.daemon_unit, invocation_id, restart_epoch,
                   args.sweep_timeout, args.sweep_quiet_secs)
        for _ in range(2):
            verify_spend(probe, SPEND, args.probe_timeout, "today")
        if args.verify_context_alerts:
            verify_context_alerts(probe, CONTEXT_ALERTS, args.probe_timeout, "24h")
            verify_context_alerts(probe, CONTEXT_ALERTS + "?window=7d", args.probe_timeout, "7d")
        for unit in (args.receive_unit, args.daemon_unit):
            properties = unit_properties(unit, "ActiveState", "SubState", "NRestarts")
            verify_active(unit, properties)
            verify_restarts(unit, properties)
    except (Exception, KeyboardInterrupt) as error:
        if not binary_replaced:
            raise
        failure = str(error) or type(error).__name__
        print(redact(f"Cutover failed: {failure}; restoring rollback binary", probe.token),
              file=sys.stderr, flush=True)
        report = {"status": "failed", "failure": failure}
        try:
            rollback(args, probe, daemon_restart_attempted)
        except (Exception, KeyboardInterrupt) as rollback_error:
            report.update(rollback="failed",
                          rollback_failure=str(rollback_error) or type(rollback_error).__name__)
        else:
            report["rollback"] = "verified"
        safe_report = {key: redact(value, probe.token) for key, value in report.items()}
        print(json.dumps(safe_report, sort_keys=True), file=sys.stderr, flush=True)
        return 1
    print("Deployment verified", flush=True)
    return 0


def sha256_arg(value):
    if not re.fullmatch(r"[0-9a-fA-F]{64}", value):
        raise argparse.ArgumentTypeError("expected a 64-character SHA-256 digest")
    return value.lower()


def date_arg(value):
    try:
        if datetime.date.fromisoformat(value).isoformat() == value:
            return value
    except ValueError:
        pass
    raise argparse.ArgumentTypeError("expected a date in YYYY-MM-DD format")


def seconds_arg(value):
    seconds = float(value)
    if not math.isfinite(seconds) or seconds <= 0:
        raise argparse.ArgumentTypeError("expected positive finite seconds")
    return seconds


def env_arg(value):
    key, separator, expected = value.partition("=")
    if not separator or not re.fullmatch(r"[a-zA-Z_][a-zA-Z_0-9]*", key):
        raise argparse.ArgumentTypeError("expected an environment requirement as KEY=VALUE")
    return key, expected


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", required=True, help="Analytics service origin")
    parser.add_argument("--token-file", required=True, type=Path)
    parser.add_argument("--binary", required=True, type=Path, help="Live binary to replace")
    parser.add_argument("--candidate", required=True, type=Path)
    parser.add_argument("--rollback", required=True, type=Path)
    parser.add_argument("--expected-candidate-sha256", required=True, type=sha256_arg)
    parser.add_argument("--expected-rollback-sha256", required=True, type=sha256_arg)
    parser.add_argument("--receive-unit", default="semon-receive.service")
    parser.add_argument("--daemon-unit", default="semon-materialize-daemon.service")
    parser.add_argument("--push-unit", help="Verify this user unit is inactive")
    parser.add_argument("--require-env", action="append", default=[], type=env_arg,
                        metavar="KEY=VALUE", help="Require a receive-unit environment setting")
    parser.add_argument("--spend-date", type=date_arg, metavar="YYYY-MM-DD")
    parser.add_argument("--range-tz", default="Asia/Shanghai")
    parser.add_argument("--require-spend-date-path", action="append", default=[],
                        help="Require a dotted JSON field on the dated spend response")
    parser.add_argument("--require-spend-lane", help="Require an exact dated spend lane")
    parser.add_argument("--ready-timeout", default=20, type=seconds_arg)
    parser.add_argument("--worker-ready-timeout", default=60, type=seconds_arg)
    parser.add_argument("--probe-timeout", default=30, type=seconds_arg)
    parser.add_argument("--verify-context-alerts", action="store_true",
                        help="Verify the preseeded context alerts API during cutover")
    parser.add_argument("--cold-spend-timeout", default=1, type=seconds_arg,
                        help="End-to-end timeout for the first spend and opted-in context alerts requests")
    parser.add_argument("--sweep-timeout", default=90, type=seconds_arg)
    parser.add_argument("--sweep-quiet-secs", default=6, type=seconds_arg)
    parser.add_argument("--no-proxy", action="store_true")
    args = parser.parse_args(argv)
    try:
        url = urlsplit(args.base_url)
        valid_origin = (
            url.scheme in ("http", "https") and url.hostname and url.username is None
            and url.path in ("", "/") and not url.query and not url.fragment
        )
        url.port
    except ValueError:
        valid_origin = False
    if not valid_origin:
        parser.error("--base-url must be an HTTP or HTTPS origin")
    if (args.require_spend_date_path or args.require_spend_lane) and not args.spend_date:
        parser.error("dated spend requirements need --spend-date")
    units = [args.receive_unit, args.daemon_unit]
    if args.push_unit is not None:
        units.append(args.push_unit)
    if len(set(units)) != len(units):
        parser.error("receive, daemon, and push units must be distinct")
    return args


def main(argv=None):
    args = parse_args(argv)
    token = ""
    try:
        token = load_token(args.token_file)
        probe = HttpProbe(args.base_url, token, args.no_proxy)
        # Serialize deployments sharing the binary directory across baseline and rollback.
        directory = os.open(args.binary.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            try:
                fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise DeployError("a deployment is already running in the binary directory") from None
            return cutover(args, probe)
        finally:
            os.close(directory)
    except (Exception, KeyboardInterrupt) as error:
        detail = str(error) or type(error).__name__
        print(redact(f"Pre-swap checks failed: {detail}", token), file=sys.stderr, flush=True)
        return 1


if __name__ == "__main__":
    sys.exit(main())
