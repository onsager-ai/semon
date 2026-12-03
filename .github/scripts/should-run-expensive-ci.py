#!/usr/bin/env python3
"""Classify changes for Rust CI, Viewer UI, and the /manage deploy gate."""

import os
import subprocess
import sys
from pathlib import Path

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
    b"crates/semon-sessions/src/viewer",
    b"crates/semon-sessions/src/query/",
)
MANAGE_PATHS = {
    b"crates/semon-sessions/src/lib.rs",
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


def run_manage(paths: list[bytes]) -> bool:
    return not paths or any(
        not is_docs(path) and (path in MANAGE_PATHS or path.startswith(MANAGE_PREFIXES))
        for path in paths
    )


def classify(event: str, base: str, head: str) -> tuple[bool, str, bool]:
    if event == "pull_request":
        paths = changed_paths(base, head)
        return run_expensive(paths), viewer_tier(paths), run_manage(paths)
    if event == "push" and base and base.strip("0") and head:
        try:
            paths = changed_paths(base, head, use_merge_base=False)
        except subprocess.CalledProcessError:
            # The previous push tip may be unavailable, for example after a force push.
            pass
        else:
            return True, "full", run_manage(paths)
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
