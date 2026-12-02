#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: $0 --bin <semon-binary> --evidence-dir <new-output-dir> --candidate-sha <40-hex> --artifact-url <url> [--duhem-bin <path>]" >&2
  exit 2
}

BIN=
EVIDENCE=
CANDIDATE_SHA=
ARTIFACT_URL=
DUHEM_BIN=
while (($#)); do
  case "$1" in
    --bin) (($# >= 2)) || usage; BIN=$2; shift 2 ;;
    --evidence-dir) (($# >= 2)) || usage; EVIDENCE=$2; shift 2 ;;
    --candidate-sha) (($# >= 2)) || usage; CANDIDATE_SHA=$2; shift 2 ;;
    --artifact-url) (($# >= 2)) || usage; ARTIFACT_URL=$2; shift 2 ;;
    --duhem-bin) (($# >= 2)) || usage; DUHEM_BIN=$2; shift 2 ;;
    *) usage ;;
  esac
done
[[ -x "$BIN" && -n "$EVIDENCE" && "$CANDIDATE_SHA" =~ ^[0-9a-f]{40}$ && -n "$ARTIFACT_URL" ]] || usage
[[ ! -e "$EVIDENCE" ]] || { echo "evidence directory already exists: $EVIDENCE" >&2; exit 2; }
if [[ -z "$DUHEM_BIN" ]]; then
  DUHEM_BIN=$(command -v duhem || true)
  [[ -n "$DUHEM_BIN" ]] || DUHEM_BIN="$HOME/.nvm/versions/node/v24.22.0/bin/duhem"
fi
[[ -x "$DUHEM_BIN" ]] || { echo "duhem executable not found: $DUHEM_BIN" >&2; exit 2; }

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
VD="$ROOT/.duhem/native-homes/duhem.yml"
FIXTURE=$(mktemp -d "${TMPDIR:-/tmp}/semon-native-homes.XXXXXX")
mkdir -p "$EVIDENCE"
cleanup() { rm -rf "$FIXTURE"; }
trap cleanup EXIT

mkdir -p "$FIXTURE/configured-claude/projects/fixture" "$FIXTURE/configured-codex/sessions/2026/10/03" "$FIXTURE/empty-home" "$FIXTURE/empty-proc" "$FIXTURE/bin"
sed 's/native-claude-compat/00000000-0000-4000-8000-000000000001/g' "$ROOT/tests/fixtures/compatibility/claude-2.1.288/initial-transcript.jsonl" > "$FIXTURE/configured-claude/projects/fixture/00000000-0000-4000-8000-000000000001.jsonl"
printf '{}' > "$FIXTURE/configured-claude/.claude.json"
sed 's/native-codex-compat/00000000-0000-4000-8000-000000000002/g' "$ROOT/tests/fixtures/compatibility/codex-0.159.0-alpha.3/initial-rollout.jsonl" > "$FIXTURE/configured-codex/sessions/2026/10/03/rollout-2026-10-03T07-49-53-00000000-0000-4000-8000-000000000002.jsonl"
ln -s "$BIN" "$FIXTURE/bin/semon"
(
  cd "$FIXTURE"
  sha256sum \
    configured-claude/projects/fixture/00000000-0000-4000-8000-000000000001.jsonl \
    configured-claude/.claude.json \
    configured-codex/sessions/2026/10/03/rollout-2026-10-03T07-49-53-00000000-0000-4000-8000-000000000002.jsonl > sources.sha256
)

DUHEM_VERSION=$("$DUHEM_BIN" --version)
[[ "$DUHEM_VERSION" == "duhem 0.9.7+d9e8654 (schema v0.9.7)" ]] || { echo "unexpected Duhem version: $DUHEM_VERSION" >&2; exit 2; }
"$DUHEM_BIN" validate "$VD"
rc=0
(
  cd "$FIXTURE"
  "$DUHEM_BIN" run "$VD" --no-live --no-env-file --reporter json --db "$EVIDENCE/evidence.db"
) > "$EVIDENCE/report.json" || rc=$?
printf '%s\n' "$rc" > "$EVIDENCE/exit-code.txt"
VD_SHA=$(git -C "$ROOT" rev-parse HEAD):$(sha256sum "$VD" | cut -d' ' -f1)
UTC=$(date -u +%Y-%m-%dT%H:%M:%SZ)
jq -n \
  --arg timestamp "$UTC" \
  --arg candidate_sha "$CANDIDATE_SHA" \
  --arg artifact_url "$ARTIFACT_URL" \
  --arg vd_path "$VD" \
  --arg vd_sha "$VD_SHA" \
  --arg duhem_version "$DUHEM_VERSION" \
  --argjson exit_code "$rc" \
  '{timestamp_utc:$timestamp,candidate_sha:$candidate_sha,artifact_url:$artifact_url,vd_path:$vd_path,vd_sha:$vd_sha,duhem_version:$duhem_version,exit_code:$exit_code}' > "$EVIDENCE/metadata.json"
exit "$rc"
