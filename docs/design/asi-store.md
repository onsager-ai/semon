# ASI store

**Architecture amendment — owner, 2026-11-14:** [Centralized ASI](asi-centralized.md)
is current for one owner's machines. Selected redacted native logs are mirrored
to durable receiver custody; the receiver indexes/materializes them. The former
origin-only derivation, replica authority transfer and encrypted pull-cache
requirements below are superseded history, not the default. Origins approve
export; receiver reads use local authorization/audit. Preserve native identity,
recorded costs, frozen data and one current format. Stable received namespace and
duplicate accounting remain open in the central contract. [C1/C2/M/I]

Status: accepted architecture/spec for #544 (revised 2026-11-09 for the user's
federation decisions D1–D8 and DuckDB analytics). Implementation and validation
remain delivery work. Direction: [ASI direction](asi-direction.md#architecture).
Governance, read channel, cache and authority: [ASI federation](asi-federation.md).
Method: [ASI methodology §1.1](asi-methodology.md#11-storage-schema). The
query surface is specified in [ASI query](asi-query.md) (#545).
The [published spend snapshots design](published-spend-snapshots.md) proposes
precomputed UTC spend responses over the published ASI store.
The [context alert API design](context-alert-api.md) proposes precomputed UTC
context and compaction reports over the same store.

## Shape

```text
origin (per namespace)                         operator receiver
native logs + archive                         admitted immutable analytics heads
  → SQLite activity, L0, StepFacts            encrypted, bounded typed-page cache
  → body-free analytics projection ─────────▶ DuckDB / SQL; remote view on demand
  → authorized, audited typed view ─────────▶ Viewer
                                                        │
                                                        └─ Hub: analytics only,
                                                           paths HMAC-tokenized
```

The origin is the default producer and authority for its namespace. It retains
raw custody and computes the SQLite activity projection, L0 classifications,
and StepFacts before producing analytics. The receiver imports body-free facts,
including typed names and paths. Queries use the warehouse catalog for
read-time valuation. An explicitly transferred complete replica can use the
receiver as its authoritative producer. Mixed rules
versions within the current format and permanent evidence loss when an origin and its
raw disappear are accepted. A receiver may hold an explicitly opted-in raw replica;
that is custody, not the default analytics path. The supported mirror and #572
custody contracts remain in force.

A namespace-wide authority transfer to a replica requires complete admitted source
cohorts and preserves unaffected facts and categorical labels. If a machine has
both replicated and pull-only sources, its origin retains authority for the whole
namespace. A cache is never an archive. Every multi-source derivative, including
labels and coverage, must satisfy the intersection of all contributor policies; a
permissive source cannot export another source's contribution or make a fragment
appear complete.

| Data | Location | Rebuildable from | Engine |
| --- | --- | --- | --- |
| Raw | Origin native logs plus `archive/`; optional approved replica | — (custody) | Files |
| Index | Origin `sessions-index.sqlite3`, one per namespace | Available raw | SQLite |
| Analytics | Origin projections and receiver admitted immutable Parquet heads | Origin index when available; imported frozen heads may be sole facts | DuckDB (read) |
| Durable | Author-owned `asi-durable.sqlite3` | — (custody) | SQLite |
| Remote view cache | Receiver encrypted typed pages, bounded and expiring | An authorized online origin | Encrypted cache |

## Identity

Identity stays native. Rows are never keyed by ordinals, generations or row
IDs, so labels survive every rebuild.

The origin adapter derives a session UID from configured machine namespace,
native harness and the exact native session ID. A Catalog key is only a
source-local disambiguator and must not replace that ID during a harness collision;
recorded native parent links use the same identity rule.

The origin adapter exports `parent_method = native` only for resolved native
Catalog parentage (`parent_source` absent). Catalog's observed `ancestry`,
`environment` (`SEMON_PARENT`) and `marker` (`Semon-Parent` in prompt text) links
set `parent_source` only when they establish or replace the parent. Agreement
with an existing native parent leaves native provenance intact; a marker-only
Codex spawn still records `marker`. These observed links are not native lineage.
They also do not establish the workspace-and-time inference described by
`workspace`. The current ASI methods cannot represent
these sources, so the adapter omits their parent UID and uses `none`; it treats
unknown source values the same way. An absent parent also uses `none`.
Only native parentage promotes a `codex-run` to worker; otherwise it remains
solo. A native `subagent` kind independently establishes worker status.

- **Namespace.** Each machine's sources use its configured machine name. A
  receiver binds each push token to the token's name, refuses a token named
  after itself, and reserves `local`.
- **Encoding.** A UID is a sequence of percent-encoded components joined by
  `/`. RFC 3986 unreserved characters stay as they are, and every other byte
  becomes uppercase `%XX`. The adapter and namespace reconciliation use the
  same component encoder owned by `semon-asi`.
- **Keys.**

  | Key | Components |
  | --- | --- |
  | `session_uid` | `{namespace}/{harness}/{native_session_id}` |
  | `turn_uid` | `{session_uid}/t/{id}`, where `id` is the Codex `turn_id`, the Claude initiating record `uuid` (or the step's native `message.id` when no initiating UUID is recorded), the handoff ID, or else a record anchor |
  | `step_uid` | `{session_uid}/s/claude/{message_id}` or `{session_uid}/s/codex/{thread}/{session}/{turn}/{response}` (`ActivityStepId`) |
  | `compaction_uid` | `{session_uid}/c/{id}`, where `id` is the native record ID or else a record anchor |

- **Record anchor.** `@{source}:{n}`, where `source` is the native log's file
  stem (which matches `^[A-Za-z0-9._\-]{1,128}$`) and `n` is the record's
  ordinal within that log. It is independent of paths, keys and how logs
  interleave, and stable while the log's prefix is unchanged. Native IDs are
  preferred. The existing persisted Claude `ActivityStepId` supplies the native
  message ID without changing the Event Index format. Same-stem contributors
  cannot use the fallback to distinguish their records; no physical path or
  byte offset may enter the anchor.

  If a step or compaction has neither a usable native ID nor an unambiguous
  record anchor, the origin input returns `SessionChange::Pending` for that
  whole session generation. Consumers retain prior facts; the input emits no
  `SourceRestored` for that session and still admits other eligible sessions in
  the batch. This is an admission limitation, not a source-missing observation
  or a removal. A later publication with representable evidence can be admitted.
  Invalid persisted data and database errors still fail the read.

- **Repeated compaction identity.** Copied contributors can carry the same
  native compaction ID. Compatible timestamps and associated step UIDs collapse
  to one fact, retaining first occurrence in persisted ordinal order. Missing
  values are unknown and merge with known values in either contributor order.
  Two different known timestamps or step UIDs make the whole session generation
  `Pending`, with the same retention and batch isolation as an unrepresentable
  anchor. Physical compaction rows must still match the header's declared count
  and contiguous ordinals before deduplication; missing rows fail integrity.

## Raw

Raw remains at the origin under native custody. The standalone archiver keeps
an append-only zstd copy of each native log under `archive/`, admitting only the
prefix index has consumed. A rewrite starts a new chain and preserves the old
one; index can read archived sources when native logs are gone. Existing origin
retention is unchanged: indefinite by default, with optional
`archive.retention_days`; native logs are never deleted by this design. This
contract is carried by explicit maintenance, `semon archive prune
--retention-days N [--cache PATH]`, with no configuration file or background
deleter. Omitting the flag deletes nothing and reports indefinite retention.
Age is immutable chain admission time, not file modification time; only chains
strictly older than the window and without an exact chain dependency may retire.
`archive/clock.json` records the highest admission or successful prune time.
Admission clamps its timestamp to that durable high-water mark. Retention fails
closed with an error and deletes nothing when the wall clock is behind the mark;
a successful prune advances the mark only after completing its work. A clock
already behind before the very first admission cannot be detected; that residual
risk is accepted.
The native source binding, index retention markers and seal custody certificates
protect their named chain regardless of age. Custody registers each dependency
before publishing its external marker; interrupted publication may over-retain
bytes. Retiring a marker does not automatically release that custody reference.

Standalone manifests bind the exact chain to the configured native root,
allowlisted relative path, native ID, consumed-prefix ledger and observed Claude
sidecar metadata. Missing-source discovery uses only bindings under the current
configured roots; present native files retain precedence. Rebuilds verify the
chain and consumed prefix, replay the same native parser and preserve the
original ledger instead of assigning a temporary file's physical witness.
Unconsumed suffixes are not archived or promoted to complete source custody.
The current manifest requires admission times and dependency metadata; unsupported
old manifests are refused without converting or deleting their bytes.

An opt-in replica follows supported mirror and #572 custody, including preserving
replaced bytes and redaction provenance. Before acknowledging `replace`, preserve
the logical bytes (plain or read through `sealed`) in an immutable verified chain
`archive/{archive_source_id}/{chain_id}.zst` with atomic manifest publication.
Seal retirement never deletes bytes without verified chain custody. Mirror `Append`
requires `redactor_version`; each chain retains it and its redacted-byte digest.
Replica enrollment records retention explicitly; neither federation nor cache expiry
deletes existing custody. Replica custody does not itself transfer producer authority.
Replica reads still require online origin authorization and audit; no offline grants.

## Index

Index is the authoritative producer's ingest index/activity projection, normally
at the origin, or at the receiver after an explicit complete-namespace replica
transfer. It runs per namespace and supplies:

- **`StepFacts`** (#556, owned by the session activity lane): turn ID, tool
  calls (tool, target path, command tag, ok, exit code, tool time), model time,
  the full `BillingUsage` inputs and usage ownership (exclusive or copied).
  These are facts only; the L0 rules stay with that lane.
- **Change log.** `silver_change(seq, session_key, kind)`, where `kind` is
  `changed` or `removed`. A row is written in the same transaction that makes a
  session's derived state query-ready: activity publication, a `StepFacts`
  change, or a rewrite or removal. Ingest commits that are not yet query-ready
  write nothing. `seq` is monotonic within an index **incarnation**, a random
  ID created whenever the index is created or rebuilt. The analytics writer reads the changes
  and the session rows in one SQLite read transaction. A new incarnation
  makes the analytics writer re-read that namespace in full.
- **Repository identity.** Sender facts gain, per repository root, a
  sanitized `repo_id`, or `unknown` (see [Analytics model](#analytics-model)). This
  changes the supported mirror facts contract directly. Index persists the typed
  identity in `silver_session_state.repo_id` alongside its analytics digest, in the
  same transaction as publication and `silver_change`. It remains available when
  sources disappear; local remotes remain class `path` and are not display
  metadata. D7 permits those typed paths in receiver analytics, not in arbitrary
  display fields. Repository dependencies use the effective native working
  directory, including a subagent sidecar's `worktreePath`.
- **Bodies for FTS5** (#567): `body` and its external-content `body_fts` live only
  in the origin-local index. These rows and FTS postings contain private native
  message/tool text and have the same custody as native logs; they never enter
  analytics or the Hub. Metadata tables remain free of message/tool content.
  Stored UID columns are namespace-relative (beginning
  with `{harness}/{native_session_id}`); search/view prefix the validated
  `analytics-namespace` at read time and accept full UIDs. Namespace creation uses
  only the explicit [producer initializer](asi-producer-lifecycle.md); read paths
  never initialize. `body_source` records source ownership for transactional
  append and rewrite cleanup. Content-derived body UIDs stay in origin-local
  storage and reads. Index recovery establishes source availability and custody
  before rebuilding an unsupported Index and preserves the original.
  See [ASI query](asi-query.md#search).

## Analytics model

Kimball facts at explicit grains, plus conformed dimensions. Columns are
typed, timestamps are UTC milliseconds, and enums are closed sets. Every
column declares a class: `key`, `enum`, `number`, `time`, `name`, `path` or
`body`. The class drives the Hub export and the query reference. Analytics has no
`body` columns.

| Fact | Grain | Main columns |
| --- | --- | --- |
| `fact_step` | One model invocation | step, turn and session keys; `model`, `repo_key`, `date_key`; billing inputs; `usage_owner` (`exclusive`, `copied`); `context_tokens`, `context_band`; `model_ms`, `tool_ms`; native provider, normalized model alias and billing evidence digest; `activity`, `waste_kind`, `trigger`, `ok` |
| `fact_tool_call` | One tool call | `step_uid`, `ord`, `tool_key`, `target_path` (class `path`), `command_tag`, `ok`, `exit_code`, `tool_ms` |
| `fact_turn` | One turn | `initiator`, `started_at`, `ended_at`, step count |
| `fact_compaction` | One compaction | `step_uid` (nullable), `ts` |
| `fact_label` | One label assertion | Target UID, field, value, labeller, taxonomy version, confidence, `created_at` (exported from the durable file; no free text) |

| Dimension | Notes |
| --- | --- |
| `dim_machine`, `dim_harness`, `dim_tool`, `dim_date` | Conformed and small |
| `dim_session` | Lineage, repo, status, time bounds, reported USD, coverage and transform and rules versions |
| `dim_repo` | `repo_id` and a display name. `repo_id` is the `origin` remote with credentials, scheme and `.git` removed and the host lowercased, keeping non-default ports (`github.com/onsager-ai/semon`). A local-path or `file:` remote is classed `path`, and no remote gives `unknown`. `repo_path` is the path identity its local key is bound to, identical across checkouts sharing that identity; remote and shared `unknown` keys carry no machine-local path. |
| `dim_model` | Immutable model identity: model, provider. Historical attributes can become SCD2 when they are needed. |
| `dim_price` | SCD2 by price version: provider, model, `rate_kind`, `tier`, `threshold_tokens`, `usd_per_unit`, `valid_from`, `valid_to`, `learned_at` |

The catalog stores a single active version. For each provider and model,
publication aligns the intervals of all rate kinds at their shared change
points. A rate interval includes its start and excludes its end. The root
manifest selects the catalog through `active_price_version`. A query opens
the manifest once and reads that version with the named fact files.

`dim_price_override` stores local custody valuations keyed by step UID and
the SHA-256 of the step's billing evidence. A verified override supplies a
valuation when catalog rates are unavailable, the evidence matches and
`cache_unknown` is false.

`step_coverage` is `response` when `fact_step` rows are available and `none`
otherwise. `usage_coverage` records complete response usage (`response`),
complete cumulative usage (`snapshot`), incomplete usage (`partial`), or absent
usage (`none`). Copilot coverage comes from the latest committed shutdown in
the admitted native session, including incomplete shutdowns and measured zero.
The count of published response steps is zero without response evidence, and
response token, estimated spend and model-time aggregates are null.

The native activity derivation supplies steps, activity labels, context,
and StepFacts from one admitted SQLite snapshot. The analytics facts carry
billing inputs such as cache-write durations, web-search requests, speed
and service tier. The warehouse derives USD when DuckDB reads those facts.

`v_step_cost` reports list, exact, proxy and custody estimates. The proxy
column includes gateway estimates and the 50/50 valuation of input with an
unknown cache split. `v_turn_cost` prices qualified managed Antigravity
turns using the inclusive usage counters. `v_transcript_step_cost` prices
native transcript observations at their own grain. `v_session_cost` and
`cost_by_day` sum exclusive usage. The `fact_session` view supplies the
session aggregate from live steps, session coverage, and the active
catalog. `reported_usd` retains the amount the source reported. Missing
estimates remain null.

Joining steps to tool calls repeats step measures once per call.
`step_failure` aggregates tools to step grain before the join.
`lane_session` exposes lineage, and `current_label` selects the latest
assertion per target and field, with human adjudication taking precedence.
See the [generated schema reference](../reference/asi-schema.md).

## Generations, publication and versions

Analytics is published as immutable files, plus a map of which file holds each
session's current rows. This is the merge-on-read pattern used by lakehouse
tables.

- **Writer.** An explicitly invoked local materializer takes `analytics.lock` and
  becomes the authoritative producer store's single writer. Other processes only
  read.
  The local `semon-sessions` writer service is an explicit lifecycle primitive.
  `semon analytics materialize` enables publication after the library's explicit
  `semon_sessions::analytics::initialize` call. Viewer, MCP, push and receive do
  not initialize. Initialization
  installs a private versioned JSON `analytics-namespace` containing the random
  `origin-` namespace and independent `producer-` origin incarnation in one durable
  step, and creates a current empty native index through its cold initializer.
  Later calls reuse all three IDs and preserve published bytes. The first actual
  publication records the origin incarnation in the manifest; initialization alone
  writes no manifest, live map, checkpoint or label revision. See the
  [producer lifecycle](asi-producer-lifecycle.md). If the state directory is deleted, the
  next explicit initialization has new session
  UIDs and no automatic reconciliation.
  Rename or transfer is a later explicit operator workflow. The writer opens a
  separate read-only index connection per cycle, and its store-root helper uses
  `<index parent>/analytics-store`, never a path inside the SQLite index file.
  A present store with a missing namespace file refuses instead of silently
  forking those identities.
  The CLI checks namespace validity and missing-file/store ambiguity read-only
  before opening the store, so refusal preserves crash leftovers. It validates
  an existing index read-only, then acquires writer ownership before recovery,
  namespace creation or writable refresh, and drains stale rules through the
  native Catalog/activity producer's bounded repair rounds before publishing,
  with strict opening and no recovery fallback. Viewer only observes that
  qualification; it does not start origin refresh or replacement publication.
  Namespace loading refuses symlinks and non-regular files and reads at most the
  expected length plus one. The index path must be the user's own trusted state
  file. Analytics input opens refuse symlinks with SQLite NOFOLLOW; regular-file
  replacement by the same user is outside this boundary, since that user can
  already edit the state files. Each waiter owns a request generation and outcome;
  success requires that generation's complete input publication and final
  compaction, never a partial chunk, intermediate Idle or manifest reload.
  SIGINT/SIGTERM cancels a CLI watch wait, joins the writer and exits cleanly.
  Watch exits with an error on refresh/publication failure.
  A busy lock is observable as a no-writer state; unsupported input latches a refusal
  without changing the index or a checkpoint, until a later notification retries.
  Store refusals also latch until a new notification; each refusal consumes only
  the initiating notification generation retained across its entire recovery
  chain, preserving notifications received during backoff or a later chunk.
  A new chain owns generations `(consumed, captured]`, capturing the earliest
  unsettled waiter above `consumed`; only notification-only work coalesces to
  the latest notification. Two waiters queued before selection therefore have
  separate chains, failure budgets and successful publications as well.
  Successful chunks advance the scheduling watermark `consumed` through the
  captured generation while deferring request settlement until final compaction.
  This watermark does not end the chain or reset its counters.
  Notification counters saturate at u64::MAX, an unreachable process-lifetime
  bound of more than 1.8e19 requests; settlement at exhaustion is unspecified.
- **Local custody.** The generated Parquet can contain typed local-path
  fields. It remains local-only. `semon analytics export DESTINATION` is an
  explicit, verified local custody bundle rather than materialization: it copies
  the namespace, manifest, live map and manifest-named immutable Parquet files,
  records SHA-256 size/digest evidence in an `export.json` receipt written last,
  and verifies the completed bundle. It takes the existing writer lock shared
  and non-blocking without creating it or running recovery, so a writer-held
  lock refuses rather than producing a torn snapshot. It refuses unsafe or
  symlinked destinations, a destination inside the source store, and all
  missing/foreign/unsupported/ambiguous source state. Export and reset prove
  local ownership by requiring every live UID to carry the confirmed namespace.
  `semon analytics reset` is never automatic. It requires exact namespace
  confirmation, exclusive non-blocking writer ownership and exactly one verified
  current export or an explicit `--without-export` waiver for possible loss of
  imported/frozen facts. A verified export must remain outside the store and
  match the current manifest, live map, namespace and referenced files by size
  and SHA-256 under that lock. Reset deletes the manifest before other
  analytics-store entries but retains the lock inode, never touches native logs,
  archive or Event Index, and retains the namespace unless `--new-namespace`
  removes it while the writer lock is held. A retained namespace makes the next
  materialization preserve UIDs; removing it deliberately creates fresh identities
  without reconciliation.
- **Cycle.** The caller selects an interval (2 s by default) and an input
  budget. `publish_cycle` commits one bounded chunk when there are changes and
  returns the current generation and completion flag. The caller may
  drain further chunks immediately, yield between them, or stop and resume at
  the next tick; 2 s is neither a transaction deadline nor a promise to finish a
  cold inventory in one cycle. The existing local writer selects its budget via
  `AnalyticsWriterConfig.input_budget` and schedules each incomplete chunk at the
  next interval without requiring another external notification. The explicit CLI
  accepts positive `--batch-sessions` and `--batch-steps` limits up to
  `min(usize::MAX, i64::MAX)`, validated before opening or creating state. One-shot
  materialization uses zero spacing between chunks and exits after the first
  fresh drain and its final bounded compaction; watch uses a minimum spacing
  of 2 s between chunk attempts. If a silver journal chain inherits a persisted
  unfinished replay endpoint, it first finishes that replay and compaction, then runs one
  fresh drain whose endpoint is captured after the request registered. Completing
  the inherited endpoint alone never settles the new request. The adapter owns
  checkpoint inspection; semon-asi still treats checkpoints as opaque.
  A continuously advancing source cannot extend that drain's captured replay
  endpoint. Later writes require another request. Cancellation stops the wait;
  joining stops future chunks, preserving the last published checkpoint.
  Recompute touched sessions **whole**: a following step can change an earlier
  step's duration, and a late record can change older rows. No session is split
  to meet a budget; CI measures the cost of the exceptional oversize session.
  - Event tables route each row by its UTC event date. Null or out-of-range
    timestamps use `dt=unknown`. The writer hashes the complete event slice
    for each touched session and date. Matching slices retain their files and
    generations. Changed slices write to `analytics/{table}/dt={dt}/g{generation}.parquet`.
  - `dim_session` and private provenance share the session date. The writer
    uses the session's start date or its earliest dated event, with `unknown`
    for sessions without either. A session
    move or removal clears its old date entries. Other dimensions merge only
    on publication cycles that supply new observations for them.
  - Each changed date gets `live/dt={dt}/g{generation}.parquet` with
    `session_uid`, the event generation `_gen`, `session_gen`, and
    `event_sha256`. The event and session generations advance independently.
    The root manifest names one versioned `manifests/dt={dt}/v{version}.json`
    and live map per date, plus files that resolve independently of the session
    live map. It pins the opaque input
    checkpoints, the durable revision, and machine identities along with the
    files. A publication fsyncs its files before atomically replacing the root
    manifest, then fsyncs the directory.
  - `semon analytics migrate-v9-to-v10 --from V9_STORE --to V10_STORE` seeds
    an empty sibling store directly from v9 Parquet. It processes the newest
    dates first, preserves native input positions, and backs up durable
    labels. It moves v9 session coverage to `dim_session` and selects the
    current normalized rate history as the initial catalog. The optional
    `--custody-v5` bundle supplies `dim_price_override`. Use `--namespace`
    to identify its producer when the source has multiple origins.
  - `semon analytics publish-prices [--cache PATH] [--lock-wait-secs SECS]`
    publishes the normalized cache from `$XDG_STATE_HOME/semon/models-dev-rate-history.json`.
    It writes a catalog Parquet file and replaces the root manifest. Materialize
    synchronizes the active catalog on startup. Watch mode picks up changes
    to the cache independently of session publication.
  - Spend and completeness use two derived files in the same v10 snapshot.
    `agg_usage_daily` stores billing quantities by UTC date and pricing
    selector. `agg_activity_daily` stores activity and source-observation
    maxima by date, machine, harness and provider. A publish refreshes dates
    whose live maps or session labels change and carries forward clean rows.
    Compaction keeps the live map generation and needs no rollup refresh.
    `semon analytics refresh-rollups [--cache PATH]` backfills a v10 store
    directly from its current Parquet facts. Materialization and v9 migration
    also populate the derived files.
  - Task attribution reads `agg_task_usage`, with one live-resolved Parquet
    file per UTC attribution date. The projection embeds native session
    linkage and exact token quantities and timestamps. Tasks match host,
    thread family and inclusive millisecond windows before resolving the
    active catalog. Managed turns use start time for attribution and end
    time for pricing when available. Ineligible managed turns still count
    toward attribution coverage. Publish and refresh-rollups populate
    changed or missing date files from Parquet, and v9 migration builds them
    in the destination. A catalog-only publish leaves these files in place.
    Custody replacement refreshes dates whose overrides change. The
    projection contains conditional custody prices and cannot cross the
    Receiver or Hub export boundary.
  - The active price catalog records sub-day interval dates and prompt
    thresholds in the manifest. Spend reads exact facts on those interval
    dates, on dates with buckets that lack a current threshold, and on dates
    crossed by a report window. Normal catalog publication leaves both daily
    files in place. Publishing with `--custody-bundle` atomically replaces
    custody prices and refreshes the affected usage dates. The active catalog
    takes precedence over custody wherever it can price the usage.
  - The local service coalesces catalog-publication notifications. Operational
    classification covers direct store I/O, Parquet `External` I/O, and SQLite
    busy/locked/I/O/full/cannot-open errors. These retry with bounded exponential
    backoff, with at most three operational failures per active chain before
    visible refusal carrying the last error (1s/2s backoffs plus publication
    spacing). One publication chain includes any required Open, Reload and
    compaction recovery operations. Success of a barrier, chunk or intermediate
    compaction preserves its attempt and failure counts. The bound is cumulative
    over that chain, not reset by a successful operation within it.
    Periodic retirement uses an independent maintenance chain and budget. It
    suspends the publication Chain whole, then restores it on completion.
    Retirement retries can extend the overall request wait. Once maintenance
    finishes, publication keeps its own counters and continues even if
    retirement failed.
    All identity, kind, attempt/failure counters, endpoint origin, operation and
    completion state live in a Chain record. Success after final fresh-drain
    compaction, terminal refusal, NoWriter, owning-waiter cancellation and shutdown
    drop the appropriate record; the next chain starts at 0/0. NoWriter retains
    only a 30 s scheduling cooldown. A refused/cancelled operation can retain a
    required recovery barrier, but no request identity or counters.
    Cancellation retains only a pending manifest reload after a store error;
    clean pending work leaves retirement enabled without another notification.
    Parquet page-read I/O can surface as an Arrow error after losing its typed
    I/O source; it latches Refused like structural errors. A store error requires
    manifest reload before its operation resumes, since a rename may already be
    visible. Reload success preserves the chain's counters. Every publication
    attempt advances the minimum-spacing deadline, including a rename-visible
    error. Cancellation during I/O lets that operation finish, then drops the
    owning chain before selecting another operation; shutdown schedules no work.
    Writer targets record the transform and activity rules versions. Untouched
    sessions retain the versions of their admitted generation.

The writer's pure transition table is the authority for chain ownership:

| Event | Active/suspended record | Outcome |
| --- | --- | --- |
| Capture | Create earliest-waiter chain at 0/0; an active chain keeps its capture | No settlement |
| Open or Reload success | Same publication record and counters, next operation | No settlement |
| Chunk success | Same record, record completion, select compaction or one-shot retirement | Advance `consumed`, defer settlement |
| Intermediate compaction success | Same record, next chunk | No settlement |
| Inherited drain compaction success | Same record, require a fresh drain | No settlement |
| Final fresh drain compaction success | Drop publication record | Settle its captured generation Idle |
| Operational failure | Increment active record only; retry at 1s/2s | Third failure drops record and refuses its generation |
| Structural refusal | Drop active and any suspended record | Refuse captured generation |
| NoWriter | Drop record; retain 30 s cooldown only | Settle captured generation NoWriter |
| Retirement interrupt | Suspend whole publication record; create maintenance record at 0/0 | No settlement |
| Retirement success | Drop maintenance record; restore whole suspended record | No settlement |
| Terminal maintenance retirement failure | Drop maintenance record; restore whole suspended record | Report the maintenance error and leave publication pending |
| Owning waiter cancellation | Drop active and suspended records; retain needed recovery barrier | Withdraw its demand |
| Shutdown | Drop active and suspended records | Stop without scheduling another operation |
| Later request arrival | Active record unchanged | Later generation remains pending |

- **Local publication provenance (#593 slice 1).** Each touched session supplies
  exactly one typed custody record in immutable
  `provenance/dt={dt}/g{generation}.parquet`, keyed by date, session UID, and
  the session generation. The partition manifest lists its size, row count, decoded
  size and generation range alongside facts. It is written and synced before the
  same atomic manifest rename and uses the same live map. Keeping the cohort once
  per session avoids duplicating source vectors in every fact row and lets the
  existing bounded compactor filter dead records while preserving live `_gen`.
  Compaction and delayed retirement use the ordinary immutable-file contract;
  recovery discards uncommitted provenance files just like fact files. Before
  opening or reloading a writer snapshot, validate every referenced provenance
  file's size and row count and require exactly one matching record for every
  live session generation. Validation streams only UID/generation columns, with
  one batch plus O(live sessions) keys in memory; work is O(referenced provenance
  rows), including dead rows awaiting compaction, without decoding source vectors.
  Corruption refuses with preserve/export guidance before recovery deletes files
  or the writer adopts the snapshot. Historical dead records remain legitimate
  immutable history until compaction; they never satisfy a live generation binding.
  The record retains the complete admitted source generation and ordered cohort
  (`native_id`, local path, consumed offset and prefix SHA-256), activity generation,
  producer package and parser versions, index incarnation when known, recorded
  transform, rules and taxonomy versions and coverage, and the injected-clock
  analytics projection time. SQLite does not record a computation timestamp, so
  that field stays unknown; event timestamps are never substituted. Index
  incarnation identifies input continuity, not an authenticated publisher.
  `Pending`, source loss and restoration never rewrite the record from today's
  Catalog. A complete admitted replacement changes facts and provenance together;
  explicit session removal makes both dead. Restart retains the same binding.
  This artifact contains local paths and is local-only: it is absent from
  `schema::TABLES`, generated SQL schema reference, SQL AST allowlist and the query
  worker's allowed file paths. It has no analytics egress serializer. The federation receiver projection,
  opaque egress handles and publication objects were retired by owner decision on
  2026-11-16. Existing private handle files are left untouched.
  Explicit operator custody export includes and hashes it, verifies its one-to-one
  live binding, and compares it before guarded reset. Reset removes it with the
  analytics store; coverage reads the live `dim_session` rows.
  ASI schema version 6 adds [managed Antigravity](antigravity-usage-pilot.md)
  session, run and provider-turn metadata. Its provenance witnesses the admitted
  metadata snapshot rather than a byte prefix of the source databases.
  ASI schema version 9 includes [T3 telemetry](../reference/asi-schema.md#dim_t3_source)
  and origin-local [T3 thread metadata](../reference/asi-schema.md#dim_t3_thread).
  It also adds [Copilot coverage](../copilot-cli.md) to the common session facts.
  Run `semon analytics materialize --t3-db PATH` on the machine that owns
  the T3 SQLite database. Each read-only snapshot replaces that machine's
  changed files. The source dimension uses one file per machine, including
  machines with no observations. Threads use their creation date, runs their
  request date, waits their issue date, and interactions their hour's date.
  All dates are UTC. File names carry the machine key's digest, date and
  normalized row digest. The root manifest lists every active file and retains
  file identities for slices with the same rows. SQL reads the existing columns
  across those files.
  On materialize or `semon analytics refresh-rollups`, the writer converts
  existing v10 flat T3 files from their published rows and atomically publishes
  the replacement manifest. The superseded files follow ordinary retirement.
  Hourly facts roll up by `machine_key` and `date_key`. See the
  [factory digest SQL](../reference/factory-metrics-sql.md) for lane and Worker
  metrics. The managed Antigravity flags select
  the separate Antigravity materialization mode.
  The normal reader and writer require the current schema. Use the explicit
  migration command for v9. Preserve any other unsupported store intact and use
  its matching binary to export custody before rebuilding from admitted sources.
- **Reading.** Partitioned views match the session UID and the applicable
  generation within the same `dt`. DuckDB reads `dt` as text for both the fact
  and live-map Parquet scans, including `unknown`. A date filter can prune
  whole files on both sides of the join.
- **Compaction.** The writer groups files by table and date. More than 16
  level-0 files or more than 30% dead rows in a level-1 file makes it eligible.
  An older dated partition can also merge multiple files. Level-1 output
  preserves row generations and sorts by namespace and time. Received session
  passes use this lower threshold when they publish a batch or run in watch
  mode. Idle received one-shots still use the ordinary maintenance thresholds.
  CLI maintenance selects and writes staged output without the analytics writer
  lock, then checks the partition version under the lock before installing it.
  A concurrent publication of that date defers the installation to a later pass.
- **Retirement.** A file leaves the store 10 minutes after the first
  published generation that no longer names it. Queries hold a snapshot for at
  most their deadline plus fetch time, well under that. Watch mode schedules
  retirement every ten minutes, and failures in scheduled retirement leave
  publication requests pending. Compaction recovery also tries retirement
  before retrying. One-shot materialization retires due files before compaction
  and reports retirement errors to the caller.
  Due retirement can precede a publication waiting for its interval, preserving
  publication demand and its retry count. Reload, refusal and retry deadlines
  remain barriers; waiting uses the earliest eligible deadline.
- **Full refresh.** The same pure projection rebuilds origin analytics from an
  available admitted index. CI compares incremental and full-refresh live rows.
  Imported frozen heads may be the only surviving facts and are not assumed
  rebuildable from a receiver index.
- **Versions and missing sources.** Transform or rules changes refresh the
  admitted projection through the native input drain. A pending session
  retains its previous complete facts until a replacement is admitted.
  Coverage reports the versions on the live session dimension and the
  manifest's active price version. A missing source retains
  its complete facts and is marked `source_missing`. In particular, the
  multi-source gap #582
  must not replace a complete generation with a fragment. Re-derive at the origin
  when raw returns. A format mismatch refuses exactly; preserve or export frozen
  facts and custody, with no automatic reset or multi-version exception.
  A missing activity row or a stored witness that no longer matches the current
  Catalog source cohort is not retried by rules repair; source change re-derives
  it, while unsupported incomplete state stays Pending with prior facts retained.
- **Namespace reconciliation.** Only the final inventory chunk carries
  `ReplaceNamespace { session_uids }`. This set contains the complete current
  namespace inventory, independently of the sessions admitted in that chunk.
  Every already-live session UID with that exact encoded namespace component
  followed by `/` absent from the set is marked `source_missing`, retaining its
  rows and recorded versions; other namespaces are untouched. Partial inventory
  chunks never infer absence. A later `SourceRestored` clears the marker.
- **Federated publication.** #555's immutable objects, `expected_parent` and
  namespace claim epochs publish complete admitted heads. Receiver imports carry
  per-origin heads and source, activity and transcript generations separately;
  they do not resurrect the old #561 rows wire. Publication and namespace transfer
  preserve the prior complete head until an eligible replacement is committed.
- **Partial-source retention.** If a current multi-source session loses any
  `(path, native_id)` identity from its last complete activity witness, the index
  retains that complete activity generation, source witness and versions. It
  exposes `source_missing` independently from current Catalog source membership
  and emits `changed` in the same publication transaction. It never publishes a
  fragment from the surviving sources. An exact return to the retained source
  generation reuses its complete activity; a changed generation clears the
  missing state only after a complete activity publication contains every
  previously witnessed identity and stores the full source vector.

### Resumable admitted input

`AnalyticsInput::read_admitted(checkpoint, budget)` returns one `AdmittedBatch`:
namespace, opaque next checkpoint, ordered whole-session changes, reconciliation,
and `complete`. `InputBudget` limits selected inventory sessions or incremental
journal entries, and admitted steps; defaults are 64 sessions/entries and 8,192
steps. Both limits must be positive. Multiple entries for one session in an
incremental journal page collapse to its last entry, ordered by that sequence. A first session exceeding
the step limit is returned whole, alone; otherwise the next session is deferred
without advancing past its entry. `Pending`, `SourceMissing`, `SourceRestored`
and `Removed` retain their existing admission and custody meanings.

The warehouse adapter takes a SQLite read snapshot for a drain. A full sweep
pages by descending warehouse source key under a fixed ceiling. Its final page
reconciles against the full current UID inventory. A committed withdrawal or
replacement invalidates the old sweep or delta so that reconciliation can mark
missing sources while retaining their admitted facts.

After inventory, the warehouse resumes from the last covered revision. It
selects current owners affected by newer committed prefixes or metadata
amendments, including lineage, shared Claude usage and native parent links.
Partial batches persist the base revision, fixed endpoint and last visited
owner. Revisions beyond that endpoint belong to the next drain. A change to
the Index incarnation, cache receipts, pricing inputs or publication targets
requires a new full sweep. A matching checkpoint at the current revision
returns no session changes and reuses the published generation if the durable
label outbox is also unchanged.

For a cold read or changed incarnation the silver journal adapter captures the current
maximum journal sequence **S** and maximum current inventory key **K**. It pages
current Catalog union retained activity keys in binary key order, through K,
using an exclusive last-key cursor. Each page reads the current complete evidence
for its selected sessions in that page's transaction. Metadata-only Catalog rows
are visited as `Pending`, even when they have never had admitted activity and
therefore have no silver journal entry. No page allocates all Catalog keys or all
changes since a checkpoint. A disappearing key need not be visited: only the
final page queries the complete current UID set (current Catalog union retained
activity identities). That page emits `ReplaceNamespace` and changes the
checkpoint to replay after S, with endpoint **E** equal to the journal maximum
in that final inventory transaction. The UID set is independent of the key bound
K: it includes identities first added while inventory was running.

Chunks use separate read transactions. Every changed identity after S through E
is replayed as incremental whole-session replacement or an explicit `Removed`; this
includes new keys, late records, availability changes and removals during the
inventory. `complete` is true when the returned cursor reaches E. Thus the final
inventory chunk can carry reconciliation while still reporting incomplete,
requiring bounded replay from S through E. A new incremental drain captures E
in its first read; intermediate replay checkpoints retain both `after` and
`through` so separate transactions, retries and process restarts keep the same
endpoint. The completed checkpoint retains only `after=E`; the next request
captures a new endpoint. Writes after E belong to that next drain. Whole-session
readers still use current evidence and can observe a newer replacement early;
this is not a historical SQLite snapshot at E.

Correctness follows per identity: one unchanged since S is visited by inventory
and retains exactly its final admitted evidence; one changed after S is visited
again by replay, whose last observation supplies its complete current state or
removal. A pending generation retains the prior admitted rows in both paths.
Final UID reconciliation covers all current identities, including those first
added after S, so it cannot mark a retained current identity absent merely because
its replay is still pending. If source writes have quiesced by endpoint capture,
once replay reports complete, live facts and their referenced dimensions equal
a one-shot read at that final transaction, starting from the same retained facts and applying the same explicit removals. Physical
generation numbers and unreferenced retained dimensions can differ. The oracle
must use the same frozen evidence: an empty store cannot recreate an admitted
generation observed by an earlier chunk if that generation later becomes
unavailable or `Pending`. Retaining that evidence is the existing custody rule.
With writes continuing beyond E, sessions already passed can change again;
the request does not claim a one-shot snapshot of those later writes. The next
drain replays them. A permanently advancing journal therefore cannot keep a
request open by moving its endpoint. Each call remains budgeted, and finite
replay through E terminates without discarding the later journal suffix.

The adapter strictly validates the checkpoint format, namespace binding,
incarnation syntax, nonnegative sequences, ordered replay endpoints, inventory
key bounds and actual journal/key anchors before using a same-incarnation cursor. Inventory key anchors
may outlive current membership through retained Catalog or native identity rows;
a removal does not make a valid cursor skip or fail. Unknown fields,
invalid phase combinations, out-of-range or nonexistent anchors are
`InvalidQuery`, never a successful empty read. A valid checkpoint from a different
incarnation starts a new inventory from zero; it never completes the abandoned
incarnation's reconciliation. The checkpoint is opaque to `semon-asi` and is
committed only with the chunk's manifest. Error, stop or restart resumes from
that committed cursor; a failed publication re-reads the same range. No partial
inventory can infer source absence. Explicit source-availability observations
remain effective.

Checkpoints are writer-owned manifest state, not authenticated claims. Validation
rejects malformed or inconsistent cursors, including sequences ahead of the
current journal maximum; it cannot distinguish an edited, otherwise valid cursor
from one the writer produced. Same-user tampering with that manifest, or with the
configured namespace/index binding, is outside this trust boundary.

Input memory is bounded by the selected key/journal page and step budget plus one
whole oversize session (including its evidence/projection). The final UID set
requires O(namespace sessions) strings, not StepFacts. Existing store live maps
and complete dimension merging remain O(store sessions/dimensions); this change
does not bound those publication structures or the size of a single session.
Inventory traverses Catalog/activity keys, not journal history. The silver journal
is append-only within an incarnation: production never deletes or rewrites its
rows. Any pruning or resequencing MUST change the incarnation, restarting
inventory rather than silently skipping changes. Sequence numbers may have gaps;
replay does not require contiguity. Native identity/Catalog anchors
are retained on ordinary removal. Explicit operator purges may refuse an affected
checkpoint; this read-only adapter never recreates deleted data or resets custody.


### Internal worker entries

These hidden early-dispatch entries are re-exec protocols for trusted local
callers, not operator commands. They are absent from usage/help and README CLI
inventories.

| Internal entry | Protocol / owner |
| --- | --- |
| `asi query-worker` | Bounded JSON request/result, SQL engine; [query protocol](asi-query.md#engine-and-worker-protocol). Requires `asi-query`. |
| `asi body-worker` | Bounded body request/result with query admission; [body surface](asi-query.md). Requires `asi-query`. |

## Durable state

`asi-durable.sqlite3` holds `label`, `adjudication`, `link`, `lane`,
`work_item`, `change`, `outcome`, `intervention` and `assignment`
(methodology §1.1), keyed by UIDs.

- **Writes.** WAL, `synchronous=FULL`, and a single author-owned writer through
  `semon-asi`. Label assertions and adjudications are insert-only, enforced by
  triggers; categorical exports retain authorship and contributor policies.
- **Rebuilds** never open it for writing. A format mismatch refuses; preserve
  or export the durable state without automatic reset.
- **Body columns** (`label.mechanism_text`, `adjudication.reason`,
  `lane.title` and the intervention text) are classed `body`. They never reach
  analytics or Hub, and are readable only through `view` ([ASI query](asi-query.md)).
- **Export.** Every write increments a `revision` counter in the same
  transaction. The analytics manifest checkpoints the last exported revision, so a
  crash can't lose a label. Each cycle exports the label and adjudication rows
  above the checkpoint (categorical columns only) to `fact_label` generation
  files. Labels are append-only, so `fact_label` isn't filtered by the session
  live map, and labels on lanes or work items need no session at all.
  `semon asi backup PATH [--cache PATH]` copies the file with the SQLite online
  backup API and refuses an existing file or symlink destination. Its parent must
  exist. Backup writes inside a private sibling staging directory (0700), sets the
  finished file to 0600, fsyncs it, and publishes with an atomic no-overwrite hard
  link. Staging is removed on success or failure.
- **Authoring.** `semon asi add TABLE --id ID --values FILE|- [--cache PATH]`
  inserts one row in any of the nine durable tables. `--values` reads one JSON
  object from a file or stdin (`-`), with column names as keys and string, number
  or null values. Authoring values are limited to 256 KiB: CLI input bytes and
  the serialized MCP `values` object are checked before writing; oversized input
  returns a fixed error without supplied text. Arrays are JSON-encoded strings, integers are signed 64-bit,
  and timestamps are UTC milliseconds. The Writer validates columns, types,
  categorical shapes, UIDs and constraints; callers cannot supply `id` or
  `revision` inside values. Reusing an ID refuses rather than updating a row.
  Success prints only a JSON object containing `id` and `revision`; errors never
  echo supplied values. Body text is accepted through the same file/stdin object
  and remains author-local.
  With `asi-query`, the local stdio MCP extension offers `asi_add` with the same
  `table`, `id`, and `values` object. Its destination is fixed by the MCP process's
  configured cache; tool arguments cannot select paths. Both transports acquire
  the same analytics author lock and refuse immediately when it is held. MCP
  stdio runs as the local author; no Viewer write route or receiver authoring
  endpoint is provided. Analytics materialization remains an explicit next step.
- **Row identity.** Every durable table has an author-assigned `id TEXT PRIMARY KEY`;
  IDs are nonempty single UID components. Focused view UIDs are `{table}/{id}`.
  `link` additionally has a unique `(from_type, from_id, change_id, method)`,
  `outcome` a unique `change_id`, and `assignment` a unique
  `(intervention_id, unit_type, unit_id)`.
- **Adjudications.** Store required `target_type`, `target_uid`, `field`,
  `taxonomy_version` and UTC-millisecond `created_at` alongside the methodology
  fields. A nonempty `label_ids` list must reference existing labels that all
  agree with those target/field/taxonomy columns. Export one assertion with
  `label_id = adjudication/{id}`, `labeller = human:<adjudicator>`, `value =
  final_value`, null confidence and its own revision/time. Label assertion IDs
  export as `label/{id}`. The existing `current_label` human-first, revision-first
  ordering applies; analytics columns do not change.
- **Classes.** The single durable column table in `semon-asi::durable` declares
  every semantic column. Body columns are exactly `label.mechanism_text`,
  `adjudication.reason`, `lane.title`, `intervention.hypothesis` and
  `intervention.guardrails`. Intervention `lever` and `primary_metric` are
  categorical and are not exported in this slice. IDs, references, arrays and
  timestamps are internal; the remaining categorical values are declared in code.
  Every row also has an internal writing revision. Arrays use JSON text.
  Categorical text uses a shape guard: nonempty, at most 128 bytes, and only
  `[A-Za-z0-9._:/+@=-]`. This is not a vocabulary check; closed taxonomy membership
  belongs to the labelling layer. Prompts/sentences belong in body columns, which
  remain unrestricted. Labelers must have `rule:`, `model:` or `human:` plus a
  nonempty suffix. UID-shaped values instead allow canonical unreserved component
  bytes (`A-Za-z0-9-._~`), valid `%XX` escapes and record-anchor `@`/`:` forms.
  Each component is nonempty and at most 128 bytes; composite UIDs allow `/`
  separators and at most 1024 bytes total. Row IDs and referenced label IDs are
  single components; evidence step IDs and target UIDs may be composite.
- **Format/refusal.** The SQLite header carries `application_id = 0x53414455`
  (`SADU`) and `user_version = 1`. Before any SQLite connection, a read-only,
  no-follow regular-file header read checks the SQLite magic and both stamps.
  Existing empty, foreign and mismatched files refuse without changing bytes or
  creating SQLite sidecars. Once open, required tables and insert-only triggers
  are also checked. A valid WAL-mode file opens SQLite read-only for readers;
  SQLite may create `-wal`/`-shm` sidecars. A read-only filesystem without existing
  sidecars cannot be read; the single-owner state directory must be writable.
  Readers do not use `immutable=1`.
  First creation initializes schema, triggers and both stamps in a private sibling
  staging directory under the author lock. After commit, WAL checkpoint/close and
  file/directory fsync, an atomic no-overwrite hard link publishes the final file.
  A publication loser validates and opens the winner. Stale uniquely named staging
  directories are left alone and never block later creation. An existing unstamped
  final file still refuses; it is never treated as a new database.
- **Ownership/API.** The Rust writer takes an explicit table, author-assigned ID
  and typed values. It shares the analytics author lock. Export, rebuild, backup
  and focused view use a separate read-only reader; version 1 mismatches refuse
  before a writable SQLite open. Durable focused views require exactly one
  admitted origin namespace and return body fields framed as `untrusted_text`.

## Hub export (phase 3)

Hub holds analytics and categorical L1 labels only; it runs no L1 inference and
holds no bodies, body proxy or body cache. **PM interpretation of D7, open to user
correction:** plain typed names/paths apply origin→operator receiver; the settled
Hub boundary still HMAC-tokenizes all typed paths. This does not authorize arbitrary
free text in labels or other fields: free text remains body data. Hub holds the
same layout per tenant, with one independent head per
**publisher** (a store that exports namespaces). Hub keeps a namespace table
(`namespace → active publisher, epoch`), and the tenant's views read each
namespace's rows (facts, namespace-scoped dimensions and labels) only from
that namespace's active publisher head. Dimension tables use stable natural
keys (model name, `repo_id`, tool name, date, `session_uid`) and no surrogate
keys, so the union composes without renumbering, and duplicate rows across
publishers collapse in the views. Export is coherent and idempotent:

1. **Bind.** `semon hub claim --namespace M` records this store as M's
   pending publisher with a new epoch. Hub accepts generations for M only from
   that publisher and epoch, so a transfer is an explicit operator action and
   stale publishers are refused. The previous publisher's rows for M stay
   visible until the new publisher's first complete commit containing M. That
   commit switches M's active publisher in the same transaction, so exactly
   one copy of M is visible before and after the switch.
2. **Upload.** For each new generation, the store writes fresh export files:
   `path` columns become tokens, and only approved Parquet metadata is kept.
   This is the Hub export boundary, not origin-to-receiver tokenization.
   It uploads each one with `PUT /v1/asi/objects/{digest}`. Uploads are
   immutable and content-addressed, so retries are safe.
3. **Commit.** `POST /v1/asi/commit` sends the generation: added and removed
   files, the live-map delta, versions, and `expected_parent`. Hub validates
   each file (column set, types, enums, token patterns on `path` columns, every
   row's namespace in the claimed set) and commits atomically. A wrong parent
   is `parent_mismatch` (409); the store fetches Hub's head and re-sends the
   difference. A commit can add, remove or remap only objects and live-map
   entries belonging to its own publisher and claimed namespaces. Hub validates
   the publisher's complete resulting head before swapping it in.

- **Paths.** A token is `pt1_` followed by the first 22 characters of
  base64url(HMAC-SHA256(key, canonical path)). The canonical path is the
  `repo_id` plus the repo-relative path, or else the absolute path with `~` for
  home. The key is 32 bytes in `~/.config/semon/asi-path-key` (mode 0600),
  shared across the operator's stores with `semon asi key export` and
  `semon asi key import`. Hub never holds it.
- **Errors.** `invalid_object` (400), `schema_mismatch` (409),
  `not_publisher` (403), `parent_mismatch` (409), plus size and quota errors.

## Crate boundary

`semon-asi` is a library with no dependency on `semon-sessions`. It holds:

- analytics schema definitions (columns, classes and docs, from which the
  generated reference is built);
- pure projections over an index input trait;
- the partition writer, manifest and garbage collection;
- the durable store;
- Hub export and import validation;
- the DuckDB query engine ([ASI query](asi-query.md)).

`semon-sessions` implements the index input trait and keeps parsing, the
ingest index, the activity projection, `StepFacts` and raw. Hub depends on
`semon-asi` only.

DuckDB comes from the `duckdb` crate, at a pinned version, with the
`bundled`, `parquet` and `json` features. The engine initializes Parquet and
JSON explicitly; extensions are never autoloaded. The C++ build adds CI time
and binary size: the first slice measures both and caches the build.

## Performance from day 1

CI measures deterministic synthetic workloads (1M rows per PR, 10M nightly,
100M weekly) and sanitized fixtures on a pinned 4-vCPU, 16 GB runner:

| Local path | Budget |
| --- | --- |
| Raw → index ingest | ≥ 10 MB/s |
| Append → origin analytics, without backlog | p95 ≤ 5 s, including sustained appends to a 10,000-step session while queries run |
| Dashboard views | p95 ≤ 500 ms |
| Ad-hoc group-by over `fact_step` | p95 ≤ 2 s at 10M rows, ≤ 5 s at 100M |
| FTS top 20 | p95 ≤ 500 ms |
| Analytics size and files | Recorded per 1M steps (Parquet, ZSTD); file count stays bounded under 100M-row sustained ingest |
| Query setup (snapshot, live map, views) | ≤ 300 ms cold with 1M sessions |

Record throughput, CPU, RSS, disk and spill. Measure origin computation and
publication lag, connected push-hop freshness, bounded remote-view latency and
memory, cancellation and offline/partial coverage separately. Local FTS is not a
fleet latency promise; no fleet-wide 500 ms target is implied. Scheduled jobs fail
their applicable budgets.

## Phases

1. **Origin projection and SQL:** preserve raw custody, implement the index
   change log and repository identity, pure analytics projection, immutable
   publication, SQL and CI performance harness.
2. **Federated pull and viewing:** admit body-free heads at the receiver; deliver
   local search and authorized, audited bounded remote view. Receiver search over
   remote sources remains unavailable until federated coverage and audit exist.
   Add author-owned durable categories and Viewer routes.
3. **Hub:** path keys, analytics-only export and Hub import validation.

These are accepted design requirements, not claims that authorization, audit or
other safeguards have shipped.

## Tests (CI only)

- Golden sanitized fixture rows and incremental equals full refresh for admitted
  origin generations, including late results, rewrites, index incarnation changes
  and source loss; #582 never publishes a partial multi-source generation as complete.
- Identity and exact anchors survive supported rebuilds and source interleaving;
  UID encoding round-trips. Incremental/full refresh cases include delayed results,
  late earlier records, midnight crossings, rewrites, removals and new incarnation.
- Keep publication/compaction gates: mid-cycle crash preserves the previous head;
  a crash after durable label commit still exports it; repeat compaction is a no-op;
  live rows remain identical; files retire only 10 minutes after unpublication;
  only stale sessions queue on version bumps. Raw replace preserves logical bytes,
  and origin archives survive pruning/rewrites. Durable updates raise and rebuilds
  leave bytes unchanged. These gates are not replaced by federation tests.
- Publication survives crashes, lost acknowledgments, parent conflicts, restarts,
  compaction and interrupted refresh. Namespace transfer admits complete cohorts,
  retains unaffected facts and labels, rejects stale publishers and leaves one
  complete head; mixed replica/pull-only namespaces retain origin authority.
- Intersection of all contributor policies governs each multi-source derivative,
  label and coverage disclosure. Restricted contributions cannot leak through a
  permissive source or a purportedly complete partial aggregate.
- Coverage reports per-session rules and the active catalog version; copied usage is not double
  counted and tool joins do not multiply measures. Price publication changes the
  active catalog and dependent query estimates together.
- Missing raw retains frozen facts. Exact format mismatch refuses without deletion,
  automatic reset or a multi-version reader; export preserves custody.
- Durable categorical assertions retain authorship and append-only history; free
  text never enters analytics. Rebuilds leave durable bytes unchanged.
- Hub export tokenizes typed paths and strips credentials and foreign Parquet
  metadata; Hub rejects bodies and unsupported fields, scopes tenants and validates
  claims, parents and complete heads. Retry is idempotent.
- Exercise remote authorization, audit, cache, typed pages and limits as specified
  in [ASI query](asi-query.md), and measure the performance paths above.
