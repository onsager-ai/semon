# GitHub Copilot CLI persisted sessions

Tracking: #235, #239–242. The implementation follows the native evidence and
limitations in [the pinned probe contract](copilot-probe.md). It reads saved
state; it does not execute, resume, recover or control Copilot.

| Supported source | Platform | Saved schema | Evidence |
|---|---|---|---|
| CLI 1.0.90, build `ccf052b4` | Linux x86_64 | `session.start.data.version = 1` | Hash-manifested native/mock headless, interactive, lifecycle, boundaries and child-task recordings |
| CLI 1.0.91, build `216810c5` | Linux x86_64 | Same | Same fixture families and ingestion/transport acceptance tests |

Other versions and schemas produce an unsupported-format diagnostic. An SDK
schema alone is insufficient to add support. Windows/macOS, IDE/cloud sessions,
execution/recovery and other adapters are outside this release slice.

## Read native sessions

`COPILOT_HOME` overrides `~/.copilot`; `--copilot-home` overrides that default.
Only `session-state/<sessionId>/events.jsonl` is authoritative. The first complete
record must be `session.start`, with a supported version/schema and a session ID
matching its directory. Links and non-regular files are rejected. SQLite/WAL,
workspace YAML, checkpoint Markdown, rewind snapshots and debug stores are never
mirrored or used to infer relationships.

Build the session CLI; native browsing does not require a capture adapter:

```sh
cargo build --release --locked -p semon-cli --bin semon
semon sessions --copilot-home /path/to/copilot --all
semon sessions --copilot-home /path/to/copilot --serve
```

## Native reader behavior

`semon sessions --model-json`, the query/MCP session tools, modern paged
transcripts, legacy transcript/entry routes and multi-machine views share the
same native source identities. Existing Claude/Codex JSON field types and
interfaces are preserved. Optional `copilot` evidence carries schema/release,
the latest usage snapshot and its exact event ID/byte offset/timestamp. Modern
transcript entries carry optional native event/message/interaction/turn and
parent-tool IDs, plus matched result event ID, protocol success and shell exit
code. Text and arguments are read back by bounded source offsets; the derived
SQLite index retains structural facts rather than transcript content.

## Facts and unknowns

Assistant `toolRequests[].toolCallId` joins only an unambiguous completion with
that exact persisted ID in the same session/source generation. Same names,
arguments, order, time and working directory never join calls. Replayed event IDs
count once. Repeated distinct requests with the same call ID stay unresolved.
Orphan starts/results are retained raw; they do not manufacture a trajectory.
A missing result is shown with an unknown outcome, not as failure or live work.
For shell calls, native `data.shellExecution.exitCode` determines command outcome;
protocol `success: true` with exit code 1 is a failed command. Denials remain
observed denials. Successful approvals remain unknown.

`abort` lacks a tool identity and cannot complete pending tools. Compaction
annotates the transcript and does not discard historical evidence. Child-task
records and child messages retain native `parentToolCallId`/
`originatingMessageId` in the physical session. They do not invent another agent
session, a spawn edge or a logical fork parent. Prompt authorship remains unknown
unless the native record supplies positive evidence.

Shutdown `modelMetrics` replaces the previous cumulative per-model usage snapshot;
11/3 followed by 22/6 means 22/6, not 33/9. Cache and reasoning categories remain
separate observations. Child `agentMetrics` and compaction usage are not added
again. Missing or incomplete metrics yield a null snapshot. Snapshot totals do
not establish fresh branch work, USD billing or original copied-history ownership.
Copilot costs remain unknown; native request cost units have no USD conversion.
The common `usage` field carries the observed snapshot with unknown ownership.
Snapshot `Tokens.total` is derived input plus output.

ASI admits a session fact when the Index can verify the committed `session.start`
identity and source ledger. Missing evidence leaves the session pending. ASI
keeps the native session ID and records `step_coverage = none`. Its
`usage_coverage` is `snapshot` for a complete latest shutdown, including measured
zero, `partial` for an incomplete latest shutdown, and `none` before the first
shutdown. The response token, spend and model-time aggregates are null.

## Redacted viewing copies

Use the existing mirror transport, with the same explicit native home:

```sh
semon connect --to https://receiver.example --machine laptop
semon push \
  --copilot-home /path/to/copilot --watch
semon sessions --machines /path/to/received --no-local --serve
```

Only the exact event-file allowlist crosses the wire. Existing best-effort,
length-preserving secret-shape redaction runs on source bytes before transport
encoding; local originals remain private and unchanged. Unknown secret shapes
are not guaranteed redacted. Received data is a viewing copy, not a recovery
source. Native identities are scoped by machine and harness; no cross-machine
ownership is inferred. Encrypted Relay is retired; native Push/mirror remains supported.
This native mirror is receiver-readable and is not end-to-end encrypted.

## Acceptance evidence

Current `semon-sessions` and mirror tests exercise the native fixtures for both
supported releases, including exact call/result IDs, protocol versus shell
outcomes, latest shutdown usage, missing results, unknown lineage/approvals and
strict source allowlists. Fixture manifests and native probe provenance remain.
Retired Store capture oracles are outside current native-reader acceptance.

The HTTP mirror regression commits an append and loses its acknowledgement,
restarts the sender, interrupts a frame, replaces its source and deliberately
redacts a secret. The local deliberately redacted view and received view agree
without normalizing away model/transcript fields. Existing fixture provenance,
Rust, UI, viewer security, browser, pixel, performance and transport gates remain
required. `copilot` is registered in the existing navigation browser lane with
phone/desktop, light/dark, command failure, missing result, child-task browsing,
unknown cost and live resume/restart coverage. No baseline or threshold was
relaxed. Passing probes alone is not release acceptance; PR/check evidence and
remaining limitations are recorded on #235 and the child issues.
