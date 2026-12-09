# Fleet search

**Status:** Phase 1 architecture review passed (with conditions below); revises [PR #922](https://github.com/onsager-ai/semon/pull/922) to put fleet search in the centralized Semon receiver and enforce owner-scope custody at its service boundary.

The revision retains the SQLite STRICT schema and separate FTS5 corpora
`documents_fleet_fts`, `documents_fleet_memory_fts`, and
`documents_owner_log_fts`, v1 redaction of every
indexed byte before truncation, sealed transcript reads with
`semon_sessions::sealed::LogFile`, and `--exclude-machine`. It also retains
Claude Markdown memory with atomic `memory/manifest.json` tombstones, the
body-bearing `wb-excerpts.jsonl` sidecar subject to a separate push-protocol
gate, quoted prefix queries with glossary aliases, `--status`, and the
[MCP search consumer audit](#mcp-search-consumer-audit) covering
`semon query view` and `body_query::stream_cards`.

## Service and custody

Add `crates/bush-search` as a workspace library linked into `semon receive`.
The receiver handles source admission and redaction, and the library handles
the derived index and queries. The central receiver exclusively owns
`<state-dir>/search.sqlite3` (mode `0600` in a `0700` directory), its WAL
and sidecars, and its single writer. Use a bounded SQLite busy timeout.
Search opens source databases read-only with normal WAL visibility. It never
acquires `analytics.lock` or `sessions-index` writer locks, checkpoints a
source database, or modifies native inputs. Body text stays out of analytics
and the Hub.

Use the existing cross-host HTTPS endpoint and receiver listener with zero
new ports or tailnet/Tailscale Serve routes. There is no standalone
`bush-search` binary, per-host search daemon, or direct agent SQLite read
mode. Agents query through the centralized HTTP API or MCP tools.

**Custody test.** Owner-scope custody fails if any agent lane can directly
read `search.sqlite3` or an upstream owner-scope source file. This includes
lanes sharing the receiver's OS user and agent hosts with ambient admin,
root SSH, or cloud-console credentials to the receiver or a privileged-memory
origin. File permissions and API grants cannot protect files from an agent
that already has OS or administrative access.

1. **Phase 1 · Fleet only.** After architecture review, enable search on the
   existing receiver. Index fleet transcripts and optional KB or glossary
   content. Add fleet WB_MSG excerpts after their protocol gate and
   non-privileged memory when its source selection is validated. Owner-log
   and privileged-memory ingestion, including privileged-memory pushes for
   search, stay disabled. The receiver refuses owner-inclusive search and
   status requests.
2. **Phase 2 · Owner scope.** Move the receiver, `search.sqlite3`, and
   `owner-log.sqlite3` to a dedicated agent-free host with backups or an
   agent-free managed cloud container. The
   [cloud receiver design](cloud-receiver.md) describes a deployment model
   with a sender-only public allowlist. Serve search on the authorized
   private HTTPS path in such a deployment.
   Agent hosts must hold zero ambient admin, SSH, or console credentials to
   the receiver. Before ingesting privileged memory, remove ambient SSH
   and equivalent administrative access from agent hosts to its origins.
   Once zero lanes can directly read the index or owner-scope sources,
   explicitly enable owner-log and privileged-memory ingestion. Exclude
   `is_private = 1` rows even for holders of `search:owner_log`.

## Centralized API and clients

Enable search only when `--search-config PATH` is explicitly supplied to
`semon receive`; it is off by default. Without this option, search adds zero
behavior, startup work, or request latency. Load JSON with mode
`0600` and `O_NOFOLLOW`, following `--owner-log-config`. The auth file holds
token IDs, SHA-256 digests, and scope grants. Use the
[#905 constant-time Bearer verification pattern](https://github.com/onsager-ai/semon/pull/905).
Keep caller tokens in the encrypted store or a mode `0600` file. Never put
them in environment variables or Git.

Mount both paths in [`serve.rs`](../../crates/semon-push/src/serve.rs) before
Viewer admission using the
[`owner_log_api.rs`](../../crates/semon-push/src/owner_log_api.rs) pattern.
Exclude `/api/search` and `/mcp` from Viewer fallback, and give `log_refusal`
the fixed route labels `"/api/search"` and `"/mcp"`; refused requests must
neither log raw query strings such as `?q=...` nor fall through to Viewer HTML.
Require strict Bearer authentication on both routes. Never accept Viewer
cookies, including when a reverse proxy exposes Viewer routes on the same
listener.
Neither path uses Viewer browser slots, the `sessions-index` database, or
`analytics.lock`. Call `slot.authenticated()` immediately after successful
Bearer verification, before reading the MCP body or opening a query
snapshot. Proxied hosts can share a loopback peer IP. Releasing the
unauthenticated per-IP slot prevents accepted clients from counting toward
`Limits::connections_per_ip = 4`. The listener's total connection limit
still applies. Give `GET /api/search` and `POST /mcp` their own dedicated
concurrency cap, such as `search_connections = 8`, inside the receiver's total
`Limits::connections = 32` cap, so a burst of search callers can never exhaust
slots needed by push senders.

- **`GET /api/search`** accepts `?q=...` with optional `kind`, `host`,
  `thread`, `repo`, `since`, `limit` and `scope`. Accept `?status=1`
  with optional `scope` for status. Reject mixed status and query parameters,
  duplicate or unknown parameters, invalid filters, and request bodies.
  Return JSON with `Cache-Control: no-store`. Return `405` for other methods,
  `414` past a 4 KiB request target, `431` past an 8 KiB header block, and
  `400` for a `q` longer than 512 Unicode characters.
  Preserve the receiver's global `HEAD_MAX_BYTES = 16 KiB` for push and Viewer
  routes; enforce the search target limit of 4 KiB (`414`) and header limit of
  8 KiB (`431`) inside the search handler.
- **`POST /mcp`** is locked to the MCP JSON-RPC 2.0 methods `initialize`,
  `ping`, `tools/list` and `tools/call` for the `search` tool. It accepts one
  message per request and returns a single JSON response for calls, including
  `status: true`. Any new MCP method or tool requires a separate architecture
  review gate. Require an explicit `Content-Length` and reject chunked bodies
  as the receiver already does on token-authenticated body routes. Preserve
  `HEAD_MAX_BYTES = 16 KiB` globally for push and Viewer routes, and enforce
  the search handler's 4 KiB target (`414`) and 8 KiB header (`431`) limits
  there. Enforce an explicit small body cap (64 KiB) before calling
  `read_body`; never inherit `MAX_BODY_BYTES = 6 MiB`. Enforce the same query
  length as the GET endpoint.
- **Shared access checks.** Both routes use the same Bearer check and
  per-token-ID token bucket. Return `429` with `Retry-After` when it runs
  out. `search:fleet` grants fleet queries and status. The default scope is
  `fleet` for every token. Explicit `fleet_and_owner_log` requires both
  `search:fleet` and `search:owner_log` and stays unavailable until Phase 2
  custody holds and the owner-scope inputs are explicitly enabled.

`semon query search` and `semon mcp --remote <url> --token-file <path>`
are thin HTTPS clients. The MCP command keeps the agent-facing stdio
JSON-RPC exchange and sends search calls to the receiver; the CLI uses
`GET /api/search`. Neither client opens a local search DB or listens on a
port. Authentication and transport errors fail the request.

## Query and status

Tokenize plain text with `unicode61`, double embedded quotes, and compile
each quoted token with a suffix asterisk, as in `"foo"*`. Join terms with
AND. Expand the longest matching fleet glossary alias once into an OR group
of the literal and its canonical term or phrase. Bound input and expansion
size, reject empty or tokenless input, and bind the MATCH expression and all
filters. Input cannot supply FTS operators.

Exact-match metadata filters combine with AND. `since` is inclusive UTC
epoch milliseconds and excludes unknown dates. `limit` accepts 1–50 and
defaults to 10. Callers resolve lanes to thread IDs outside Semon. Return
`kind`, `host`, nullable `thread`, `path_or_link`,
nullable UTC `date`, redacted `snippet` (at most 200 Unicode characters
including ellipsis), and numeric `score`. Order by score ascending,
authored time descending with unknown dates last, then source key ascending.
Return total matching rows and per-visible-host `index_as_of` from the
oldest fully applied input watermark. Freshness is unknown if an expected
input lacks a committed watermark.

`--status` (MCP `status: true`) returns per-host and per-source received and
indexed cursors, state, lag in seconds, and the scope's aggregate zero-result
count. Equal cursors mean zero lag. Missing or incomparable watermarks mean
unknown lag. Count each successful document query once across both transports.
Keep only UTC hour, effective scope, elapsed milliseconds and counters for a
rolling two weeks. Keep query text, credentials, snippets and raw source paths
out of telemetry and service logs.

### MCP search consumer audit

The former origin-local MCP `search` tool was defined in
[`semon-cli`](../../crates/semon-cli/src/main.rs). The audit in PR #922 found
no live external consumers. Update CLI parsing, MCP schema and dispatch, and
affected tests and documentation together under the
[pre-release policy](../../AGENTS.md#pre-release-compatibility-policy).
The evolved MCP tool uses `query` for plain text and rejects unknown
properties.

| Contract | Former origin-local MCP `search` | Fleet MCP `search` |
| --- | --- | --- |
| Query | Required FTS5 expression | Plain text; compiled as quoted prefix terms |
| Filters | `repo`, `harness`, `part`, `since`, `until` | `kind`, `host`, `thread`, `repo`, `since`, `limit`, `scope` |
| Limit | 1–200, default 20 | 1–50, default 10 |
| Status | Not available | `status: true`; source cursors and lag |
| Hit fields | `body_uid`, `session_uid`, `turn_uid`, nullable `step_uid`, `part`, nullable `ts`, `snippet: {untrusted_text}` | `kind`, `host`, nullable `thread`, `path_or_link`, nullable UTC `date`, `snippet`, `score` |
| Envelope | `hits`, `truncated`, `data_notice` | `hits`, total matching rows, per-host `index_as_of`; status is a separate response |
| Read companion | `view` by full ASI UID | Preserve `view` unchanged |

Preserve `semon query view` and
[`body_query::stream_cards`](../../crates/semon-sessions/src/body_query.rs)
(`StreamCard`, `collect_stream_cards`), including their push and session-facts
consumers. Keep `body_fts` and its writer until the fleet implementation
supersedes their search callers. Update `asi_surface.rs`, `agent_surface.rs`,
`crates/semon-sessions/src/model/tests.rs`, and
[`asi-operator-journey.md`](asi-operator-journey.md) when changing the
search surface.

## Index and scope isolation

Use the workspace's bundled SQLite with WAL and ordinary FTS5 content tables.

```sql
CREATE TABLE documents (
    id INTEGER PRIMARY KEY,
    source_key TEXT NOT NULL UNIQUE,
    source_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN (
        'user', 'assistant', 'tool_call', 'owner_log', 'wb_msg',
        'memory', 'kb', 'glossary'
    )),
    scope TEXT NOT NULL CHECK (scope IN ('fleet', 'owner_log')),
    host TEXT NOT NULL,
    thread TEXT,
    repo TEXT,
    path_or_link TEXT NOT NULL,
    authored_at_ms INTEGER,
    text TEXT NOT NULL
) STRICT;

CREATE INDEX documents_source ON documents(source_id, scope);

CREATE TABLE source_cursors (
    source_id TEXT NOT NULL,
    host TEXT NOT NULL,
    source_kind TEXT NOT NULL CHECK (source_kind IN ('memory_policy',
        'transcript', 'owner_log', 'wb_msg', 'memory', 'kb'
    )),
    scope TEXT NOT NULL CHECK (scope IN ('fleet', 'owner_log')),
    received_cursor TEXT,
    received_at_ms INTEGER,
    indexed_cursor TEXT,
    indexed_at_ms INTEGER,
    state TEXT NOT NULL CHECK (state IN ('pending', 'ready', 'unavailable')),
    PRIMARY KEY (source_id, scope)
) STRICT;

CREATE TABLE glossary_aliases (
    alias TEXT NOT NULL,
    target TEXT NOT NULL,
    PRIMARY KEY (alias, target)
) STRICT;

CREATE TABLE query_stats (
    hour_start_ms INTEGER NOT NULL,
    scope TEXT NOT NULL CHECK (scope IN ('fleet', 'fleet_and_owner_log')),
    latency_ms INTEGER NOT NULL CHECK (latency_ms >= 0),
    queries INTEGER NOT NULL CHECK (queries > 0),
    zero_results INTEGER NOT NULL CHECK (zero_results BETWEEN 0 AND queries),
    PRIMARY KEY (hour_start_ms, scope, latency_ms)
) STRICT;

CREATE VIRTUAL TABLE documents_fleet_fts USING fts5(
    text, tokenize='unicode61', prefix='2 3'
);

CREATE VIRTUAL TABLE documents_fleet_memory_fts USING fts5(
    text, tokenize='unicode61', prefix='2 3'
);

CREATE VIRTUAL TABLE documents_owner_log_fts USING fts5(
    text, tokenize='unicode61', prefix='2 3'
);
```

Use each document ID as the FTS rowid. In one transaction update the document,
replace or remove its FTS entry, and advance the indexed cursor. Retry failed
batches from the last committed cursor. Read hits and freshness in one
snapshot. Derive opaque source IDs and keys from canonical, length-delimited
native identity tuples. Cursors identify a qualified transcript generation
and complete record boundary, an owner-log generation and append watermark,
or a committed message, memory or KB revision. Measure watermark times at
receiver observation and retain the last fully applied watermark during
partial replay. Reconcile changed source identities or invalid cursors before
claiming coverage.

The derived search database schema is version 3. Rebuild older derived indexes
from retained authorized sources. Fleet transcripts and KB documents stay in
`documents_fleet_fts`; Fleet memory uses `documents_fleet_memory_fts` so hidden
or blocked memory rows cannot affect Fleet BM25 statistics.

BM25 uses corpus-wide statistics. Keep the corpora physically separate and
require `WHERE d.scope = 'fleet'` or `WHERE d.scope = 'owner_log'` on the
corresponding FTS join. Apply identical bound metadata predicates and count
the same matches before limiting. An authorized owner-inclusive query uses
`UNION ALL` with BM25 computed independently in each corpus. Fleet queries
and status read only fleet aliases, cursors, freshness and statistics,
including when a host contributes to both scopes.

Require a negative BM25 regression through HTTP with a fleet token. Keep
fleet rows, aliases and queries fixed while adding, editing and removing
hidden matching and nonmatching rows of different lengths. Require bit-for-bit
identical counts, hit order, snippets and scores across metadata filters and
small limits. Cover a hidden-only query, status for hidden-only and shared
hosts, refusal of an explicit owner request, and an authorized Phase 2 query
that sees the hidden fixture.

## Source ingestion

All remote sources use the existing `semon push` → `semon receive` HTTPS
path with zero new tailnet routes. Remote agents do no indexing. Accept only
configured, authorized sources. Apply
[`semon_sessions::redact::redact`](../../crates/semon-sessions/src/redact.rs) (v1)
after decoding and before truncation to every indexed text byte and every
source-derived string stored or returned, including metadata and aliases.
This includes local inputs and already-redacted pushes. Generate snippets
from redacted index text.

- **Transcripts.** Index received and configured origin-local Claude and
  Codex logs with `fleet` scope. Antigravity is deferred because
  `semon push` does not carry its transcripts. Read received logs via
  `semon_sessions::sealed::LogFile` to recover sealed ranges. Preserve
  generation, record boundaries, native provenance and archive identity
  through the [session source reader](session-source-reader.md). Support
  repeatable `--exclude-machine <id>` with the materializer's matching
  rules, for example to exclude a stale received copy when its live local
  source is configured. Index user and assistant text and tool-call names
  with up to 500 Unicode characters of redacted arguments. Exclude raw tool
  results and base64 blobs. Use stable origin, harness, session, event and
  part identities, or qualified record locations where event IDs are absent.
- **Owner log · Phase 2.** Read `owner_log_entries` in the receiver's
  `owner-log.sqlite3` by `entry_id` on the same source generation and
  identify documents by `entry_id`. Admit only `is_private = 0`. Reconcile
  privacy updates as well as inserts, removing excluded rows from FTS and
  re-admitting unmarked rows. Check file identity and SQLite `data_version`
  on the same read-only source connection used for the last reconciliation.
  Refuse owner-inclusive snapshots on change, reopen, or source failure
  until reconciliation completes. Owner-inclusive queries are refused while
  the owner-log source is unavailable or has not been reconciled. Fleet
  queries and fleet status are independent of that check.
- **WB_MSG · separate protocol gate.** Use the
  [native footer parser](../../crates/semon-sessions/src/t3_wb_msg.rs)
  to strip the sender note and footer from stamped messages. Redact and
  keep the first 500 Unicode characters in `fleet`. Push the body-bearing
  `machines/<id>/wb-excerpts.jsonl` sidecar keyed by native `message_id`
  and upsert by origin and message identity. Keep `WbMessage` and
  `t3-telemetry.json` body-free. Before rollout, review and choose the
  sidecar transport, admission rules, payload limit and origin redaction.
- **Memory.** BU3 v1 uses Claude Markdown. Use whole-file push with
  `replace: true`, `redactor_version: 1`, and retained archive versions
  for `machines/<id>/memory/claude/<project-slug>/<file>.md`, including
  project memory on remote orchestrator hosts once Phase 2 custody holds.
  A complete pass publishes atomic `machines/<id>/memory/manifest.json`
  listing live relative paths, SHA-256 digests and mtimes. Tombstone missing
  paths in the index while retaining source and archive bytes. Key by
  origin, harness and normalized relative path, and record the redacted
  digest and redactor version. Keep memory disabled until receiver-side
  source selection is validated. In Phase 1 admit only explicitly
  designated non-privileged sources. Before enabling privileged memory,
  validate a receiver-owned classification rule by origin, harness and
  normalized path. Sender labels and file content cannot grant scope.
  Reconcile affected scopes before serving queries after a rule change.
  Memory indexing reads only the versioned received store under
  `machines/<id>/memory/`; it never scans a local home directory. Phase 2
  classification is opt-in through `semon search-index --memory-policy PATH`;
  keep that file in a receiver-owned `0700` configuration directory with
  `0600` file permissions. The policy uses receiver-verified machine IDs as
  origins. Search services can set `memory_policy` in `search.json` to verify
  policy freshness for every request. Without a policy, the Phase 1 received
  source and project allowlists remain the admission path. A bad, corrupt or
  unavailable snapshot, including Phase 1 non-privileged memory, intentionally
  purges previously indexed memory for the affected scope and clears its
  watermark (`state=unavailable`) rather than serving stale snapshots. A later
  valid snapshot rebuilds that scope cleanly.
  Codex memory is deferred in BU3 v1. Exclude `memories_1.sqlite` from
  raw push.
- **KB and glossary.** Skip an omitted or absent `--kb-dir`. Index
  Markdown and source-relative links in `fleet`. An `Aliases:` line maps
  comma-separated names to the canonical heading. Update redacted alias
  mappings in the same transaction as glossary documents.

## Operation and review gates

Run bounded incremental indexing in a paired `semon search-index` process:
the same `semon` binary in a separate systemd unit, mirroring
`semon-materialize-daemon.service`. Constrain that unit with `CPUQuota=15%`,
`Nice=19`, `IOSchedulingClass=idle`, and `IOReadBandwidthMax`/
`IOWriteBandwidthMax`; on thermally constrained hosts, pause at 75 °C (or
when the configured sensor is unreadable) and resume at or below 65 °C. Keep
the receiver service at `CPUQuota=30%`. The two processes share only
`<state-dir>/search.sqlite3` inside the same service boundary. `semon receive`
opens that database strictly read-only with `SQLITE_OPEN_READ_ONLY` and WAL
snapshots, holds zero writer locks, and shares zero CPU quota with backfill.
This protects live push admission and low-latency analytics endpoints while
letting the two services restart independently. Pace backfill in
`--batch-max-bytes` batches (default 4 MiB) and yield between batches. Serve
committed snapshots during pauses and expose backlog through cursor status.
Index only durable qualified inputs. Report unavailable coverage for missing
sources and rebuild derived state from authorized retained inputs. Rebuilds
reset aggregate search telemetry.

For owner-log indexing, `owner_log_meta.revision` is a store rebuild epoch.
Any mismatch with the indexed revision forces a full rebuild without changelog
reconciliation; `owner_log_changelog.seq` drives incremental replay. Streaming
backfill reads at most one entry body past `--batch-max-bytes` before stopping
the batch, and always admits at least one entry for forward progress when an
entry exceeds the byte limit.

Ordinary row writes do not bump `owner_log_meta.revision`. Replacing the store
creates a new `instance_id`; an operator repair bumps the revision to force a
full derived-index rebuild. An out-of-band write that bypasses SQLite triggers
changes neither `owner_log_changelog.seq` nor the revision and is undetectable
by design. The single-writer receiver-root invariant, enforced by
`Receiver`'s exclusive store lock, prevents trigger-bypassing writes. After
upgrading from a pre-release store whose older triggers bumped the revision on
each write, a lagging search-index cursor can cause at most one full rebuild;
that rebuild is expected.

Search ships inside `semon` through the existing
[`release-binary.yml`](../../.github/workflows/release-binary.yml) packaging
without workflow changes.
There is no separate search release workflow or analytics cutover dependency.
Use [Rust CI](../../.github/workflows/rust.yml) to verify scoped access,
redaction, blob exclusion, replay and failed batches, privacy changes, and
memory replacement and tombstones. Verify both routes work with Viewer
disabled and that backfill leaves receiver and materializer writer paths
intact. Before enabling Phase 1 live, verify in CI or a bounded rehearsal that
backfill under thermal pause does not increase push admission latency or cause
push failures. Measure end-to-end p50 below 200 ms on the fully indexed corpus.
Revisit embeddings or Tantivy after two weeks only if latency or recurring
misses beyond alias coverage justify it.

Disable search in receiver configuration to roll back the feature. If a
binary rollback is needed, restore the previous pinned Semon artifact
and configuration. Rebuild any incompatible derived index from retained
authorized sources and leave source data in place.

- [x] Central receiver and existing ingress path. Owner-log private rows
  excluded. Codex memory deferred.
- [ ] Complete architecture review before Phase 1 and before provisioning
  search tokens.
- [ ] Before any owner-scope ingest, complete a separate Phase 2 architecture
  review gate covering the chosen agent-free host, backup plan and migration
  path.
- [ ] Handle removal of ambient administrative, SSH and console credentials
  from agent hosts as a separate operator/owner decision; do not bundle it
  inside search asks. Before Phase 2, verify that agents cannot read either
  database or upstream owner-scope files. Validate privileged-memory source
  selection and origin custody before enabling that input.
Memory policy revocation applies to requests that begin after the revocation
transaction commits. In-flight queries authorized before commit complete against
their pinned WAL snapshot. The receiver storage root is single-writer under
`Receiver`'s exclusive store lock.
