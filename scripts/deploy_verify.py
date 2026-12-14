#!/usr/bin/env python3
"""Replace a live Semon binary and roll back on verification failure.

Use --seed-first --analytics-store PATH to wait for the materializer to publish
canonical spend snapshots before restarting the receiver. Repeat
--exclude-machine ID to skip retired or duplicate received enrollments without
deleting their files. Repeat --seed-env KEY=VALUE for seed unit environment settings.
"""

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
import stat
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from http.client import HTTPException
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


ANALYTICS = "/api/analytics"
CHECKPOINTS = f"{ANALYTICS}/checkpoints"
COMPLETENESS = f"{ANALYTICS}/completeness"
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
    "cache_unknown_tokens", "cache_unknown_steps", "cache_estimated_usd",
    "cache_estimated_tokens", "cache_estimated_steps", "cache_range_only_tokens",
    "cache_range_only_steps", "total_tokens",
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


def unit_properties(unit, *keys, timeout=None):
    command = ["systemctl", "--user", "show"]
    for key in keys:
        command.extend(("-p", key))
    output = run_command(*command, "--", unit, timeout=timeout)
    return dict(line.split("=", 1) for line in output.splitlines() if "=" in line)


def receiver_cpu_stat(unit, timeout):
    try:
        group = run_command("systemctl", "--user", "show", "-p", "ControlGroup",
                            "--value", "--", unit, timeout=timeout).strip()
    except (DeployError, OSError, subprocess.TimeoutExpired):
        return None
    path = Path(group)
    if not path.is_absolute() or not path.name or ".." in path.parts:
        return None
    return Path("/sys/fs/cgroup") / group.lstrip("/") / "cpu.stat"


def read_cpu_usage_usec(path):
    if path is None:
        return None
    try:
        for line in path.read_text(encoding="ascii").splitlines():
            fields = line.split()
            if len(fields) == 2 and fields[0] == "usage_usec" and fields[1].isdecimal():
                return int(fields[1])
    except (OSError, ValueError):
        return None
    return None


def cpu_delta_ms(before, after):
    if before is None or after is None or after < before:
        return None
    return (after - before) / 1000


def summarize_reads(reads):
    if not reads or any(read is None for read in reads):
        return None
    return {
        "reads": len(reads), "min": round(min(reads), 3),
        "p50": round(statistics.median(reads), 3), "max": round(max(reads), 3),
    }


def restart(unit, *, timeout=None):
    run_command("systemctl", "--user", "restart", "--", unit, timeout=timeout)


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
               cold_spend_timeout=None, cold_spend_budget_ms=None, cpu_stat=None,
               cold_spend_cpu_budget_ms=None, metrics=None,
               cold_context_alerts_timeout=None, sleep_fn=None):
    if sleep_fn is None:
        sleep_fn = time.sleep
    startup_deadline = time.monotonic() + ready_timeout
    worker_deadline = None
    cold_spend_ms = cold_spend_cpu_ms = None
    while True:
        try:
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
        ready = report.get("queryWorkerReady")
        if ready is True:
            # Context-alert verification is deliberately outside both cold spend
            # measurements, and its timeout is independent of the startup deadline.
            if cold_context_alerts_timeout is not None:
                verify_context_alerts(probe, CONTEXT_ALERTS,
                                      cold_context_alerts_timeout, "24h")
            if cold_spend_timeout is not None:
                before = read_cpu_usage_usec(cpu_stat)
                started = time.monotonic()
                try:
                    verify_spend(probe, SPEND, cold_spend_timeout, "today")
                finally:
                    cold_spend_ms = (time.monotonic() - started) * 1000
                    cold_spend_cpu_ms = cpu_delta_ms(before, read_cpu_usage_usec(cpu_stat))
                    if metrics is not None:
                        metrics["cold_spend_ms"] = round(cold_spend_ms, 3)
                        metrics["cold_spend_cpu_ms"] = cold_spend_cpu_ms
                if cold_spend_budget_ms is not None and cold_spend_ms >= cold_spend_budget_ms:
                    cpu = (f"{cold_spend_cpu_ms:.3f} ms" if cold_spend_cpu_ms is not None
                           else "unverified")
                    raise DeployError(f"cold canonical spend took {cold_spend_ms:.3f} ms, "
                                      f"cpu={cpu}; expected less than {cold_spend_budget_ms:g} ms")
                if cold_spend_cpu_budget_ms is not None and (
                        cold_spend_cpu_ms is None or cold_spend_cpu_ms > cold_spend_cpu_budget_ms):
                    cpu = (f"{cold_spend_cpu_ms:.3f} ms" if cold_spend_cpu_ms is not None
                           else "unverified")
                    raise DeployError(f"cold canonical spend cpu={cpu}; expected at most "
                                      f"{cold_spend_cpu_budget_ms:g} ms")
            return cold_spend_ms, cold_spend_cpu_ms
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


def seed_exec_start(unit):
    # systemctl show flattens argv into text. Read the same property over D-Bus
    # to preserve argument boundaries, empty arguments, and execution flags.
    service = "org.freedesktop.systemd1"
    bus = ("busctl", "--user", "--json=short")
    try:
        unit_path, = json_object(run_command(
            *bus, "call", service, "/org/freedesktop/systemd1",
            service + ".Manager", "LoadUnit", "s", unit,
        ))["data"]
        command, = json_object(run_command(
            *bus, "get-property", service, unit_path, service + ".Service", "ExecStartEx",
        ))["data"]
        executable, argv, flags = command[:3]
        if not executable or not argv:
            raise ValueError
        prefixes = {"ignore-failure": "-", "privileged": "+", "no-setuid": "!",
                    "ambient": "!!", "no-env-expand": ":"}
        prefix = "".join(prefixes[flag] for flag in flags)
    except (KeyError, TypeError, ValueError):
        raise DeployError(f"{unit} needs one supported ExecStart command") from None
    return prefix, executable, argv


def systemd_quote(value):
    # The manager has already expanded specifiers in ExecStartEx. Preserve
    # literal percent signs when parsing the generated directive again.
    return json.dumps(value.replace("%", "%%"), ensure_ascii=False)


def atomic_write(path, content, mode):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as target:
        staged = Path(target.name)
        try:
            target.write(content)
            os.fchmod(target.fileno(), mode)
            target.close()
            os.replace(staged, path)
        finally:
            staged.unlink(missing_ok=True)


@dataclass
class SeedDropIn:
    path: Path
    previous: bytes | None
    previous_mode: int
    updated: bytes

    def install(self):
        atomic_write(self.path, self.updated, 0o600)

    def restore(self):
        if self.previous is None:
            self.path.unlink(missing_ok=True)
        else:
            atomic_write(self.path, self.previous, self.previous_mode)


def prepare_seed_drop_in(args):
    if not (args.exclude_machine or args.seed_env):
        return None
    config = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
    path = config / "systemd" / "user" / f"{args.daemon_unit}.d" / args.seed_drop_in_name
    try:
        metadata = path.lstat()
    except FileNotFoundError:
        previous, mode = None, 0o600
    else:
        if not stat.S_ISREG(metadata.st_mode):
            raise DeployError(f"seed drop-in is not a regular file: {path}")
        previous, mode = path.read_bytes(), stat.S_IMODE(metadata.st_mode)

    directives = []
    if args.exclude_machine:
        prefix, executable, argv = seed_exec_start(args.daemon_unit)
        existing = {value for flag, value in zip(argv, argv[1:]) if flag == "--exclude-machine"}
        missing = dict.fromkeys(machine for machine in args.exclude_machine if machine not in existing)
        if missing:
            if argv[0] == executable:
                command_args = argv[1:]
            else:
                prefix += "@"
                command_args = list(argv)
            for machine in missing:
                command_args.extend(("--exclude-machine", machine))
            command = [prefix + systemd_quote(executable), *map(systemd_quote, command_args)]
            directives.extend(("ExecStart=", "ExecStart=" + " ".join(command)))
    environment = [f"Environment={systemd_quote(f'{key}={value}')}" for key, value in args.seed_env]
    if not directives and environment and previous:
        suffix = ("\n" + "\n".join(environment) + "\n").encode()
        if previous.endswith(suffix):
            return None
    directives.extend(environment)
    if directives:
        block = ("[Service]\n" + "\n".join(directives) + "\n").encode()
        if previous is not None and previous.endswith(block):
            return None
        # Retain existing settings, including exclusions which came from this
        # very drop-in. The appended section takes effect last within the file.
        updated = previous + b"\n\n" + block if previous else block
        return SeedDropIn(path, previous, mode, updated)
    return None


def verify_file_mode(path, mode, file_type):
    metadata = path.lstat()
    if not file_type(metadata.st_mode):
        expected = "directory" if file_type is stat.S_ISDIR else "regular file"
        raise DeployError(f"{path} must be a {expected}")
    actual = stat.S_IMODE(metadata.st_mode)
    if actual != mode:
        raise DeployError(f"{path} must have mode {mode:04o}, got {actual:04o}")


def read_seed_generation(path, canonical=None):
    verify_file_mode(path, 0o600, stat.S_ISREG)
    report = json_object(path.read_bytes())
    generation = report.get("manifest_generation")
    if type(generation) is not int or generation < 0:
        raise DeployError(f"{path} must contain a valid manifest_generation")
    if canonical:
        payload = report.get("payload")
        if (type(report.get("schema_version")) is not int or report["schema_version"] != 1
                or not isinstance(payload, dict) or not isinstance(report.get("route_inputs"), dict)):
            raise DeployError(f"{path} must contain a valid spend snapshot envelope")
        try:
            for key in ("as_of", "evaluated_at", "generated_at"):
                if utc_stamp(payload, key) != utc_stamp(report, key):
                    raise DeployError(f"spend envelope {key} differs from its payload")
            verify_spend_report(payload, SPEND, canonical)
        except DeployError as error:
            raise DeployError(f"{path}: {error}") from None
    return generation


def verify_seed_files(store):
    analytics = store if (store / "materialize-watermark.json").exists() else store / "analytics"
    directory = analytics / "published" / "spend"
    verify_file_mode(directory, 0o700, stat.S_ISDIR)
    generations = [
        read_seed_generation(directory / f"{name}-utc.json", name)
        for name in ("today", "7d", "30d")
    ]
    generation = generations[0]
    if any(value != generation for value in generations):
        raise DeployError(f"spend snapshot manifest generations disagree: {generations}")
    watermark = read_seed_generation(analytics / "materialize-watermark.json")
    if watermark < generation:
        raise DeployError(f"watermark generation {watermark} is behind spend generation {generation}")
    return generation


def wait_seed(unit, store, restart_epoch, deadline):
    invocation_id = None
    last_issue = "no fresh spend_snapshot_published entry"
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            properties = unit_properties(
                unit, "ActiveState", "SubState", "NRestarts", "InvocationID", timeout=remaining,
            )
            verify_active(unit, properties)
            verify_restarts(unit, properties)
            current_id = properties.get("InvocationID", "")
            if not re.fullmatch(r"[0-9a-f]{32}", current_id) or current_id == "0" * 32:
                raise DeployError(f"{unit} has no valid InvocationID")
            if invocation_id is not None and current_id != invocation_id:
                raise DeployError(f"{unit} invocation changed during seed verification")
            invocation_id = current_id
            if (remaining := deadline - time.monotonic()) <= 0:
                break
            command = [
                "journalctl", "--user", "-u", unit, "--since", f"@{restart_epoch}",
                f"_SYSTEMD_INVOCATION_ID={invocation_id}", "--output=cat", "--no-pager",
            ]
            journal = subprocess.run(command, capture_output=True, text=True, timeout=remaining)
        except subprocess.TimeoutExpired:
            break
        if journal.returncode not in (0, 1):
            raise DeployError(f"journalctl exited {journal.returncode}: {journal.stderr.strip()[:300]}")
        publications = [
            (int(match[1]), line) for line in journal.stdout.splitlines()
            if (match := re.match(r"spend_snapshot_published\s+.*\bmanifest_generation=(\d+)\b", line))
        ]
        if publications:
            try:
                generation = verify_seed_files(store)
            except (DeployError, OSError) as error:
                last_issue = str(error)
            else:
                last_issue = f"no fresh spend_snapshot_published entry for generation {generation}"
                for published_generation, line in reversed(publications):
                    if published_generation == generation and time.monotonic() < deadline:
                        return line
        if (remaining := deadline - time.monotonic()) > 0:
            time.sleep(min(5, remaining))
    raise DeployError(f"{unit} seed verification timed out: {last_issue}")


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
        "digest.markdown_lines": {
            "count": len(lines),
            "cache_estimate_label": any(
                isinstance(line, str) and line.startswith("Estimated (cache split from backtest):")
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
    verify_spend_report(json_object(body), path, canonical)
    return body


def verify_spend_report(report, path, canonical):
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


def daemon_reload():
    run_command("systemctl", "--user", "daemon-reload")


def seed_cutover(args, probe, range_path, metrics):
    print("Restarting materialization daemon to seed spend snapshots", flush=True)
    deadline = time.monotonic() + args.seed_timeout_secs
    seed_start_utc = int(time.time())
    restart(args.daemon_unit, timeout=args.seed_timeout_secs)
    publication = wait_seed(args.daemon_unit, args.analytics_store, seed_start_utc, deadline)

    restart(args.receive_unit)
    cpu_stat = receiver_cpu_stat(args.receive_unit, args.probe_timeout)
    wait_ready(
        probe, args.ready_timeout, args.probe_timeout,
        worker_ready_timeout=args.worker_ready_timeout,
        cold_spend_timeout=(args.probe_timeout if args.no_spend_budgets
                            else args.cold_spend_timeout),
        cold_spend_budget_ms=args.spend_cold_budget_ms,
        cold_context_alerts_timeout=(args.cold_spend_timeout
                                     if args.verify_context_alerts else None),
        cpu_stat=cpu_stat,
        cold_spend_cpu_budget_ms=args.spend_cold_cpu_budget_ms,
        metrics=metrics,
    )
    verify_receive(args, probe, range_path)
    probe(COMPLETENESS, timeout_secs=args.probe_timeout)
    reads = []
    cpu_reads = []
    for _ in range(5):
        before = read_cpu_usage_usec(cpu_stat)
        started = time.monotonic()
        verify_spend(probe, SPEND, args.probe_timeout, "today")
        reads.append((time.monotonic() - started) * 1000)
        cpu_reads.append(cpu_delta_ms(before, read_cpu_usage_usec(cpu_stat)))
        metrics["canonical_spend_ms"] = summarize_reads(reads)
        metrics["canonical_spend_cpu_ms"] = summarize_reads(cpu_reads)
    warm_p50 = statistics.median(reads)
    if args.spend_warm_p50_budget_ms is not None and warm_p50 >= args.spend_warm_p50_budget_ms:
        raise DeployError(f"warm canonical spend p50 was {warm_p50:.3f} ms, expected less than "
                          f"{args.spend_warm_p50_budget_ms:g} ms")
    for unit in (args.daemon_unit, args.receive_unit):
        verify_running_binary(unit, args.binary, args.expected_candidate_sha256)
    verify_push_inactive(args.push_unit)
    summary = {
        "status": "verified",
        "installed_sha256": args.expected_candidate_sha256,
        "seed_start_utc": seed_start_utc,
        "spend_snapshot_published": redact(publication, probe.token),
        **metrics,
    }
    print(json.dumps(summary, sort_keys=True), flush=True)


def rollback(args, probe, daemon_restart_attempted, *, drop_in=None):
    errors = []
    if drop_in is not None:
        for label, restore in (("seed drop-in restore", drop_in.restore),
                               ("daemon-reload", daemon_reload)):
            try:
                restore()
            except Exception as error:
                errors.append(f"{label}: {error}")
    try:
        swap(args.rollback, args.binary, args.expected_rollback_sha256)
    except Exception as error:
        errors.append(f"rollback binary: {error}")
        raise DeployError("; ".join(errors)) from None
    units = [args.receive_unit]
    if args.seed_first:
        units.insert(0, args.daemon_unit)
    elif daemon_restart_attempted:
        units.append(args.daemon_unit)
    for unit in units:
        try:
            restart(unit)
        except Exception as error:
            errors.append(f"{unit} restart: {error}")
    if args.seed_first or daemon_restart_attempted:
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
    if not (args.seed_first or daemon_restart_attempted):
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
    drop_in = prepare_seed_drop_in(args) if args.seed_first else None
    drop_in_attempted = False
    binary_replaced = False
    daemon_restart_attempted = False
    metrics = {"cold_spend_ms": None, "cold_spend_cpu_ms": None,
               "canonical_spend_ms": None, "canonical_spend_cpu_ms": None}

    def mark_binary_replaced():
        nonlocal binary_replaced
        binary_replaced = True

    try:
        swap(args.candidate, args.binary, args.expected_candidate_sha256,
             before_replace=mark_binary_replaced)
        if args.seed_first:
            if drop_in is not None:
                drop_in_attempted = True
                drop_in.install()
                daemon_reload()
            seed_cutover(args, probe, range_path, metrics)
            return 0
        restart(args.receive_unit)
        wait_ready(probe, args.ready_timeout, args.probe_timeout,
                   worker_ready_timeout=args.worker_ready_timeout,
                   cold_spend_timeout=args.cold_spend_timeout,
                   cold_context_alerts_timeout=(args.cold_spend_timeout
                                                if args.verify_context_alerts else None),
                   metrics=metrics)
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
        report.update(metrics)
        try:
            rollback(args, probe, daemon_restart_attempted,
                     drop_in=drop_in if drop_in_attempted else None)
        except (Exception, KeyboardInterrupt) as rollback_error:
            report.update(rollback="failed",
                          rollback_failure=str(rollback_error) or type(rollback_error).__name__)
        else:
            report["rollback"] = "verified"
        safe_report = {key: redact(value, probe.token) if isinstance(value, str) else value
                       for key, value in report.items()}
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


def milliseconds_arg(value):
    milliseconds = float(value)
    if not math.isfinite(milliseconds) or milliseconds <= 0:
        raise argparse.ArgumentTypeError("expected positive finite milliseconds")
    return milliseconds


def env_arg(value):
    key, separator, expected = value.partition("=")
    if not separator or not re.fullmatch(r"[a-zA-Z_][a-zA-Z_0-9]*", key):
        raise argparse.ArgumentTypeError("expected an environment requirement as KEY=VALUE")
    return key, expected


def seed_env_arg(value):
    if re.search(r"[\x00-\x1f\x7f]", value):
        raise argparse.ArgumentTypeError("seed environment settings cannot contain control characters")
    return env_arg(value)


def machine_arg(value):
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]*", value):
        raise argparse.ArgumentTypeError("expected a machine ID or hostname without whitespace")
    return value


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
    parser.add_argument("--daemon-unit", help="Materializer user service (default: %(default)s)",
                        default="semon-materialize-daemon.service")
    parser.add_argument("--push-unit", help="Verify this user unit is inactive")
    parser.add_argument("--seed-first", action="store_true",
                        help="Wait for spend publication before restarting the receiver")
    parser.add_argument("--seed-unit", help="Override --daemon-unit for a seed-first cutover")
    parser.add_argument("--seed-timeout-secs", type=seconds_arg,
                        help="Time limit for seed restart and publication (default: 360)")
    parser.add_argument("--analytics-store", type=Path,
                        help="Store root or its analytics directory, required with --seed-first")
    parser.add_argument("--seed-drop-in-name",
                        help="Seed unit drop-in filename (default: 70-spend-snapshots.conf)")
    parser.add_argument("--exclude-machine", action="append", default=[], type=machine_arg,
                        metavar="ID", help="Skip a retired or duplicate received machine in seed "
                        "materialization sweeps without deleting its files (repeatable)")
    parser.add_argument("--seed-env", action="append", default=[], type=seed_env_arg,
                        metavar="KEY=VALUE", help="Set a seed unit environment variable (repeatable)")
    parser.add_argument("--spend-cold-budget-ms", type=milliseconds_arg,
                        help="Exclusive first canonical spend latency limit")
    parser.add_argument("--spend-warm-p50-budget-ms", type=milliseconds_arg,
                        help="Exclusive median repeat canonical spend latency limit")
    parser.add_argument("--spend-cold-cpu-budget-ms", type=milliseconds_arg,
                        help="Inclusive whole receiver cgroup CPU limit for cold spend")
    parser.add_argument("--no-spend-budgets", action="store_true",
                        help="Measure spend reads without latency or CPU budgets (seed-first only)")
    parser.add_argument("--require-env", action="append", default=[], type=env_arg,
                        metavar="KEY=VALUE", help="Require a receive-unit environment setting")
    parser.add_argument("--spend-date", type=date_arg, metavar="YYYY-MM-DD")
    parser.add_argument("--range-tz", default="Asia/Shanghai")
    parser.add_argument("--require-spend-date-path", action="append", default=[],
                        help="Require a dotted JSON field on the dated spend response")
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
    if args.require_spend_date_path and not args.spend_date:
        parser.error("dated spend requirements need --spend-date")
    if args.seed_first:
        if args.analytics_store is None:
            parser.error("--seed-first requires --analytics-store")
        if args.seed_unit is not None:
            args.daemon_unit = args.seed_unit
        if not re.fullmatch(r"[a-zA-Z0-9_:.@-]+\.service", args.daemon_unit):
            parser.error("the seed unit must be a systemd .service name")
        if args.seed_drop_in_name is None:
            args.seed_drop_in_name = "70-spend-snapshots.conf"
        if not re.fullmatch(r"[a-zA-Z0-9_-][a-zA-Z0-9_.-]*\.conf", args.seed_drop_in_name):
            parser.error("--seed-drop-in-name must be a .conf filename")
        if args.seed_timeout_secs is None:
            args.seed_timeout_secs = 360
        if args.no_spend_budgets:
            if any(value is not None for value in (args.spend_cold_budget_ms,
                    args.spend_warm_p50_budget_ms, args.spend_cold_cpu_budget_ms)):
                parser.error("--no-spend-budgets conflicts with spend budget options")
        else:
            if args.spend_cold_budget_ms is None:
                args.spend_cold_budget_ms = 250
            if args.spend_warm_p50_budget_ms is None:
                args.spend_warm_p50_budget_ms = 10
            if args.spend_cold_cpu_budget_ms is None:
                args.spend_cold_cpu_budget_ms = 20
    elif (any(value is not None for value in (args.seed_unit, args.seed_timeout_secs,
          args.analytics_store, args.seed_drop_in_name, args.spend_cold_budget_ms,
          args.spend_warm_p50_budget_ms, args.spend_cold_cpu_budget_ms))
          or args.exclude_machine or args.seed_env):
        parser.error("seed options require --seed-first")
    elif args.no_spend_budgets:
        parser.error("--no-spend-budgets requires --seed-first")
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
