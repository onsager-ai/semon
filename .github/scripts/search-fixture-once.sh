#!/usr/bin/env bash
set +x
set -euo pipefail
umask 077
export LC_ALL=C

# Leave only the fixed status channel connected to the Actions log.
exec 3>&1
exec >/dev/null 2>&1

readonly release_sha=eadae8b721684e7cd94c0e6f9b321acf6e7f0e0a
readonly release_run=48272305694
readonly artifact_id=16269356408
readonly artifact_name=semon-linux-x86_64
readonly zip_sha=ac1e28d1a73709790b70fcee41511f9f401ac89c1f63dfeee34bd389144c344e
readonly exe_sha=cdd1437527461eef1599587b0d553e000efc9b8533c0a050618336df260d2175
readonly artifact_url="https://api.github.com/repos/onsager-ai/semon/actions/artifacts/$artifact_id"
readonly image=docker.io/library/ubuntu:26.04@sha256:59ece4bf6b7ecc5850550e13c2703fd252715fa4b0108bddb402651f68274c4c
readonly container=semon-search-fixture-once
scratch=
owns_container=0
stage='runner setup'

find_container() {
    timeout 10s docker container ls --all --filter "name=^/$container$" --format '{{.ID}}'
}

cleanup() {
    local result=$? existing cleanup_ok=1
    trap - EXIT
    trap '' INT TERM
    set +e
    if ((owns_container)); then
        timeout 15s docker container rm --force --volumes "$container"
        existing=$(find_container) && [[ -z $existing ]] || cleanup_ok=0
    fi
    if [[ -n $scratch ]]; then
        rm -rf -- "$scratch" && [[ ! -e $scratch ]] || cleanup_ok=0
    fi
    if ((cleanup_ok)); then
        printf '%s\n' 'PASS runner cleanup' >&3
    else
        printf '%s\n' 'FAIL runner cleanup' >&3
    fi
    if ((result != 0)); then
        printf 'FAIL %s\n' "$stage" >&3
    fi
    if ((!cleanup_ok)); then
        exit 1
    fi
    exit "$result"
}

trap cleanup EXIT
trap 'exit 1' INT TERM
scratch=$(mktemp -d "${RUNNER_TEMP:?}/semon-search.XXXXXXXX")
artifact_token=${GH_TOKEN:?}
unset GH_TOKEN

get_artifact() {
    # curl drops Authorization on redirects to a different origin.
    curl -q --fail --silent --location --proto '=https' --proto-redir '=https' \
        --max-time 75 --header @- --output "$2" "$artifact_url$1" \
        <<< "Authorization: Bearer $artifact_token"
}

stage='artifact metadata'
get_artifact '' "$scratch/metadata.json"
jq -e --argjson id "$artifact_id" --argjson run "$release_run" --arg name "$artifact_name" \
    --arg sha "$release_sha" --arg digest "sha256:$zip_sha" \
    '.id == $id and .name == $name and .expired == false and .digest == $digest and
     .workflow_run.id == $run and .workflow_run.head_sha == $sha' "$scratch/metadata.json"

stage='artifact ZIP and executable'
get_artifact /zip "$scratch/artifact.zip"
unset artifact_token
printf '%s  %s\n' "$zip_sha" "$scratch/artifact.zip" | sha256sum --check --status
[[ $(unzip -Z1 "$scratch/artifact.zip") == semon ]]
unzip -p "$scratch/artifact.zip" semon > "$scratch/semon"
printf '%s  %s\n' "$exe_sha" "$scratch/semon" | sha256sum --check --status
chmod 0755 "$scratch/semon"
printf '%s\n' 'PASS artifact metadata and digests' >&3

stage='executable ELF metadata'
readelf -h -l -d -V "$scratch/semon" > "$scratch/elf"
grep -Eq 'Class:[[:space:]]+ELF64' "$scratch/elf"
grep -Eq 'Machine:[[:space:]]+Advanced Micro Devices X86-64' "$scratch/elf"
grep -Fq '[Requesting program interpreter: /lib64/ld-linux-x86-64.so.2]' "$scratch/elf"
grep -Fq 'Shared library: [libc.so.6]' "$scratch/elf"
grep -Eq 'Name: GLIBC_[0-9]' "$scratch/elf"
printf '%s\n' 'PASS executable ELF metadata' >&3

stage='container image'
timeout 120s docker pull --platform=linux/amd64 "$image"
docker image inspect "$image" | jq -e --arg digest "${image#*@}" \
    'length == 1 and .[0].Os == "linux" and .[0].Architecture == "amd64" and
     any(.[0].RepoDigests[]; endswith("@" + $digest))'
printf '%s\n' 'PASS container image digest and platform' >&3

stage='fixture helper build'
CGO_ENABLED=0 GOOS=linux GOARCH=amd64 GOTOOLCHAIN=local GOENV=off GOWORK=off \
    GOTELEMETRY=off GOPROXY=off GOSUMDB=off GOCACHE="$scratch/go-cache" \
    timeout 90s go build -trimpath -o "$scratch/search-fixture" .github/scripts/search-fixture.go
chmod 0755 "$scratch/search-fixture"

stage='isolated container setup'
existing=$(find_container)
[[ -z $existing ]]
owns_container=1
docker create --name "$container" --pull=never --platform=linux/amd64 --network=none \
    --hostname fixture-origin --init --user=65532:65532 --cap-drop=ALL \
    --security-opt=no-new-privileges --log-driver=none --memory=1g --pids-limit=128 \
    --tmpfs /fixture:rw,nosuid,nodev,noexec,mode=0700,uid=65532,gid=65532,size=128m \
    --entrypoint /opt/search-fixture "$image"
docker cp "$scratch/semon" "$container:/opt/semon"
docker cp "$scratch/search-fixture" "$container:/opt/search-fixture"

stage='container execution'
# The helper reports only through its exit status. Discard all attached output.
start_status=0
timeout 180s docker start --attach "$container" || start_status=$?
if ((start_status == 124 || start_status == 137)); then
    exit 1
fi
state=$(docker container inspect --format '{{.State.Status}} {{.State.ExitCode}}' "$container")
case $state in
    'exited 0') [[ $start_status == 0 ]] ;;
    'exited 10') stage='container loader, symbols, and version'; exit 1 ;;
    'exited 11') stage='synthetic fixture setup'; exit 1 ;;
    'exited 12') stage='receiver readiness'; exit 1 ;;
    'exited 13') stage='synthetic pairing'; exit 1 ;;
    'exited 14') stage='sender pass and received manifest'; exit 1 ;;
    'exited 15') stage='search index pass'; exit 1 ;;
    'exited 16') stage='CLI search and fleet status'; exit 1 ;;
    'exited 17') stage='HTTP search and fleet status'; exit 1 ;;
    'exited 18') stage='MCP search and fleet status'; exit 1 ;;
    'exited 19') stage='fixture processes and scratch cleanup'; exit 1 ;;
    *) exit 1 ;;
esac
printf '%s\n' 'PASS container loader, symbols, and version' \
    'PASS pairing, sender pass, received manifest, and index pass' \
    'PASS CLI, HTTP, and MCP search, fleet status, and scope denials' \
    'PASS fixture processes and scratch cleanup' >&3
