#!/usr/bin/env bash
set -euo pipefail

bin=${1:-target/release/semon}
if [[ ! -f "$bin" || ! -x "$bin" ]]; then
  printf 'Staged semon binary is missing or not executable: %s\n' "$bin" >&2
  exit 1
fi
bin=$(realpath -- "$bin")

scratch=$(mktemp -d)
receiver_pid=
cleanup() {
  if [[ -n "$receiver_pid" ]]; then
    kill "$receiver_pid" 2>/dev/null || true
    wait "$receiver_pid" 2>/dev/null || true
  fi
  rm -rf -- "$scratch"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$scratch"/{home,config,state}
# Keep the browser's HOME so Playwright can find the installed Chromium.
HOME="$scratch/home" XDG_CONFIG_HOME="$scratch/config" XDG_STATE_HOME="$scratch/state" \
  SEMON_PRICING_REFRESH=off "$bin" receive --dir "$scratch/recv" --listen 127.0.0.1:0 \
  >"$scratch/receive.log" 2>&1 &
receiver_pid=$!

url=
for ((attempt = 0; attempt < 75; attempt++)); do
  url=$(grep -m1 -oE 'http://127\.0\.0\.1:[0-9]+' "$scratch/receive.log" || true)
  [[ -z "$url" ]] || break
  kill -0 "$receiver_pid" 2>/dev/null || break
  sleep 0.2
done
if [[ -z "$url" ]]; then
  printf 'Staged semon receiver did not start\n' >&2
  cat "$scratch/receive.log" >&2
  exit 1
fi

assert_snapshot_write_denied() {
  local status
  status=$(curl --silent --show-error --max-time 5 --output /dev/null --write-out '%{http_code}' \
    --header 'Content-Type: application/json' --data-binary @tests/ui/fixtures/manage-snapshot.json \
    "$@" "$url/v1/manage/snapshot")
  if [[ "$status" != 401 && "$status" != 403 ]]; then
    printf 'Expected snapshot write to be denied, got HTTP %s\n' "$status" >&2
    return 1
  fi
}
assert_snapshot_write_denied
assert_snapshot_write_denied --header 'Authorization: Bearer invalid-snapshot-token'

SEMON_TOKEN=$("$bin" token --dir "$scratch/recv")
SEMON_MANAGE_TOKEN=$("$bin" token --dir "$scratch/recv" --snapshot)
SEMON_BASE=$url
SEMON_UI_OUT=${SEMON_UI_OUT:-$scratch/out}
mkdir -p "$SEMON_UI_OUT"
SEMON_UI_OUT=$(cd "$SEMON_UI_OUT" && pwd)
export SEMON_BASE SEMON_TOKEN SEMON_MANAGE_TOKEN SEMON_UI_OUT

cd tests/ui
timeout 90s node manage-dashboard.mjs
