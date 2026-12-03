#!/usr/bin/env python3
"""Classify changes for Rust CI, Viewer UI, and the /manage deploy gate."""

import json
import os
import re
import subprocess
import sys
from http.client import HTTPException
from pathlib import Path
from urllib.parse import quote, urlencode, urlsplit
from urllib.request import Request, urlopen

# Inputs that only the Viewer browser suites exercise in full.
VIEWER_PREFIXES = (
    b"ui/",
    b"tests/ui/",
    b".github/scripts/",
    b".github/workflows/ui.yml",
    b"crates/semon-sessions/src/viewer",
    b"crates/semon-sessions/tests/viewer_server.rs",
)

MANAGE_PREFIXES = (
    b"ui/",
    b"crates/semon-push/",
    b"crates/semon-sessions/",
    b"vendor/tiny_http/",
)
MANAGE_PATHS = {
    b"crates/semon-cli/src/main.rs",
    b"crates/semon-cli/Cargo.toml",
    b"Cargo.toml",
    b"Cargo.lock",
    b"tests/ui/manage-dashboard.mjs",
    b"tests/ui/lib.mjs",
    b"tests/ui/fixture.mjs",
    b"tests/ui/launch-options.mjs",
    b"tests/ui/fontconfig.conf",
    b"tests/ui/fixtures/manage-snapshot.json",
    b"tests/ui/package.json",
    b"tests/ui/package-lock.json",
    b".github/manage-deploy.yml",
    b".github/scripts/verify-manage-deploy.sh",
    b".github/scripts/should-run-expensive-ci.py",
    b".github/workflows/release-binary.yml",
}


def changed_paths(
    base: str, head: str, repository: Path | None = None, *, use_merge_base: bool = True
) -> list[bytes]:
    prefix = ["git"] if repository is None else ["git", "-C", str(repository)]
    if use_merge_base:
        base = subprocess.run(
            [*prefix, "merge-base", base, head], check=True, capture_output=True
        ).stdout.decode("ascii").strip()
    result = subprocess.run(
        [
            *prefix,
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            head,
            "--",
        ],
        check=True,
        capture_output=True,
    )
    return [path for path in result.stdout.split(b"\0") if path]


def is_docs(path: bytes) -> bool:
    # Rust embeds docs/shell.md and tests its Classes contract against the CSS.
    return path != b"docs/shell.md" and (path.endswith(b".md") or path.startswith(b"docs/"))


def run_expensive(paths: list[bytes]) -> bool:
    return not paths or not all(is_docs(path) for path in paths)


def viewer_tier(paths: list[bytes]) -> str:
    if not paths or any(path.startswith(VIEWER_PREFIXES) for path in paths):
        return "full"
    if all(is_docs(path) for path in paths):
        return "none"
    return "smoke"


def is_manage_path(path: bytes) -> bool:
    return not is_docs(path) and (
        path in MANAGE_PATHS or path.startswith(MANAGE_PREFIXES)
    )


def github_items(url: str, token: str, key: str) -> list[dict]:
    request = Request(url, headers={"Accept": "application/vnd.github+json"})
    request.add_unredirected_header("Authorization", f"Bearer {token}")
    with urlopen(request, timeout=15) as response:
        if response.geturl() != url:
            raise ValueError("unexpected GitHub API redirect")
        items = json.load(response)[key]
    if not isinstance(items, list):
        raise ValueError("unexpected GitHub API response")
    return items


def verified_manage_base(head: str) -> str | None:
    api_url = os.environ["GITHUB_API_URL"].rstrip("/")
    token = os.environ["GITHUB_TOKEN"].strip()
    repo = os.environ["GITHUB_REPOSITORY"]
    branch = os.environ["GITHUB_REF_NAME"]
    workflow = os.environ["MANAGE_WORKFLOW_FILE"]
    verify_job = os.environ["MANAGE_VERIFY_JOB"]
    api = urlsplit(api_url)
    if api.scheme != "https" or not api.hostname:
        raise ValueError("GitHub API URL must use HTTPS")
    if not all((token, repo, branch, workflow, verify_job)):
        raise ValueError("missing GitHub Actions settings")

    actions = f"{api_url}/repos/{repo}/actions"
    query = urlencode({"branch": branch, "status": "success", "per_page": 30})
    runs_url = f"{actions}/workflows/{quote(workflow, safe='')}/runs?{query}"
    runs = github_items(runs_url, token, "workflow_runs")
    candidates = 0
    # The Actions API lists workflow runs newest first.
    for run in runs:
        if run["event"] not in ("push", "workflow_dispatch"):
            continue
        candidate = run["head_sha"]
        if not isinstance(candidate, str) or not re.fullmatch(r"[a-fA-F0-9]{40}", candidate):
            continue
        ancestor = subprocess.run(
            ["git", "merge-base", "--is-ancestor", candidate, head], capture_output=True
        )
        if ancestor.returncode == 1:
            continue
        ancestor.check_returncode()
        run_id = run["id"]
        if type(run_id) is not int or run_id <= 0:
            raise ValueError("invalid GitHub Actions run ID")
        jobs = github_items(f"{actions}/runs/{run_id}/jobs?per_page=100", token, "jobs")
        if any(job["name"] == verify_job and job["conclusion"] == "success" for job in jobs):
            return candidate
        candidates += 1
        if candidates == 20:
            break
    return None


def classify(event: str, base: str, head: str) -> tuple[bool, str, bool]:
    if event == "pull_request":
        paths = changed_paths(base, head)
        manage = not paths or any(map(is_manage_path, paths))
        return run_expensive(paths), viewer_tier(paths), manage
    if event == "push" and head:
        try:
            verified = verified_manage_base(head)
            if verified is not None:
                paths = changed_paths(verified, head, use_merge_base=False)
                return True, "full", any(map(is_manage_path, paths))
        except (
            KeyError, OSError, ValueError, TypeError, HTTPException, subprocess.CalledProcessError
        ) as error:
            print(
                f"/manage verification required: baseline lookup failed ({type(error).__name__})",
                file=sys.stderr,
            )
        else:
            print("/manage verification required: no verified ancestor found", file=sys.stderr)
    return True, "full", True


def should_run(event: str, base: str, head: str) -> bool:
    return classify(event, base, head)[0]


def main() -> None:
    expensive, tier, manage = classify(
        os.environ["GITHUB_EVENT_NAME"],
        os.environ.get("BASE_SHA", ""),
        os.environ.get("HEAD_SHA", ""),
    )
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        output.write(f"run_expensive={'true' if expensive else 'false'}\n")
        output.write(f"viewer_tier={tier}\n")
        output.write(f"run_manage={'true' if manage else 'false'}\n")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, subprocess.CalledProcessError, UnicodeError) as error:
        print(f"CI change classification failed: {error}", file=sys.stderr)
        raise
