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
if [[ ${RUNNER_TEMP:-} != /* || $RUNNER_TEMP == / || ! -d $RUNNER_TEMP || ! -w $RUNNER_TEMP || ! -x $RUNNER_TEMP ||
      ! ${GITHUB_RUN_ID:-} =~ ^[1-9][0-9]*$ || ! ${GITHUB_RUN_ATTEMPT:-} =~ ^[1-9][0-9]*$ ]]; then
    printf '%s\n' 'FAIL runner setup' >&3
    exit 1
fi
readonly run="semon-search-fixture-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
readonly owner_label="org.semon.search-fixture-run=$run"
readonly staging="$run-stage" container="$run-runtime" local_image="$run:local"
readonly scratch="${RUNNER_TEMP%/}/$run"
readonly fixture_tmpfs=rw,nosuid,nodev,noexec,mode=0700,uid=65532,gid=65532,size=128m
stage='runner setup'

find_containers() {
    timeout --kill-after=2s 8s docker container ls --all --no-trunc --format '{{.ID}}' "$@"
}

find_images() {
    timeout --kill-after=2s 8s docker image ls --all --no-trunc --format '{{.ID}}' "$@"
}

verify_docker_absent() {
    local existing clean=1
    existing=$(find_containers --filter "name=^/($container|$staging)$") && [[ -z $existing ]] || clean=0
    existing=$(find_containers --filter "label=$owner_label") && [[ -z $existing ]] || clean=0
    existing=$(find_images --filter "reference=$local_image") && [[ -z $existing ]] || clean=0
    existing=$(find_images --filter "label=$owner_label") && [[ -z $existing ]] || clean=0
    ((clean))
}

clean_resources() {
    local clean=1 ids id
    if ids=$(find_containers --filter "label=$owner_label"); then
        for id in $ids; do
            timeout --kill-after=2s 12s docker container rm --force --volumes "$id" || clean=0
        done
    else
        clean=0
    fi
    if ids=$(find_images --filter "label=$owner_label"); then
        for id in $ids; do
            timeout --kill-after=2s 12s docker image rm --no-prune "$id" || clean=0
        done
    else
        clean=0
    fi
    verify_docker_absent || clean=0
    if [[ -e $scratch || -L $scratch ]]; then
        # RUNNER_TEMP belongs to this hosted job. Refuse unexpected path types or owners.
        if [[ ! -L $scratch && -d $scratch && -O $scratch && $(stat -c %a -- "$scratch") == 700 ]]; then
            # A disconnected Docker client can leave a mutation in progress.
            [[ ! -e $scratch/docker-mutation ]] || clean=0
            rm -rf --one-file-system -- "$scratch" || clean=0
        else
            clean=0
        fi
    fi
    [[ -d $RUNNER_TEMP && -x $RUNNER_TEMP && ! -e $scratch && ! -L $scratch ]] || clean=0
    if ((clean)); then
        printf '%s\n' 'PASS runner cleanup' >&3
    else
        printf '%s\n' 'FAIL runner cleanup' >&3
        return 1
    fi
}

cleanup_on_exit() {
    local result=$? cleanup_result=0
    trap - EXIT
    trap '' INT TERM
    clean_resources || cleanup_result=$?
    if ((result != 0)); then
        printf 'FAIL %s\n' "$stage" >&3
        exit "$result"
    fi
    exit "$cleanup_result"
}

if [[ ${1:-} == --cleanup ]]; then
    clean_resources
    exit
fi

trap cleanup_on_exit EXIT
trap 'exit 1' INT TERM
verify_docker_absent
mkdir -m 0700 -- "$scratch"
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
timeout --kill-after=5s 120s docker pull --platform=linux/amd64 "$image"
base_id=$(timeout --kill-after=2s 8s docker image inspect "$image" | jq -er --arg digest "${image#*@}" '
    select(length == 1) | .[0] |
    select(.Os == "linux" and .Architecture == "amd64" and (.Config.Volumes // {} | length == 0) and
           any(.RepoDigests[]; endswith("@" + $digest))) | .Id')
[[ $base_id =~ ^sha256:[0-9a-f]{64}$ ]]
printf '%s\n' 'PASS container image digest and platform' >&3

stage='fixture helper build'
mkdir -- "$scratch/go-tmp"
env -i PATH="$PATH" LC_ALL=C HOME="$scratch" XDG_CONFIG_HOME="$scratch/go-config" \
    TMPDIR="$scratch/go-tmp" GOTMPDIR="$scratch/go-tmp" GOPATH="$scratch/go-path" GOCACHE="$scratch/go-cache" \
    CGO_ENABLED=0 GOOS=linux GOARCH=amd64 GOTOOLCHAIN=local GOENV=off GOWORK=off \
    GOTELEMETRY=off GOPROXY=off GOSUMDB=off \
    timeout --kill-after=5s 90s go build -trimpath -o "$scratch/search-fixture" .github/scripts/search-fixture.go
chmod 0755 "$scratch/search-fixture"

docker_mutation() {
    : > "$scratch/docker-mutation"
    timeout --kill-after=5s 30s docker "$@" > "$scratch/docker-result"
    rm -- "$scratch/docker-mutation"
}

stage='isolated container setup'
docker_mutation create --name "$staging" --label "$owner_label" --pull=never --platform=linux/amd64 \
    --network=none --log-driver=none --entrypoint /bin/false "$base_id"
timeout --kill-after=5s 30s docker cp "$scratch/semon" "$staging:/opt/semon"
timeout --kill-after=5s 30s docker cp "$scratch/search-fixture" "$staging:/opt/search-fixture"
docker_mutation commit --pause=false "$staging" "$local_image"
fixture_id=$(<"$scratch/docker-result")
[[ $fixture_id =~ ^sha256:[0-9a-f]{64}$ ]]
timeout --kill-after=2s 8s docker image inspect "$base_id" "$local_image" | jq -e --arg id "$fixture_id" --arg run "$run" '
    length == 2 and (.[0].RootFS.Layers as $parent | .[1] |
    .Id == $id and .Config.Labels["org.semon.search-fixture-run"] == $run and
    (.RootFS.Layers | length == ($parent | length) + 1 and .[:($parent | length)] == $parent))'

# Disable shared scratch and IPC queues. Docker still supplies its standard init and system mounts.
docker_mutation create --name "$container" --label "$owner_label" --pull=never --platform=linux/amd64 \
    --network=none --read-only --ipc=none --sysctl fs.mqueue.queues_max=0 \
    --hostname fixture-origin --init --user=65532:65532 --cap-drop=ALL \
    --security-opt=no-new-privileges --log-driver=none --memory=1g --pids-limit=128 \
    --tmpfs "/fixture:$fixture_tmpfs" --entrypoint /opt/search-fixture "$fixture_id"
timeout --kill-after=2s 8s docker container inspect "$container" | jq -e --arg id "$fixture_id" --arg tmpfs "$fixture_tmpfs" '
    length == 1 and (.[0] | .Image == $id and .State.Status == "created" and (.Mounts // [] | length == 0) and
    (.HostConfig | .ReadonlyRootfs and .NetworkMode == "none" and .Init and
     (.Binds // [] | length == 0) and (.Mounts // [] | length == 0) and .Tmpfs == {"/fixture": $tmpfs}))'
for binary in semon search-fixture; do
    timeout --kill-after=5s 30s docker cp "$container:/opt/$binary" "$scratch/installed-$binary"
    [[ -x $scratch/installed-$binary ]]
    cmp -s -- "$scratch/$binary" "$scratch/installed-$binary"
done

stage='container execution'
# The helper reports only through its exit status. Discard all attached output.
start_status=0
timeout --kill-after=12s 180s docker start --attach "$container" || start_status=$?
if ((start_status == 124 || start_status == 137)); then
    exit 1
fi
state=$(timeout --kill-after=2s 8s docker container inspect --format '{{.State.Status}} {{.State.ExitCode}}' "$container")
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
