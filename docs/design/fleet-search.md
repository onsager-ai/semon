# Fleet search

Status: Gate A passed; implementation contract for a derived search index on
the receiver host. This document defines the
implementation contract for a derived search index on the receiver host.

## Scope

Search received and origin-local Claude and Codex transcripts, the owner log,
stamped Workbench messages (WB_MSG), current versions of agent memory, and an
optional knowledge base and glossary. Antigravity transcripts are deferred;
`semon push` does not send them. The receiver host answers from its local index.
Existing incremental push carries remote data, and origin hosts do no search
indexing. A source that is offline can still contribute results up to its
indexed cursor. When local inputs are configured alongside received inputs,
support repeatable `--exclude-machine <id>` selection using the materializer's
machine matching convention. The local host excludes its own stale received
machine directory and reads its live transcripts directly.

Under the [pre-release policy](../../AGENTS.md#pre-release-compatibility-policy),
`semon query search` changes directly from origin-local body search to fleet
search. Update the CLI and MCP schemas and callers together. Keep
`semon query view` on the existing [origin-local focused body path](../../crates/semon-sessions/src/body_query.rs)
with its current access checks and full ASI UIDs. Leave
[`body_fts` and its writer](../../crates/semon-sessions/src/events/store/bodies.rs)
in `sessions-index` in place until fleet search supersedes it. Remove
superseded search code only after checking its current callers. The MCP
`search` tool's present consumer contract and the proposed fleet contract are
recorded in [MCP search consumer audit](#mcp-search-consumer-audit). The audit
found no live external consumers of the current origin-local search surface;
update internal callers with the CLI and MCP change. Preserve `semon query
view` and `body_query::stream_cards` (`StreamCard`, `collect_stream_cards`),
also used by push and session facts. The stream-card module may move out of
`body_query` if that gives it a cleaner owner.

Consumers resolve lanes to thread IDs outside Semon. The search contract has
no lane filter, raw tool results, base64 payloads, live host fan-out, or write
operations on source data. Start with FTS5. Revisit embeddings or Tantivy after
two weeks only if full-index p50 exceeds 200 ms or zero-result queries show
frequent misses that aliases cannot fix.

## Process and custody

Add the workspace crate `crates/bush-search` and a standalone binary named
`bush-search`. It owns the writer and its localhost HTTP listener. The CLI
and MCP share its query implementation for direct reads and its request
contract for HTTP. The receiver continues to own push admission and durable
received data.

The process binds `127.0.0.1:<port>` on the indexing host. To serve authorized
remote hosts, publish it through the private tailnet (for example, a Tailscale
Serve HTTPS proxy) and restrict reachable hosts with tailnet ACLs. Publishing
that tailnet route requires operator/owner network approval. Local and remote
HTTP callers use the same constant-time SHA-256 Bearer-token check; remote CLI
and MCP callers connect to the configured tailnet HTTPS endpoint with their
Bearer token.

Create `<state-dir>/bush/search.sqlite3` with mode `0600` in a directory with
mode `0700`. Use WAL mode, restrictive permissions on sidecars, a single
writer, and a bounded `busy_timeout` on connections. Search owns only its
derived database. It never acquires `analytics.lock` or a `sessions-index`
writer lock. Open `--owner-log-db` and any SQLite source using `mode=ro`
or equivalent read-only open flags with ordinary WAL visibility. Open received
and local files read-only and use native source readers for qualified ranges
and sealed copies. Read received transcript logs through
`semon_sessions::sealed::LogFile`; sealed segments may replace ranges in the
original file with holes, so direct reads can return zeroed bytes. Search
neither checkpoints source databases nor repairs or promotes input files.
Copy source data only from authorized, durably available evidence. Search text stays out of analytics and the Hub.

Rebuild the database from retained sources and the current selection policy.
Rebuild discards aggregate search telemetry and derived state. If a source or
qualifying proof is unavailable, report its coverage as unavailable. A rebuild
never modifies the source or claims to cover absent history.

## SQLite contract

Use the workspace's bundled SQLite. Set `journal_mode=WAL` and
`busy_timeout` on the index as appropriate for connection initialization.
The schema below uses ordinary FTS5 content tables so each index contains
exactly the text of the rows assigned to its scope.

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
    source_kind TEXT NOT NULL CHECK (source_kind IN (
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

CREATE VIRTUAL TABLE documents_owner_log_fts USING fts5(
    text, tokenize='unicode61', prefix='2 3'
);
```

Use the document ID as the FTS rowid. In one index transaction, remove any
previous FTS entry, apply the document insert, update, or deletion, write the
entry to its current scope's FTS table, and advance the corresponding indexed
cursor. This applies to privacy changes and tombstones as well as appends.
Retry a failed batch from the last committed cursor. Read results and freshness
in one SQLite read snapshot. Derive opaque source IDs and keys from canonical,
length-delimited source identity tuples. Display paths and file names are
insufficient to identify a native record.

Cursor values are opaque, source-specific positions. For transcripts they
identify a qualified file generation and complete record boundary. For the
owner log they identify the locally observed source and the append watermark.
For messages, memory and KB they identify a committed source snapshot or
revision. If a source changes identity or loses its qualified cursor, reconcile
the affected source against current authorized evidence before claiming coverage.
`received_at_ms` is the receiver-side time of the observed input watermark.
`indexed_at_ms` is that same time for the watermark the index has applied.
For local inputs, use the observation time at which a new complete input became
visible. Times are distinct from document authorship and index wall-clock
completion. Equal cursors have zero lag. During partial replay within a
watermark, retain the last fully applied watermark for freshness reporting.
Missing or incomparable watermarks have unknown lag.

### Scope isolation

FTS5 BM25 uses corpus-wide statistics, including inverse document frequency
and average document length. A shared FTS5 table allows hidden owner-log
documents to change fleet scores and ranking even with a post-match SQL scope
filter. Keep the corpora physically separate and still enforce scope on the
joined document. The fleet branch uses this SQL shape:

```sql
SELECT d.*, bm25(documents_fleet_fts) AS score,
       snippet(documents_fleet_fts, 0, '', '', '…', 24) AS excerpt
FROM documents_fleet_fts
JOIN documents AS d ON d.id = documents_fleet_fts.rowid
WHERE documents_fleet_fts MATCH :match AND d.scope = 'fleet';
```

Only a caller with `search:owner_log` in addition to `search:fleet` can
request the `UNION ALL` with the corresponding owner branch. That branch
uses `documents_owner_log_fts` in the join and every FTS function, and
requires `d.scope = 'owner_log'`. Apply identical bound metadata predicates
to the authorized branches and derive any counts from those same matches.
Order the resulting rows by `score ASC, authored_at_ms DESC, source_key ASC`
and apply the limit. BM25 scores in the union are computed within each
corpus. They support deterministic ranking within the response and have no
cross-corpus calibration. Read aliases from fleet-scoped glossary entries
only. Fleet requests read only fleet freshness and statistics, including
when the same host contributes both scopes.

The implementation regression test must hold fleet rows, aliases, and query
constant and snapshot a fleet-only response with and without hidden
`owner_log` rows. Add hidden matching rows with a rare fleet query term
and nonmatching rows of different lengths, then change and remove those rows.
Use a fleet query with multiple hits and one with no fleet hits. Compare
filtered and unfiltered requests and small limits. Require identical total
matching counts, returned IDs in the same order, snippets byte for byte,
and exact numeric BM25 scores. A query matching only a hidden row must return
zero fleet hits. Repeat through HTTP with a fleet token and verify that an
explicit owner request is refused. An authorized union must return the hidden
fixture while it exists. Check fleet status and freshness with a host found
only in hidden rows and with a host shared across scopes.

## Source extraction

Apply [`semon_push::redact::redact`](../../crates/semon-push/src/redact.rs)
(v1) to every indexed text byte and every source-derived string stored or
returned, including metadata and glossary aliases. Apply it after decoding
and before shortening content so a cut cannot split a secret shape before
redaction. Run it on local unredacted logs and on text decoded from already
redacted pushes. Persist only redacted text and produce snippets exclusively
from it. The existing redactor recognizes known secret shapes. Scope and
filesystem permissions remain the custody controls.

- **Transcripts.** Start with received and local Claude and Codex native inputs
  under `<received-dir>/machines/<machine-id>/` and configured local native
  inputs. Antigravity is deferred because `semon push` does not push those
  transcripts. Read received logs through `semon_sessions::sealed::LogFile`
  so sealed segments are read instead of hole-punched zeroes. Accept repeatable
  `--exclude-machine <id>` values using the materializer's matching
  convention; this lets a host ignore a stale received copy of itself and
  read its live local transcripts. Preserve qualified machine, harness and
  native session identity.
  Use verified received generation and complete-record boundary information
  where available. Reuse the source reader's archive and retained-history
  rules so an active-to-archive move or re-ingest does not multiply hits.
  Map user and assistant text and tool calls to `fleet`. Tool-call documents
  contain the name and at most 500 Unicode characters of arguments after
  removing blobs and applying redaction. Exclude raw tool results and base64
  payloads, including inside selected fields. Form keys from origin, harness,
  native session, and stable event and part identities. When a format has
  no event ID, use the qualified native record and part location. Do not
  merge distinct events merely because the text matches. Preserve true thread
  and repo metadata when available and use a native evidence link or
  source-relative path for provenance.
- **Owner log.** Incrementally poll `owner-log.sqlite3` via
  `--owner-log-db`. Read `owner_log_entries` only. Use `entry_id` as the
  document identity and take text, host, thread, link and authored time from
  the row. Poll new entries by local rowid on the same source generation so
  backfilled older author dates are included. Treat replacement or a
  rewrite that invalidates rowids as a source reconciliation. All admitted
  rows are `owner_log`. The [current store](../../crates/semon-push/src/owner_log_store.rs)
  updates `is_private` and `privacy_updated_at` in place and the
  [current API](../../crates/semon-push/src/owner_log_api.rs) checks a
  separate private-read grant. A rowid cursor alone cannot observe a privacy
  mark. Keep owner-log ingestion disabled until the private-row policy is
  confirmed. Owner-log and agent-memory ingestion remain disabled by default
  until both the `is_private = 1` exclusion default and the privileged-memory
  predicate are confirmed. The proposed owner-log policy admits only
  `is_private = 0`. With that
  policy, reconcile privacy flags for already indexed rows as well as
  importing new rows. Remove excluded rows from FTS. An unmark re-admits
  the row. Admit an owner-log search snapshot only when the read-only source
  connection still reports the file identity and SQLite `data_version`
  observed across the last completed reconciliation. On a change, connection
  reopen, or source failure, owner-inclusive queries fail closed until the
  owner log is reconciled. Fleet queries have no dependency on this check.
- **WB_MSG.** Use the native [footer parser](../../crates/semon-sessions/src/t3_wb_msg.rs)
  to identify stamped messages and strip the sender note and footer. Redact
  the body, then keep its first 500 Unicode characters in `fleet`. Use the
  scope-qualified origin and native message identity so repeat pushes and
  edits upsert one row. Keep the existing
  [`WbMessage`](../../crates/semon-asi/src/projection/t3.rs), which denies
  unknown fields, and `t3-telemetry.json` strictly body-free. Put excerpts in
  the separate body-bearing sidecar
  `machines/<machine-id>/wb-excerpts.jsonl`, keyed by `message_id`, delivered
  through a dedicated push route or body-sidecar push. This preserves the
  analytics and Hub boundary: body text never enters either; metadata
  projections remain separate. Do not add a field to the strict decoder.
  Metadata-only observations produce no search document. Adding this sidecar
  changes the push protocol. Before rollout, the implementation PR must choose
  one concrete transport (dedicated push route or body-sidecar push) and define
  its admission rules, payload size cap, and origin-side redaction for a
  dedicated architecture review gate.
- **Agent memory.** Collect local files read-only through Semon's memory
  source, including local files on the indexing host. BU3 v1 publishes Claude
  Markdown first through the existing whole-file push with `replace: true`
  and `redactor_version: 1`, using `semon_push::redact` and automatic
  `archive/` versioning. Files land under
  `<received-dir>/machines/<machine-id>/memory/claude/<project-slug>/<file>.md`.
  The receiver's append route never deletes retained files. Instead, each
  complete pass writes an atomic
  `machines/<machine-id>/memory/manifest.json` mirroring
  `Facts.codex_rollouts`; it lists live relative paths, SHA-256 digests and
  mtimes. A previously indexed path absent from the latest complete manifest
  is tombstoned in the derived search index while Semon retains raw custody
  and archive bytes. Identify files by origin, harness and normalized
  source-relative path. Record a redacted content digest and redactor version
  for each revision. Apply `--privileged-memory-match` as a deterministic
  configured predicate on origin, harness and normalized relative path.
  Matching files are `owner_log`; other files go to `fleet` only after the
  predicate and source configuration are validated. Scope is neither
  inferred from file content nor promoted by sender labels. On a rule change,
  rebuild the affected scope before serving queries so stale hits cannot
  escape the change. Store `--privileged-memory-match` configuration alongside
  `search-auth.json` in `<config-dir>/bush/search-policy.json` with mode
  `0600`; changing it triggers the scope rebuild before serving queries.
  Exclude `memories_1.sqlite` from raw-byte push because
  its WAL can be captured mid-write. Codex memory is supported only as
  redacted rows exported from a read-only SQLite snapshot to
  `memory/codex/memories.jsonl`; if Codex memory is inactive across hosts,
  defer that export.
- **KB and glossary.** Read an optional `--kb-dir` with existing host
  access. Omission or absence skips this source gracefully. Import Markdown
  entry text and source-relative links with `fleet` scope. An
  `Aliases: short name, other name` line maps those comma-separated
  aliases to the entry's canonical heading. Redact both sides before
  storing them in `glossary_aliases` and refresh alias mappings in the
  same transaction as glossary documents. Expand at query time only.

## MCP search consumer audit

The current `search` tool in `crates/semon-cli/src/main.rs` is an
origin-local body search. Its input object requires `query` and permits
`repo`, `harness`, `part` (`user`, `assistant`, `command`, `tool_output`, or
`error`), inclusive `since` and `until` UTC milliseconds, and `limit` from 1
to 200 (default 20); additional properties are rejected. Its description
identifies the query as FTS5 syntax. Each result contains `body_uid`,
`session_uid`, `turn_uid`, nullable `step_uid`, `part`, nullable millisecond
`ts`, and `snippet: {untrusted_text}`; the envelope contains `hits`,
`truncated`, and `data_notice`. The related `view` tool remains focused
origin-local body access by required full ASI `uid`, with optional `part`.

The evolved MCP `search` input matches the fleet query contract below:
`query` is plain text; optional exact-match filters are `kind`, `host`,
`thread`, and `repo`; `since` is inclusive UTC epoch milliseconds; `limit`
defaults to 10 and ranges from 1 to 50; and `scope` is `fleet` by default or
`fleet_and_owner_log` for authorized callers. `status: true` selects status
instead of a document query. The input disallows unknown properties. Document
results contain ranked hits with `kind`, `host`, nullable `thread`,
`path_or_link`, nullable UTC `date`, redacted `snippet` (maximum 200 Unicode
characters), and numeric `score`, plus total matching rows and per-host
`index_as_of`. Status returns per-host and per-source cursors, state and lag,
plus the aggregate zero-result count. Fleet-only callers cannot request the
owner-log scope.

| Contract | Current MCP `search` | Evolved fleet MCP `search` |
| --- | --- | --- |
| Query | Required FTS5 expression | Plain text; compiled as quoted prefix terms |
| Filters | `repo`, `harness`, `part`, `since`, `until` | `kind`, `host`, `thread`, `repo`, `since`, `limit`, `scope` |
| Limit | 1–200, default 20 | 1–50, default 10 |
| Status | Not available | `status: true`; source cursors and lag |
| Hit fields | `body_uid`, `session_uid`, `turn_uid`, nullable `step_uid`, `part`, nullable `ts`, `snippet: {untrusted_text}` | `kind`, `host`, nullable `thread`, `path_or_link`, nullable UTC `date`, `snippet`, `score` |
| Envelope | `hits`, `truncated`, `data_notice` | `hits`, total matching rows, per-host `index_as_of`; status is a separate response |
| Read companion | `view` by full ASI UID | Preserve `view` unchanged |

The implementation change updates CLI parsing, MCP schema and dispatch
atomically, and updates `crates/semon-cli/tests/asi_surface.rs`,
`crates/semon-cli/tests/agent_surface.rs`,
`crates/semon-sessions/src/model/tests.rs`, and
`docs/design/asi-operator-journey.md` in the same PR. Preserve
`body_query::stream_cards` (`StreamCard`, `collect_stream_cards`) and
`semon query view`; moving stream cards out of `body_query` is allowed if
needed to keep their existing push and session-facts consumers intact.

## Query and access

Treat the input as plain text. Tokenize with the index's `unicode61` rules,
quote each term for FTS5 with doubled embedded quotes, and put `*` outside
the closing quote. For example, `foo` becomes `"foo"*`. Join typed terms
with AND. Expand a matching alias into an OR group for the literal and its
canonical term or phrase, using the same quoting and prefix compilation.
Apply longest matching alias first and expand once without recursion. Bind
the full MATCH expression and all filter values as parameters. Reject empty
or tokenless input and bound input and expansion size. FTS operators in the
input have no syntax authority.

Use the same request and response contract for `semon query search`,
`semon_query_search` in MCP, and HTTP. Support `--kind`, `--host`,
`--thread`, `--repo`, inclusive `--since` in UTC epoch milliseconds,
and `--limit` (default 10, integer range 1–50). Metadata filters use exact
matches and combine with AND. Unknown dates sort last and are excluded
when `--since` is set. Return ranked hits with `kind`, `host`, nullable
`thread`, `path_or_link`, nullable UTC `date`, `snippet`, and numeric
`score`. Truncate the SQLite `snippet()` output to at most 200 Unicode
characters including any ellipsis. Report total matching rows and
`index_as_of` per visible host in the result envelope. Use the oldest
fully indexed input watermark for that host, with unknown freshness when
an expected input has no committed watermark.

`--status` (MCP `status: true`) is an alternative to a text query. It
returns per-host and per-source received and indexed cursors, state, and
lag in seconds, plus an aggregate zero-result count for that query scope.
Lag is the nonnegative difference between the comparable source watermark
times. Count each successful authenticated HTTP document query once and
store only the UTC hour, effective scope, elapsed milliseconds and counters
in `query_stats`. Keep a rolling two-week observation window. Direct
read-only CLI/MCP reads and status requests do not enter service telemetry.
Query strings, credentials, snippets and raw source paths stay out of service
logs and telemetry.

The standalone listener binds `127.0.0.1:<port>` and exposes exactly
`GET /api/search`. Use `?q=...` with optional `kind`, `host`,
`thread`, `repo`, `since`, `limit` and `scope` for document queries.
Use `?status=1` with optional `scope` for status. Reject mixed status
and document parameters, duplicate and unknown parameters, and invalid
filter values. Return JSON with `Cache-Control: no-store`. Keep the
route off the Semon receiver listener and off the Viewer and Hub.

Apply the same HTTP limits locally and through the tailnet proxy. Accept only
`GET`; other methods return `405 Method Not Allowed`, and any request body is
rejected with `400` or `413`. Cap the request target/URI at 4 KiB and the
complete header block at 8 KiB, returning `414 URI Too Long` or
`431 Request Header Fields Too Large` when exceeded. Cap `q` at 512 Unicode characters and
return `400 Bad Request` when it is longer. Apply a bounded per-token-ID
token-bucket limiter (for example, 60 requests per minute with a burst of 20)
and return `429 Too Many Requests` with `Retry-After` when exhausted. Responses
are naturally bounded by `limit <= 50` and snippets of at most 200 Unicode
characters.

Follow the [owner-log multi-token pattern](https://github.com/onsager-ai/semon/pull/905).
Load token IDs, SHA-256 digests and scope lists from
`<config-dir>/bush/search-auth.json` with mode `0600`. Hash the Bearer
token and compare digests in constant time. Reject invalid authentication
before opening a query snapshot, and refuse unauthorized scope requests.
`search:fleet` grants fleet queries and status. Provision distinct read
tokens for fleet-only access and for both grants. The additional
`search:owner_log` grant permits the explicit `scope=fleet_and_owner_log`
request (CLI `--scope fleet_and_owner_log`). Omitted `scope` selects
`fleet`, even with both grants. CLI and
MCP use a configured local index or a configured loopback or tailnet HTTPS
endpoint and Bearer token. Remote caller tokens live in the shared encrypted
store or a mode 0600 config file, never in environment variables or Git. An
HTTP credential or transport error fails the request.
Direct mode is read-only and fleet-only, and requires the operating-system
identity already trusted with the private database. Any identity that can
open the SQLite file can read both corpora through SQLite, so grant other
consumers access through HTTP only. Owner-scoped CLI/MCP queries use HTTP
and the explicit scope selector.

**OS-user custody boundary:** if local consumers on the indexing host run as
the same OS user that owns `<state-dir>/bush/search.sqlite3`, any local process
running as that user can open the SQLite file directly and read both corpora.
With a shared OS user, the `search:fleet` versus `search:owner_log` split is
therefore enforced only over HTTP. This matches the existing local exposure of
`owner-log.sqlite3` and adds no new risk. Remote and other HTTP callers still
see only the scope granted to their token.

## Deployment, verification and rollback

Package `bush-search` through the separate GitHub-hosted
`.github/workflows/release-bush-search.yml` workflow, with path filters for
Bush search crates. Leave
[`release-binary.yml`](../../.github/workflows/release-binary.yml) completely
untouched: its `semon-linux-x86_64` artifact, `deploy_verify.py`, and `/manage`
verification remain independent of search packaging. Include search-specific
smoke checks for the artifact. The search deployment does not depend on the
analytics `--seed-first` cutover. Put index and scope regressions in
[Rust CI](../../.github/workflows/rust.yml).

Run a standalone user systemd service with `Type=notify`,
`WatchdogSec=180s`, `CPUQuota=15%`, `Nice=19` and
`IOSchedulingClass=idle`. Bound each ingestion batch by read bytes with a
configurable `--batch-max-bytes` (default `4 MiB`), and yield briefly between
batches during backfill. Set systemd `IOReadBandwidthMax` and
`IOWriteBandwidthMax` limits so a full-corpus backfill does not compete with
the receiver or materializer. Follow the materializer's
[`thermal.rs`](../../crates/semon-cli/src/thermal.rs) and
[`sd_notify.rs`](../../crates/semon-cli/src/sd_notify.rs)
behavior. Check the configured package-temperature sensor between bounded
batches, pause ingestion at 75 °C or when that sensor is unreadable, and
resume at 65 °C or below. Continue serving committed snapshots while
ingestion is paused. Send readiness when the index and listener can serve
and tie watchdog pings to ingestion progress or a responsive idle or
thermal-pause loop. Report backlog through cursor status.

Verify redaction across source kinds, exclusion of tool outputs and blobs,
deduplication across replay, cursor rollback with a failed batch, memory
replacement and tombstones, privacy updates, and the scope isolation
contract. Measure end-to-end p50 below 200 ms on a fully indexed corpus under
the service CPU quota. Use aggregate latency and zero-result counts during
the two-week window, with confirmed miss reports to evaluate alias coverage.
Before enabling readers, verify the service against representative data and
confirm that backfill and normal operation leave source custody and the
receiver and materializer's writer paths intact.

Pin the binary to an exact release build commit and artifact SHA-256 digest.
Keep the last working digest and unit configuration for rollback. Stop the
search service to disable its route, restore the prior pinned artifact and
configuration, and restart when its index is compatible or a fresh derived
index has been built from authorized sources. Reverting the new CLI to the
paired earlier binary restores its previous search entry point when needed.
The receiver, analytics and native inputs stay in place.

## Decisions for Gate A

- Approve the private tailnet publication route (for example, a Tailscale
  Serve HTTPS proxy) and the tailnet ACL host/tag scope that defines which
  hosts may reach it.
- Choose the custody deployment model. **(a) HTTP-enforced split:** on a
  shared-user indexing host, accept that the two-key split is enforced at the
  HTTP/client layer, with the same local exposure as existing
  `owner-log.sqlite3`; remote and HTTP callers strictly see only their granted
  scope. **(b) Dedicated service user:** run `bush-search` as a dedicated
  system user owning `search.sqlite3` (mode `0600`). This closes local OS-level
  reads only if the upstream `owner-log.sqlite3` source is also moved out of
  the local consumers' OS-user readability.
- Confirm whether `is_private = 1` owner-log entries are excluded even
  with `search:owner_log`. Exclusion is the proposed default.
- Approve the privileged-memory predicate before enabling memory ingestion;
  its configuration lives in `<config-dir>/bush/search-policy.json` (mode
  `0600`) alongside `search-auth.json`, and changes trigger a scope rebuild.
- Decide whether Codex memory is active across hosts; if so, use the
  redacted read-only snapshot export to `memory/codex/memories.jsonl`.
- Assign the loopback port and provision the two search grants through
  the existing credential process.
