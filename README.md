<img src="crates/semon-sessions/src/favicon.svg" width="48" height="48" alt="Semon">

# Semon

Semon is Agent System Intelligence (ASI): durable storage, query and analytics
over harness-native agent sessions collected from your machines. Native source
logs remain the source of truth; the incremental Session Event Index and Session
Catalog are the foundation for the ASI store, CLI/MCP query and analytics. Session
history is browsable through Semon's standalone read-only Viewer. Two-way harness
control is not a product goal; see the
[ASI direction](docs/design/asi-direction.md).

The core CLI lives in `semon-cli`; native session discovery, parsing and focused
reads live in `semon-sessions`, and non-SSH Push/receive lives in `semon-push`.
The Session Event Index and Catalog support native history, query and analytics.

Encrypted Relay and Canonical Trace Store are retired pre-release experiments.
The product does not ship their protocols, capture services or migration tools.
Control delivery, managed runtime and SSH are also retired, with their code and
active entry points removed. Local collection, non-SSH Push/receive, native
identity and lineage, passive questions and approvals from logs, archive and
unarchive, enrollment, authorization, export, and passive runtime observation
remain supported. With the `asi-query` feature, ASI SQL, schema, origin-local
full-text search and focused body views are available through CLI and MCP after
analytics materialization. Remote body access remains follow-up work. Retirement
does not delete user data, credentials, history or installed services. See the [session foundation contract](docs/design/session-foundation-retirement.md#collection-retirement-scope).

## Start with local history

With `semon` installed and on your PATH, run:

```sh
semon sessions --serve
```

Open the printed local launch URL to browse your history. Semon works without
T3 Code; the Viewer is read-only and does not start or control a harness.

ASI SQL, full-text search and focused views need the `asi-query` feature. The
`release-binary.yml` workflow artifact is built with it. Prepare the local
analytics once, then query it:

```sh
semon analytics materialize
semon query sql 'SELECT COUNT(*) AS sessions FROM fact_session'
semon query search 'timeout'
```

Use `semon query view FULL_ASI_UID` with a `body_uid` returned by search to inspect
a hit. `semon query schema` describes the analytics tables. Materialization refreshes
the full local Catalog; initial preparation can take time. It publishes one
snapshot and exits. For ongoing publication, run `semon analytics materialize
--watch` in another process; Viewer and MCP do not start that writer automatically.
These commands keep data local. The [centralized default contract](docs/design/asi-centralized.md)
uses `push`/`receive` for durable redacted-log custody across one owner's machines;
receiver ASI materialization/SQL/search and integrated startup remain implementation
work. The runnable setup below still needs separate push and Viewer commands.

| Goal | Current command family |
| --- | --- |
| Browse stored native history | `semon sessions --serve` |
| Read analytics or local evidence | `semon query sql`, `schema`, `context_growth`, `search`, `view` (`asi-query` required) |
| Produce and inspect analytics snapshots | `semon analytics materialize`, `coverage`, `spend`, `completeness`, `tasks`, `communication` |
| Preserve a published analytics snapshot | `semon analytics export DESTINATION` |
| Author or back up durable labels/work records | `semon asi add`, `backup` |
| Push native logs to another machine | `semon push` and `semon receive` |

`analytics reset` is exceptional destructive maintenance, not a first-run or
routine error-recovery step. Preserve unsupported state and follow the custody
guidance below rather than deleting the state directory to start over.

### Spend and completeness reports

With the `asi-query` feature, `semon analytics spend --json` and
`semon analytics completeness --json` read the published snapshot. Use
`--cache PATH` to select the same Event Index path used for materialization.
Use `--machines DIR` to resolve missing staged hostnames from the receiver
that supplied the published enrollments.

`semon receive --cache PATH` serves the same JSON through
`GET /api/analytics/spend` and `GET /api/analytics/completeness`. Send the
read token issued by `semon token --dir DIR` in the `Authorization: Bearer`
header. Spend accepts calendar-window query parameters. A receiver started
before materialization returns `503 capability_unavailable` until a snapshot is
available. Responses carry `Cache-Control: no-store`. The completeness report
lists the latest published timestamp and lag in minutes (rounded to two decimal
places) for Claude, Codex, Antigravity, Kiro, and T3 under `sources`. Both
fields are null when the source has no timestamp.
The [spend API reference](docs/reference/analytics-spend.md) covers calendar
windows, billing estimates, and quota headroom.

`GET /api/analytics/owner-interactions` reports per-host T3 owner interaction
counts from the published ASI snapshot. On `semon receive`, use a read Bearer
token or a Viewer session cookie. On local `semon --serve`, use the Viewer
session cookie from the same origin. The optional `host` argument selects one
T3 machine key. The `days` argument accepts 1 through 90 and defaults to 35.
It limits the hourly series to that many UTC calendar days, including today.
Each host's hourly series starts at its first covered hour within that window
and includes zero-count hours through the current UTC hour. Daily counts cover
the full observed history. Card prompt counts use user-input and approval waits
when present in the bucket and fall back to the issued user-input count otherwise.

`GET /api/analytics/checkpoints` reports freshness by host and harness or T3
source. It reads the published manifest and receiver metadata. It accepts the
same receiver credentials as owner interactions. On `semon sessions --serve`,
use a Viewer session cookie or the local Viewer token as a Bearer token. The
endpoint accepts no URL arguments. In an unfinished origin drain,
`pendingBacklog` is a marker of 1 for each known harness. Idle checks advance the
ingestion timestamp at most once a minute. The response flags pending work older
than 120 seconds and enrolled receiver heartbeats missing or older than 15
minutes. Existing v9 stores can report `unknown` for a harness until source
metadata becomes available. Freshness timestamps with no recorded value are null.

Spend reports metered exact cost, metered cost including proxy estimates, and
Antigravity API list-equivalent cost. Subscription cash is outside those
amounts. It uses published `dim_price` rates for fallback estimates, measures
same-time yesterday through yesterday's equivalent UTC clock time, and uses the
previous seven complete UTC days as the projection baseline. The end-of-day
projection uses the UTC clock and starts ten minutes after midnight. Hourly and
daily buckets contain periods with observed usage. Antigravity quota uses the optional
`SEMON_AGY_USAGE_CACHE` file (default `$XDG_STATE_HOME/semon/agy-usage-cache.json`)
and reports observed token burn separately.

Pass `--lane-map PATH` to spend or receive, or set `SEMON_LANE_MAP` to a file
with `projects` and `repos` objects. Project entries use
`<lowercase-host>:<workspace_root>` keys for workspaces linked by warehouse T3
evidence. Repository entries can use the full repo key or the repository slug,
in that order. An unmatched entry is reported as `unattributed`.

### Pilot attempt report

`GET /api/analytics/pilot-attempts` reports AWB worker pilot attempts in builds
with `asi-query`. It reads the file selected by `--pilot-events PATH` on
`semon receive` or `semon sessions --serve` (also `semon --serve`), followed by
`SEMON_PILOT_EVENTS` and
`${XDG_STATE_HOME:-$HOME/.local/state}/agent-workbench/pilot-events.jsonl`.
The receiver requires a Bearer read token. The local viewer uses its same-origin
session cookie. Responses carry `Cache-Control: no-store`.

The default window is 30 UTC calendar days including today. Set `days` to an
integer from 1 to 90 and optionally filter attempts by `host`, `jobKind`,
`tier`, `lane`, or `bucket` (`confirmed`, `provisional`, or `in_flight`).
Diagnostics with timestamps use the same window, and the host filter applies
to diagnostics too. Malformed lines without timestamps can still be reported.
The report groups attempts by job kind and tier and takes medians over
available timings and estimates.

A missing file returns an empty report with `available: false`. The server
rejects non-regular files and files larger than 32 MiB. When the ASI snapshot
is unavailable, the report still includes folded pilot attempts and standalone
wall-clock timings. T3 timing uses up to 10,000 metadata rows and matches the
event host and child run ID first, then event host and child thread ID. The
pilot event source is the `awb-pilot/v1` JSONL file.

### Tasks and communication reports

| HTTP route | CLI | Filters |
| --- | --- | --- |
| `GET /api/analytics/tasks` | `semon analytics tasks` | `days` (default 30), `status` (`open`, `waiting_on_owner`, `late`, `done`), `lane`, `host`, `goalId`, `planned` (`true`, `false`, `all`) |
| `GET /api/analytics/communication` | `semon analytics communication` | `days` (default 7), `lane`, `host` |

Both reports require `asi-query` and accept rolling windows of 1 through 90
days. On `semon receive`, authenticate with a read Bearer token or a Viewer
session cookie. On `semon sessions --serve`, use the same-origin Viewer
session cookie. Query credentials are refused. Use `--cache PATH` to select
the published ASI store and `--machines DIR` to include enrolled receiver
snapshots when running the CLI or the local Viewer.

Task reporting uses AWB footer IDs to correlate exact replies and attribute
goals. The window selects tasks by opening time. Each task's spend and
worker time use its full lifetime through the first result or report time.
ETA revisions and compliance use status replies through the first result.
The report compares the final ETA with completion time for done tasks and
with report time for open tasks. Overall, by-goal, and by-lane totals include
`plannedCount`, `unplannedCount`, `plannedShare`, and `unplannedShare`.
Shares are null for empty totals.
Pilot dispatch lookup starts one day before the earliest task in the window.
Runs are counted once per task. Overlapping task windows can attribute the
same usage to several tasks. The report flags those tasks and includes
priced-token coverage for each task.

Communication compares the current window with the preceding window of the
same length. It measures request turnaround, T3 pickup time and queue
backlog, and the share of messages delivered directly to the Chief PM that
are uncorrelated routine status updates. `--triage-dir PATH` or
`SEMON_PROMPT_TRIAGE_DIR` adds the optional AWB UTC-dated JSONL audit files to
triage observations already available in T3 telemetry.

The reports read body-free local and enrolled receiver T3 snapshot files.
Their lane map can add a `threads` object keyed by `<host>:<thread_id>` or
`<thread_id>` ahead of the project and repository rules. Chief PM thread
resolution checks `chief_pm.thread` in the map, `SEMON_CHIEF_PM_THREAD`, the
local AWB worker policy, and then a thread attributed to the `coase` lane.

## Seeing your agent sessions

Run `semon sessions` to see a local read-only tree of Claude Code sessions and subagents alongside Codex runs and subagents. Live Claude sessions are checked against process start times, and Codex runs are checked against `/proc/locks`; the command never acquires their locks or writes to either agent home. A Codex run joins a Claude session only when its first user message carries a `Semon-Parent` marker. `Semon-Handoff` links it to the launching Bash or Skill call when that call can be found.

```sh
cargo run --locked -p semon-cli --bin semon -- sessions
cargo run --locked -p semon-cli --bin semon -- sessions --since 3d --json
cargo run --locked -p semon-cli --bin semon -- sessions --session THREAD_ID
cargo run --locked -p semon-cli --bin semon -- sessions --watch
cargo run --locked -p semon-cli --bin semon -- sessions --serve
```

The CLI, Viewer and Query share the native Session Event Index (`sessions-index.sqlite3`, owner-only, WAL). It records source identity, generations, indexed byte proofs, metadata and relationships. Links come from ids and markers the logs record: `toolUseId`, `msg_id`, `session_id`, `continued-in`, `bridgeSessionId`, `Semon-Parent`, `Semon-Handoff` and Codex `parent_thread_id`. When a handoff's other end is absent, its native stub remains queryable. Warm Claude/Codex trees use indexed summary and lineage evidence without decoding event or signal rows; changed sources use the incremental parser. Copilot trees still require those rows. Transcript and entry reads verify and read selected native source bytes. Retained native history keeps its original source generation and integrity proofs. Session handoffs named relay remain supported.

For received machines, native readers and analytics materialization share one
Event Index per machine, bound to that machine's canonical ID.

If a host encounters an unsupported Session Event Index, it rebuilds automatically
from the configured Claude and Codex roots and verified archive and receiver
custody records. The Viewer reports rebuild progress while history is unavailable.
The rebuilt Index is published as `sessions-index.rebuilt-50-41.sqlite3` beside
`sessions-index.sqlite3`. The original DB, WAL, SHM, native logs and archive files
stay in place. If recovery fails, consult the host log for the missing or
unverifiable source. Restore access to that original or its custody record before
retrying. The [storage contract](docs/design/session-source-reader.md#current-semon-storage-contract)
describes the inventory and switch-over.

`--serve` prints a token-bearing URL and starts a local viewer on a random `127.0.0.1` port. Open that URL on this machine; `--listen 127.0.0.1:PORT` chooses a port. The first request sets an `HttpOnly; SameSite=Strict` cookie, and subsequent pages use it without keeping the token in the address bar. Home, recent sessions and machine pages read native overview metadata. Session navigation uses the native Catalog; a selected session loads its own generation-fenced transcript and relationship context. Thinking and tool details start collapsed, live transcripts follow new entries, and native/no-JavaScript pages retain navigation and recorded history. Normal Viewer reads do not prepare a complete workspace model. Catalog discovery and complete reconciliation still depend on the configured history; a cold observation may be provisional while background preparation continues. The local viewer requires the token or cookie and an exact loopback Host header, and sends no-store, CSP, frame and referrer headers. It never writes agent homes.

Native reads authorize a configured source key before resolving a session. `GET /api/session-catalog?machine=SOURCE` returns bounded metadata pages; its continuation cursor binds the published Catalog generation. `GET /api/session-transcript?machine=SOURCE&sid=KEY` reads a bounded selected transcript range, with `after` or `before` slot anchors and an optional expected `generation`. `GET /api/session-entry` expands a selected entry or recorded text field under the same source, session and generation checks. Current and retained history are explicit read scopes; neither grants execution authority. The reader contracts are documented in [docs/design/session-source-reader.md](docs/design/session-source-reader.md) and [docs/design/retained-native-projections.md](docs/design/retained-native-projections.md). Transcript data is placed in the page using text nodes so source HTML remains inert. The CLI `--json` tree schema is described below.

The Viewer is also a library API: `semon_sessions::ViewerCore` serves native pages, assets, Catalog, Transcript, Entry and focused relationship routes. `GET /session/by-native/<harness>/<native-id>` redirects a uniquely resolved native ID to its source-qualified session page; it returns 404 when absent, 409 when ambiguous, and retryable 503 while its Catalog is unavailable. The embedding server authenticates requests, supplies stable source keys, calls `respond` or `respond_with`, and sends the reply with `semon_sessions::SECURITY_HEADERS`. Run blocking native reads off an async runtime. The core supports concurrent callers through `Arc`, without a caller lock. Request-specific account menus belong in `Extras`. Native Catalog demand uses a shared `RefreshPool` in every mode. `Refresh::Background` observes source changes; a receiver can select `Refresh::OnInvalidate` and call `invalidate(key)` after a push. Catalog production does not construct a workspace Viewer model. `ViewerCore::with_machines` admits several native homes; `with_received` follows a receiver directory. Call `close` and drain active reads before changing source custody or removing files.

Server-rendered pages that share the viewer's visual language can use the documented shell contract in [docs/shell.md](docs/shell.md).

`semon push [--receiver URL] [--watch]` keeps a copy of these logs on another server that implements the [push protocol](docs/push-protocol.md). It sends only supported native source files (`semon_sessions::inputs`), redacted on this machine before they leave (known secret shapes become `*`, byte for byte). It also sends this machine's facts: hostname, live processes, held Codex locks and repositories (`semon_sessions::local_facts`). A copy built with `--facts FILE` (or `Options::facts`) preserves the source machine’s recorded identity and runtime observations. Run `semon pair URL CODE` first; it installs the private pairing configuration. `push` is an advanced command. The client's cursor state is kept under `$XDG_STATE_HOME/semon/push/`, 0600. One push at a time runs with a state file: it holds an OS lock on `<state>.lock` beside it, and a second push with the same state (by default, to the same receiver URL, however its scheme, host case or trailing slash is spelled) fails at once until the first ends. Ctrl-C or SIGTERM ends a push, `--watch` included, within a moment, from wherever it was, with the state file recording what the receiver acknowledged. An app that embeds the push calls `semon_push::push_until` with a `Stop`, and can pass the token in memory (`Credential::Memory`) instead of a file; a request or facts collection that such a stop leaves running keeps the state locked until it ends (a request within two minutes, its timeout; a facts collection has none), and a push started meanwhile says it is still finishing.

On a slow link, `semon push --watch --since 7d --max-rate 128` starts with recently
modified files and paces append bodies to an average of 128 KiB/s. Use a date
such as `2026-11-26` for a fixed midnight UTC cutoff. The paired systemd service
can take these optional flags through a drop-in.

Live Claude statuses observed so far are `busy`, `idle`, `shell` (a finished turn with background shells running, not counted as working) and `waiting` (stopped on a question or permission prompt, shown as needs you); any other status on a verified live process is shown verbatim. An unreadable transcript or rollout shows `unknown` state with whatever metadata is available. The default view contains roots active in the last 24 hours plus live roots. `--all` includes older sessions; `--since 2h` or `--since 3d` changes the window; `--session ID` selects one subtree. `--claude-home`, `--codex-home`, `--proc-root`, and `--cache` override every source and the cache for fixtures or alternate installations. The configured cache stem defaults to `$XDG_STATE_HOME/semon/sessions-index.json`, or `~/.local/state/semon/sessions-index.json`. Tree and focused reads share the Session Event Index at the same stem with extension `.sqlite3`; existing tree JSON files are left untouched. The origin-local index stores metadata, evidence locations and supported message/tool body text for ASI search and focused view. Body rows and FTS have the same custody as native logs; they never enter analytics or the Hub. Back up existing index/history data before an explicit reset.

JSON output has `schema_version: 1` and a `roots` array of nested nodes. Every node has `id`, `harness`, `kind`, `label`, `state`, `pid`, `models`, `cwd`, `branch`, `first_activity`, `last_activity`, `last_activity_age_seconds`, `tokens`, `malformed_lines`, `open_tools`, `claude_link`, `via_tool`, `unlinked`, and `children`. Nullable fields use `null`, `tokens` contains `input`, `cached_input`, `output`, `reasoning_output`, and `total`, and each tool has `id` and `name`. Timestamps are RFC 3339 strings from source records. `malformed_lines` counts complete lines that are not JSON objects; they are skipped, and text output shows `malformed:N` when the count is nonzero. The view includes metadata only; it never prints prompts, transcript text, tool inputs, or tool outputs.

Native `.jsonl.zst` history is included in normal `push` and `push --watch` runs,
with no manual decompression. The sender verifies archives in bounded slices,
redacts the logical records, and keeps the existing `.jsonl` push paths and
cursors. It continues discovering new archives and following live logs after
catchup. A private transport cache beside the cursor avoids decompressing the
same archive after every batch or restart; see the
[archive transport contract](docs/native-archive-transport.md) for limits and measurements.

## Receive pushes from your other machines

`semon receive` is a receiver for `semon push`, for one person with several machines, and the [push protocol](docs/push-protocol.md)'s reference implementation (`semon_push::receiver::Receiver`). Each machine pushes with its own token, and its copy lands in `DIR/machines/NAME/`: `claude/` and `codex/` hold the input files at their paths under each home, and `facts.json` holds the machine's facts. A token decides the machine, so one machine's token can't write another's files.

Start the receiver, create an owner token, and open its login URL. In the
Viewer, choose **Pair a machine** and copy the displayed command to each machine.
This also works before any machine has synced. Anyone with Viewer access can
issue a one-time pairing code; keep the owner token and login URL private.
Receiver-local `semon pair --dir DIR` remains available for terminal setup:

```sh
# Receiver host; deploy behind an HTTPS proxy:
semon receive --dir ~/semon-received --listen 127.0.0.1:8080 --public-url https://receiver.example
# In another terminal on the receiver, print the Viewer login URL once:
semon token --dir ~/semon-received
# Open that URL and choose Pair a machine, or issue a code in the terminal:
semon pair --dir ~/semon-received
# On each machine, using the one-time code:
semon pair https://receiver.example CODE
semon unpair # revoke this machine when it should stop sending
```

`semon pair URL CODE` starts background sync automatically using the current
binary's absolute path and `push --watch`. Linux installs
`$XDG_CONFIG_HOME/systemd/user/semon-push.service` (fallback
`~/.config/systemd/user/semon-push.service`), enables and starts it, and enables
linger so it keeps syncing after logout. If linger needs permission, pairing
prints the `loginctl enable-linger` command to run. Logs are at
`journalctl --user -u semon-push`. macOS installs
`~/Library/LaunchAgents/ai.onsager.semon-push.plist`; logs are at
`~/Library/Logs/semon-push.log`. Pairing again replaces the service and restarts
sync. Keep the installed binary at that path, or pair again after moving it.
Without a working user service manager, pairing still succeeds and prints the
exact foreground `push --watch` command to run. A code expires in ten minutes;
a new code replaces the previous one. Three wrong guesses burn it, and three
burns within an hour pause pairing for thirty minutes. Refusals reveal no details.

One process and port serve pairing, push and the Viewer over received machines.
Add `--include-local` to `semon receive` to include the receiver host's native
sessions in that Viewer. The host appears under its hostname with the source key
`local`, using the same native homes, index cache and archive custody as
`semon sessions --serve`. The default Viewer includes received machines only.

Semon authenticates all three: `/v1/pair` accepts only the one-time code,
`/v1/push/*` accepts only that machine's write token, and Viewer pages/APIs accept
only an owner read token. Open the printed `/?t=TOKEN` URL; it sets an
`HttpOnly; SameSite=Lax` session cookie and redirects without the token. Lax cookies are withheld on cross-site POSTs; cookie-authenticated POSTs still require the receiver's exact admitted Origin.
HTTPS public URLs add `Secure`. API clients may send `Authorization: Bearer TOKEN`.
Read tokens are stored only as hashes, survive restarts, and grant access to all
history served by the Viewer until revoked, including local history when opted
in. `semon token --dir DIR --list` prints IDs, scopes and creation
times, never secrets; `semon token --dir DIR --revoke ID` invalidates the token
and its cookies on the next request. Creation and revocation are audited.

### Owner management dashboard

Open `/manage` on the receiver after signing in with an owner read token. It
shows decisions waiting on the owner, spend, lane health, decisions made today,
and host health with live Catalog stalled sessions. Today follows Asia/Shanghai.
For each lane, `status.Next` gives the milestone. Include ` · due YYYY-MM-DDTHH:MMZ`
only when a wait is scheduled. The dashboard shows “no scheduled due” when the
suffix is absent and flags an active lane as overdue only after its due time passes.

Mint a write-only snapshot bearer with `semon token --dir DIR --snapshot` and
issue it to the Chief PM. The command prints the bearer once. Use
`semon token --dir DIR --list` to find its ID and `--revoke ID` to revoke it.
The token authorizes only `POST /v1/manage/snapshot` and grants no Viewer access.

Post a complete version 1 snapshot as uncompressed UTF-8 `application/json`
with `Content-Length` and `Authorization: Bearer TOKEN`. The request limit is
256 KiB. Success returns `204` with an empty body after durable append. Invalid
snapshots, including credential-like values, are rejected without storing them.
Accepted records stay in the private `DIR/manage-snapshots` directory until an
operator explicitly deletes them. Use HTTPS outside loopback. See the
[snapshot schema and validation rules](docs/design/manage-dashboard.md).

Deploy behind any HTTPS proxy, including Cloudflare Tunnel, forwarding the
original Host. The listener uses plain HTTP; `--public-url https://HOST` admits
that exact public Host and Origin alongside loopback. Without it the Viewer
remains loopback-only. Cloudflare supplies transport, not Semon authorization.
The proxy can read logs in transit; a leaked owner read token reads everything
until revoked. These are accepted owner tradeoffs.

Pairing stores one receiver's URL, Bearer token and canonical machine ID in
`$XDG_CONFIG_HOME/semon/pair.json` (fallback `~/.config/semon/pair.json`), atomically
with mode 0600. Pairing again replaces it. Tokens have no expiry or renewal;
re-pairing an ID revokes its previous token. Each request checks current authority,
including requests on an existing connection. Received logs stay under
`DIR/machines/<machine-id>/`; new display names default to the paired hostname.

Run `semon unpair` on the machine to revoke its token, stop and remove the user
service, and remove pair.json. It leaves Linux linger enabled. If the receiver
is unreachable, the command warns and still removes the service and local
configuration; revoke remotely with
`semon unpair MACHINE_ID --dir ~/semon-received` on the receiver.
Neither action deletes received logs. One receiver per machine is supported.

The machine validates public-CA HTTPS and refuses plain HTTP except on loopback.
The receiver's default remains `127.0.0.1:8735`; `--listen` selects a proxy-facing
address. The combined Viewer listener uses plain HTTP behind the HTTPS proxy. Protect a plain
HTTP receiver's network access appropriately. The HTTPS proxy can read logs in
transit, and a stolen token works until revoked: these are accepted owner tradeoffs.
Federation body/publication channels, direct receiver TLS, client certificates,
and the old enroll/connect/disconnect and renewal libraries are retired. Receive
serves plain HTTP behind an HTTPS proxy. Registry format 9 refuses older state
unchanged; pair origins into a new empty receiver directory. Legacy
`DIR/tokens` and older receiver registry formats are refused; preserve existing
state and pair into a fresh directory.

Its limits:

- A request body is at most 6 MiB (one append's 4 MiB of file bytes, as base64, plus the JSON around it). A larger declared body gets 413 before any of it is read. A body needs a `Content-Length`: without one, or chunked, it gets 411.
- The token is checked (401) before the body is read.
- At most 32 connections at once. A connection that hasn't yet passed the token check also counts against its address (an IPv6 one by its /64), which may have 4 such; once a request on it is authenticated it counts only toward the 32, so machines behind one address (for example, behind a NAT) each keep their `--watch` connection. One more over either limit is closed as soon as it is accepted.
- Every read and write runs against a deadline, so trickling bytes doesn't stretch it. The first request's head must be in within 10 s of the connection being accepted, a later one's within 10 s of its first byte, and a body within 120 s. A kept-alive connection closes after 30 s idle, and no single read or write waits more than 30 s.
- Each machine's copy holds at most 20 GiB (`--max-bytes SIZE`, as in `500G`), counted by a walk of `DIR/machines/` at start and then by each write. A push that would pass it gets 507, and `semon push` reports the failure and stops that pass. To recover, raise `--max-bytes` and restart the receiver. Deleting copies under `DIR` doesn't lower the count until a restart, and the machine sends deleted copies again anyway.
- Paths are checked with `semon_sessions::is_input_path`. The receiver creates its directories itself and refuses a request whose path meets a symbolic link.
- Each file has one writer at a time. A 200 is answered only once the bytes are synced to disk. An append that fails partway is cut back off before the 500, so the copy is as it was. A replace is a rename, so the copy is the old one or the new one; if only the directory sync after the rename fails, the answer is 500 with the new copy in place. A replace's temporary files left by a crash are removed when the receiver starts.

List machine IDs and received hostnames, then optionally choose display names:

```sh
semon receive machines --dir ~/semon-machines
semon receive name machine-6754a9c1e83f27b4 "Work laptop" --dir ~/semon-machines
semon receive name machine-6754a9c1e83f27b4 --clear --dir ~/semon-machines
```

Use the complete generated ID from the listing. Name changes are audited in the
same registry transaction. Registry format 7 refuses older state explicitly;
keep that directory unchanged and re-enroll into a new receiver directory.
A received directory without a machine record is skipped with a re-enrollment warning; recorded machines remain available;
Semon never deletes or moves retained logs.

A retained loopback copy keeps its generated machine ID and remains a separate
source. If both sources contain the same native session ID, select the source
in the Viewer to open its transcript. A link that specifies only that native ID
returns an ambiguity error. Enabling `--include-local` leaves the copy in place.
For a separate local view, use `semon sessions --serve --machines DIR`
([See all your machines](#see-all-your-machines)).

## See all your machines

`semon push` sends a machine's session logs, and `semon receive` writes each machine it receives under one directory, `DIR/machines/<machine-id>/`: that machine's `claude/` and `codex/` input files, and its `facts.json`. `semon sessions --serve --machines DIR` shows every one of them in one viewer, next to this machine's own sessions:

```sh
semon sessions --serve --machines ~/semon-machines              # this machine and every received one
semon sessions --serve --machines ~/semon-machines --no-local   # the received machines only
semon sessions --json --machines ~/semon-machines               # the tree, each node with its machine
```

Every session keeps its canonical machine ID and source path; each machine answers for its own transcripts. Equal owner-set names group display only; no histories are merged or linked. The viewer follows DIR while it runs: the stat pass that already decides whether to rebuild also looks at `DIR/machines/`, so a machine received after the viewer started appears on the next poll, and one removed goes away. Only directories named with `a-z`, `0-9` and `-` (1 to 63 of them) are machines; any other entry is ignored, with a warning. A machine whose `facts.json` is missing or can't be read is still shown, offline and named after its directory, with a warning on stderr; it comes online when its facts arrive. `semon push --watch` rewrites a machine's facts every 10 seconds, so facts over two minutes old make it offline since they were written, with nothing running. A received hostname that can't name a machine (empty, over 253 bytes, or holding whitespace, a control character or `~`) gives way to the directory's name. Each origin generates `machine-<8 hex Unix seconds><8 secure random hex>` once, stored as a private single line in `$XDG_CONFIG_HOME/semon/machine-id` (fallback `~/.config/semon/machine-id`). `pair` sends that ID during pairing; malformed identity files are refused unchanged. Receiver directories and enrollment replacement use that ID. The paired hostname supplies a new record's starting display name; an existing ID retains its name. The terminal reports the paired ID/name and whether it replaced an enrollment, with an audit entry. Different IDs sharing a name remain separate sources, grouped for display. Unified session addressing and removal of the existing same-ID drop are deferred to PR1b; proven-duplicate accounting and the receiver-wide cap are PR1c. Received machines are read with the same rules as this one's homes: the model indexes every log, and the tree takes `--since` and `--all`.

DIR is read-only. A machine directory, a home (`claude/`, `codex/` or their `projects/` and `sessions/`), a `facts.json` or a log file that is a link is ignored. The Viewer and native CLI/MCP readers share each received machine's Event Index and normalized facts with the materializer under `analytics-store/received-indexes/<machine-id>/`, beside the `--cache` file.

`--machines` changes nothing about who can reach the viewer: it listens only on `127.0.0.1`, and requires the token URL (then its cookie) and an exact local Host header. Open the printed URL on that machine.

## For agents: `semon query` and `semon mcp`

Native session evidence is shaped for agents and scripts. The focused `semon query` tools print one answer as JSON (one line with `--json`, pretty without); `semon mcp` serves those tools as a [Model Context Protocol](https://modelcontextprotocol.io) server over stdio. Focused local tools construct native evidence owners directly and reuse the Session Event Index without starting Viewer refresh workers. They take the home options of `semon sessions` (`--claude-home`, `--codex-home`, `--proc-root`, `--cache`, `--facts`, and `--machine DIR` repeated for several machines' homes), and are read-only: no listener, no network, and nothing written but the metadata cache. With `asi-query`, MCP additionally offers the explicit `asi_add` durable authoring tool described below.

The focused native tools read a window of recent logs: only the log files modified in the last 30 days, so a first run on a large home doesn't read years of history. `--since DURATION` sets another window, and `--all` reads every file. A file that is read is answered whole: a session that began before the window keeps every turn, handoff and busy interval its files hold. A link whose other end is in a file outside the window isn't made; that end shows as a stub or unlinked, as it would if its file were gone. A session whose earlier file (after a `/clear`) a log line names by `session_id` but the window didn't read says `turns_truncated: true`; it is then listed under its first read file's id. Every answer carries `window_start` (epoch ms, `null` with `--all`): where the window of the model that answered starts, the same instant the scan used. A long-running `semon mcp` rebuilds only when the logs change, so its `window_start` can be older than 30 days back, never newer. Over several machines each keeps its own window, and `window_start` is the latest of their starts. A tool's own `since` argument filters inside the window; on the command line it is spelled `--newer-than`, because `--since` is the window. A `since` that reaches before `window_start` is the error `outside_window`, with the `window_start`; the answer is never silently cut short.

| Tool | Arguments | Returns |
|---|---|---|
| `list_sessions` | `state`, `repo`, `since`, `parent`, `harness`, `limit` | session summaries, most recently active first |
| `get_session` | `id` | the summary, busy intervals, turns (each incoming message and how the turn ended) and every handoff to or from it |
| `get_session_activity` | `id`, `kind` (`steps` / `facts`), `generation`, `cursor`, `limit` | typed metadata pages, capped at 256 items; continuation requires the returned generation and cursor |
| `read_transcript` | `id`, one of `before` / `after` / `turn`, `limit` | a source-backed native transcript page, sharing Viewer slot ordering and rendering |
| `stalls` | `idle_minutes`, `since` | sessions quiet for that long that are working, waiting on a question, or have a busy Claude PID record with an exited or unverified process, each with a `stall_reason` |
| `sql` | `query`, `params`, `limit`, `timeout_ms` | read-only DuckDB SQL over the current local analytics snapshot (build with `--features asi-query`) |
| `context_growth` | `session_uid`, `since`, `until`, `limit` | assistant-step context sizes and compaction markers from the local snapshot (build with `--features asi-query`) |
| `search` | `query`, `repo`, `harness`, `part`, `since`, `until`, `limit` | origin-local FTS5 hits with untrusted snippets (build with `--features asi-query`) |
| `view` | `uid`, `part` | focused origin-local body, step or turn text by full ASI UID (build with `--features asi-query`) |
| `schema` | `table` | generated ASI analytics schema reference (build with `--features asi-query`) |

`sql` and `schema` read the current local analytics snapshot or generated schema rather than the native-log window; they return compact JSON by default (`--json` is accepted but redundant). `sql --format tsv` prints a tab-delimited header and rows; tabs, newlines and carriage returns in column names and values become spaces. Typed query failures print `{"error":{"code","message","detail"}}` on stdout and exit 1; successful commands exit 0. MCP exposes the generated JSON reference at `semon://asi/schema`. `search` and `view` also default to compact JSON and require materialization; their text is wrapped as untrusted data. Search time filters use inclusive UTC milliseconds (`--since` and `--until`). Remote body queries are refused.

Use `semon query context_growth SESSION_UID [--since MS] [--until MS] [--limit N]`
with either a full ASI `session_uid` from `dim_session` or a bare native session ID. Bare IDs resolve through the analytics snapshot; unknown IDs return `unknown_session`, and IDs matching multiple sessions return `invalid_argument` with candidate UIDs. The MCP tool is also named
`context_growth`. The result uses the SQL column and row format. Context size
includes uncached input, cache reads, and cache creation. Each compaction shows
its recorded trigger, pre-compaction context, and the first measured refill.
An automatic compaction below half the session peak is early. Each compaction in
an inclusive 15-minute window containing at least three compactions is part of a
storm. The time bounds filter returned points using inclusive UTC milliseconds.
The flags and refill use the full published session. See the [query contract](docs/design/asi-query.md#context_growth).

Session summaries add nullable `activity_analytics`: ownership/context totals, compactions and per-session thrash, waste and empty-search signals, typed change counts and cost completeness. It measures wait time from exact interval unions and reports exclusive waste time and list cost by kind and category. Exact parent families receive aggregate totals only; wait measurements sum each physical session's union. Measurements retain known amounts and unknown-step coverage. See [session activity analytics](docs/design/session-activity-analytics.md) for fields and roll-up semantics. Activity pages contain no raw bytes, source paths, commands or output bodies.

A summary has `id`, `harness`, `kind` (`session`, `subagent`, `codex-run`, `stub`), `name`, `model`, `repo`, `branch`, `machine`, `parent`, `children`, `state`, `start`, `last_activity`, `pid`, `alive`, `exit`, `open_question`, `tokens` (`input` uncached, `cached`, `output`), `run` and `turns_truncated`. Times are epoch milliseconds. `state` is one of `working`, `waiting-question`, `idle`, `ended`, `error` and `unknown`; `stall_reason` is one of `waiting-question`, `no-output`, `subagent-unconfirmed` and `process-gone`. When a subagent would get `no-output`, it gets `subagent-unconfirmed` and its completion remains unknown. Every `stalls` answer states its rule. A field Semon can't know exactly is `null`: `pid` and `alive` come only from a Claude pid file checked against its process's start time, or from Codex writer-lock evidence. For Claude, a missing or duplicate PID registration, missing start time or timestamp, or unreadable process state leaves liveness unknown. `process-gone` requires a busy PID file, observed PID absence or reuse, and a PID file timestamp more than five minutes after the session's latest transcript activity. That margin allows for clock skew. When activity is later or the timestamps are within five minutes, an absent or reused process leaves liveness unknown. A busy record with unknown liveness remains eligible after the idle threshold, with reason `subagent-unconfirmed` for a subagent or `no-output` otherwise. If the lack of a verified live process would otherwise make that session appear `ended`, Query reports `unknown`. `run` holds a live session process's run ids, read from `/proc/<pid>/environ` by exact name: `OSTROM_RUN_ID` and `OSTROM_WORK_ORDER_ID` ([Ostrom's run environment contract](https://github.com/onsager-ai/ostrom/blob/main/docs/loops.md)), and nothing else. Every other entry of the environment is dropped as it is parsed, never kept or logged. `run` is `{}` when the process has neither variable, and `null` when there is no live process (a subagent has none of its own) or its environment can't be read whole: unreadable, over 256 KB, or a run id that isn't UTF-8. The facts `semon push` sends carry each live process's run ids, so a receiver answers `run` without reading `/proc`. `exit` is `null`: no log records a run's exit status (a Codex `task_complete` error is a turn's outcome, shown as the state `error`), and none is inferred. Turns and handoffs use the same native identities across Query, Transcript and Viewer reads. `since` is a duration back from now (`90m`, `2h`, `7d`) or an RFC 3339 time. A failure has a closed `code` (`unknown_session`, `unknown_turn`, `invalid_arguments`, `outside_window`, …): `semon query` exits nonzero, and `semon mcp` returns a tool result with `isError`.

When a native log changes during verification or reading, ordinary local
`semon query` / stdio MCP calls discard the failed attempt and retry the complete
query once, including preparation and derivation. If that retry also races a
writer, the JSON error has `error.code: "source_changed"`. No partial answer is
returned. Invalid proofs, rewritten sources, and sources outside the native homes
remain refusals and do not trigger this retry.

An older session index schema is refused with the actual SQLite index path and
recovery instructions. The index is a derived cache: move its `.sqlite3` file and
its `-wal` and `-shm` sidecars aside by renaming them, then run the command again.
Keep the native logs available for rebuilding. Semon does not rename, migrate or
delete these files automatically.

```sh
semon query list_sessions --state working --json
semon query get_session SESSION_ID
semon query get_session_activity SESSION_ID --kind steps --limit 100
semon query read_transcript SESSION_ID --before 200 --limit 50
semon query stalls --idle-minutes 30
semon query list_sessions --since 90d --newer-than 60d   # a wider window
semon query get_session SESSION_ID --all                 # every log file
```

## Analytics materialization

`semon analytics materialize` is the explicit entry point for
analytics publication. It admits native logs into the Event Index and reads the
committed warehouse without observing live runtime. It publishes Parquet under
`<index parent>/analytics-store`. Viewer, MCP, push and receive never enable it
implicitly. The shared library initializer
creates an empty current native index and records a random namespace plus an
independent origin incarnation together in the private JSON
`<index parent>/analytics-namespace`. Later calls reuse all three identities;
initialization alone leaves publication pending and writes no empty snapshot.
Deleting that state directory creates a new namespace and new session IDs;
there is no automatic reconciliation or rename/transfer workflow yet. Typed
local paths can be present in the Parquet, so governed export remains a
separate operation. Writer ownership is acquired before namespace creation or
native admission. On contention the command reports the other writer and
preserves the Index and namespace. Corrupt or unsupported indexes are refused
unchanged. Admission scans the configured native homes in full. `--since` and
`--all` do not bound analytics input.

To add the enrolled machines from a receiver, run
`semon analytics materialize --machines DIR --cache PATH`. The writer reads
the native homes under `DIR/machines/`. Use the same state directory as the
Viewer to reuse each Event Index and its normalized facts. The materializer
keeps each analytics producer identity alongside that index.
Choose a cache outside the receiver. Each received machine needs a readable
`facts.json` with a stable host ID or sender analytics namespace. Run
`semon push` with a current sender to refresh missing identity. When local
materialization is enabled, a received copy sharing either identifier with the
local machine is skipped. A published origin keeps its claim if another
enrollment reports the same identity. If multiple unpublished enrollments
claim the same machine, all conflicting enrollments are refused. An enrollment
that reports a change to an already published identifier is also refused.
Healthy machines continue to materialize. A bounded multi-machine drain
resumes after the last origin it served when the shared budget ran out.

`dim_machine.display_name` carries hostnames and receiver registry `owner_name`
labels into the analytics warehouse and its exports. The materialize summary
reports `skipped=N` for received machines with missing, invalid, or conflicting
identity. `analytics-store/analytics/received-status.json` records the count
and pairs each skipped enrollment's display label with its published origin
keys for the digest cost readout, even when the analytics generation stays the
same. Exclusions and benign local mirrors do not add to the count.
`--no-local` selects received machines only, and `--exclude-machine ID_OR_NAME`
can be repeated to match enrollment IDs, owner names or facts hostnames.
An exclusion affects the current drain. Published origins stay in the store.
Use a separate cache when switching between local and mirrored copies of a host
already represented in the store. Once `--machines` has published the local
origin, local-only materialization, including T3 telemetry and managed
Antigravity, can use the same cache. Use `--machines` without `--no-local` to
admit the local origin into a received-only store. Analytics export and reset
support single-origin local stores.

Each origin keeps its durable `dim_machine.machine_key`. The label uses the
local hostname or the received machine's owner name, hostname or ID, in that
order. Label changes can publish without replaying existing sessions.

`--batch-sessions N` limits sessions per chunk (default 64),
and `--batch-steps N` limits admitted steps (default 8192). Both limits must be
positive integers no greater than `min(usize::MAX, i64::MAX)` for the build
(9223372036854775807 on a 64-bit build); a session exceeding the step budget
stays whole. By default, one-shot runs drain chunks immediately from a single
committed Index snapshot. Later commits appear on the next drain.

For native one-shot runs, `--max-batches N` caps committed batches and
`--max-wall-secs SECS` sets a soft wall-clock budget. Both take positive integers.
These limits apply to the whole command, across selected machines. With
`--max-batches`, each selected machine gets one batch per round while budget
remains. A display name update alone uses no batch.
Budget checks follow publication and compaction. Native admission, setup, or one
large batch can overrun the time budget. A partial run exits successfully with
`more_work=true`. Run the same command again to finish the saved sweep.
New and changed sessions publish in order of most recent activity within each
origin. A shared store drains live work from all selected origins before
repricing. Repricing resumes from its own cursor each pass, after native
admission and any newly detected changes. Bounded cold inventory and ordinary
live delta continuations can resume their pinned endpoint without fresh native
admission. `more_work=false` means the admitted snapshot and any repricing have
finished.

Materialization fails immediately if another writer holds `analytics.lock`.
Pass `--lock-wait-secs SECS` to give it time to release the lock. This also
applies to T3 and managed Antigravity materialization.

A publication chain owns its request generation, progress and a budget of three
operational failures across opening the store, reload barriers, chunks and
compaction. Success within that chain never resets the budget; retries wait
1s/2s plus publication spacing. Periodic retirement has its own maintenance
chain and three-failure budget, suspending and restoring the entire publication
chain. Its retries can add failures to the overall wait; they neither spend nor
reset the publication budget. Terminal refusal, NoWriter, owning-waiter
cancellation and shutdown drop the chain. The next chain starts at zero.
Each request waits for the last selected chunk and its compaction.

```sh
semon analytics materialize --all
semon analytics materialize --all --batch-sessions 16 --batch-steps 4096 --max-wall-secs 480
semon analytics materialize --watch --since 7d
```

In watch mode, the writer runs a bounded session pass on startup and follows up
immediately while work remains. It polls for local or missed input changes every
`--poll-secs` (default 300). Between passes, it checks configured Claude, Codex,
and Copilot session files every `--local-scan-secs` (default 5). Changes to
`.jsonl.zst` files can trigger a pass. Admitting those native compressed logs
directly is follow-up work. `--no-local` skips these local scans.

With `--machines DIR`, the writer also reads
`DIR/materialize.wake` once per idle second. Only `semon receive` writes this
file. It publishes an advisory JSON record with the receiver's process-start
epoch and separate counters for successful session/facts and T3 pushes. The
first local file change or receiver notification opens a fixed `--debounce-secs`
window (default 60). Further changes coalesce into that window, and changes
during a pass can open a fresh window.
The periodic scan covers missing or unreadable wake records.

Add `--t3-db PATH` to project T3 telemetry in the same process at startup and
every `--t3-interval-secs` (default 900). A T3 wake only projects received
snapshots. Add the managed Antigravity source flags to publish that metadata at
startup and every `--antigravity-interval-secs` (default 1800). `--no-local`
skips local T3 and managed Antigravity. The legs run in sequence and release
the shared writer lock between passes.

For Linux supervision, use one systemd writer service for the store. Set the
paths for the receiver, local state and optional sources in `ExecStart`.

```ini
[Service]
Type=notify
ExecStart=/usr/local/bin/semon analytics materialize --watch --machines /path/to/receiver --cache /path/to/state/index.json --thermal-sensor auto
Restart=always
WatchdogSec=180s
```

The supervisor sends watchdog notifications from the work loop and exits
successfully after SIGINT or SIGTERM. An admission or publication failure
exits with an error. `--thermal-sensor` accepts a millidegree sensor path or
`auto` for Linux package sensor discovery. With a sensor configured, the writer
pauses work at `--thermal-pause-c` (default 75 °C) or on a read failure and
resumes at or below `--thermal-resume-c` (default 65 °C). It continues sending
watchdog notifications while paused.

On rollback, restore the analytics store and its origin checkpoints together
with the matching SQLite Index and Magpie receipt state for that binary.
Mismatched checkpoints can trigger a full inventory walk. See the
[checkpoint monitoring reference](docs/reference/analytics-checkpoints.md).

`semon analytics coverage` reads one already-published analytics snapshot without
starting the writer or taking its lock. It groups live `fact_session` rows by their
recorded transform, rules, price and taxonomy versions plus source/computation
status, and reports session and step coverage. The manifest versions are displayed
as writer **TARGETS**, not as a claim that every session refreshed uniformly.
Native pending, failed and frozen derivation state is not part of this report.
Like the writer, it refuses a symlinked state or store directory and a store without its
`analytics-namespace`. It holds the live map in memory, as the writer does, so its memory
grows with the number of live sessions.

Coverage also checks the local Codex home (`CODEX_HOME`, default `~/.codex`,
or `--codex-home DIR`). If it finds `.jsonl.zst` files under `sessions/` or
`archived_sessions/`, which the local index skips, text output warns and JSON
includes `compressed_codex_rollouts` with the count and newest available
modification time in UTC. The scan checks up to 16,384 entries in each root
and uses the native input depth limit of 12 path components. JSON sets
`compressed_codex_rollout_scan_limit_reached` to `true` when the entry limit is reached.
If the Codex home or a rollout root is a symlink or another non-directory, or a
filesystem error prevents inspection, coverage still prints the published
snapshot and any local matches it found. Text output warns that the scan is
incomplete, and JSON sets `compressed_codex_rollout_scan_incomplete` to `true`.
A missing Codex home or rollout root is treated as empty.

```sh
semon analytics coverage
semon analytics coverage --json
```

`semon analytics export DESTINATION` makes a verified local bundle of the current
published snapshot. The destination must be empty and outside the store. The bundle
contains the namespace, manifest, live map, referenced immutable Parquet files and an
`export.json` receipt written last with paths, sizes and SHA-256 hashes. Export proves
that every live session UID belongs to the local namespace and only shares the existing
`analytics.lock`; if materialization holds it, export refuses rather than copying a torn
snapshot.

Author-owned labels and work records live separately in `asi-durable.sqlite3`.
`semon asi backup PATH [--cache PATH]` uses SQLite online backup and refuses an
existing destination. Analytics exports include categorical label assertions, never
durable free text; analytics rebuild/reset preserves the durable file. The Rust
writer API is available in `semon-asi`. Add a row with
`semon asi add lane --id my-lane --values row.json [--cache PATH]`, where
`row.json` contains a JSON object such as `{"title":"Investigate query latency"}`;
use `--values -` for stdin. The same shape supports all nine durable tables.
Success prints only `id` and `revision`. With `asi-query`, local stdio MCP offers
`asi_add` (`table`, `id`, `values`) against its configured store, using the same
Writer validation and lock. See [durable state](docs/design/asi-store.md#durable-state).

Choose backup operations by what you need to preserve:

| Operation | Preserves | Does not replace |
| --- | --- | --- |
| `semon analytics export DESTINATION` | Verified current published analytics snapshot and its namespace | Durable free-text backup, native history/archive custody, private pairing state |
| `semon asi backup PATH` | Author-owned durable SQLite state, including its local body fields | Analytics snapshot export or native history/archive custody |

Neither command is a complete machine backup. Keep destinations private, and
preserve native evidence and continuity-critical state separately under the
[operator backup/recovery guidance](docs/design/asi-operator-journey.md#backup-and-recovery-beyond-the-two-shipped-export-commands).
Do not copy a running SQLite file as a substitute for its supported backup API.

`semon analytics reset` is explicit destructive maintenance for the analytics store
only. It requires `--confirm` with the exact `analytics-namespace`, plus exactly one of
`--verified-export DIR` or the clearly named `--without-export` waiver. A verified bundle
must be outside the store and still match the current manifest, live map, referenced files
and namespace bytes under the exclusive lock. The waiver can discard imported or frozen
facts that cannot be rebuilt. Reset does not touch native logs, archives or the SQLite
Event Index, and keeps the namespace by default so the next materialization retains session
UIDs. `--new-namespace` removes that namespace while the writer lock remains held; the next
materialization generates a fresh namespace and does not reconcile identities.

```sh
semon analytics export ./analytics-backup
semon analytics reset --confirm origin-... --verified-export ./analytics-backup
semon analytics reset --confirm origin-... --without-export --new-namespace
```

To give Claude Code's agents these tools, add the server once; user scope makes it available in every project. It reads the last 30 days; add `--since 7d` for a lighter first run or `--all` for everything:

```sh
claude mcp add --scope user semon -- semon mcp --since 30d
```

Or put it in a project's `.mcp.json`:

```json
{
  "mcpServers": {
    "semon": { "command": "semon", "args": ["mcp", "--since", "30d"] }
  }
}
```

## Copilot CLI saved-state support

Linux Copilot CLI 1.0.90/1.0.91 schema 1 sessions are browsed directly with
`semon sessions --copilot-home PATH`, without running `semon-copilot` capture.
`COPILOT_HOME` supplies the default override. Copilot event files also participate
in redacted `semon push`/receive and multi-machine viewing. Usage is a cumulative
saved snapshot; missing outcomes, approvals, fresh usage and logical lineage stay
unknown. Native homes are read-only. See [supported versions, commands and
acceptance limitations](docs/copilot-cli.md).

## Development checks

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Browser checks use the locked tooling in `tests/ui/` (`npm ci` and
`npx playwright install --with-deps chromium`); `.github/workflows/ui.yml`
contains the fixture and server setup. CI makes no pixel comparison; the
checks' screenshots are uploaded as artifacts for review. The Linux browser
launcher uses the checked-in `tests/ui/fontconfig.conf` to assign `rgba` to `rgb`,
matching Ubuntu CI without changing the host configuration or system fonts.

## Harness icons

Semon shows each harness's official icon to identify where a session came from. The unmodified files are in
`assets/harnesses/`, with their sources listed in `assets/harnesses/NOTICE.md`. They are not covered by this
repository's Apache-2.0 license.

Third-party trademarks are the property of their respective owners. Semon is not affiliated with or endorsed by these companies.

Model reference prices refresh automatically in long-running processes; see
[runtime pricing](docs/runtime-pricing.md) for offline fallback and configuration.
