# Context alert API

Status proposed. The matched watermark and watch publisher from
[Published spend snapshots](published-spend-snapshots.md) are implementation dependencies.

## Problem and goal

Reporting tools and operators need a body-free view of large observed
contexts, compaction storms, and early automatic compactions. Routine polls must
be cheap on a CPU-throttled receiver with `--query-workers 1`. Publish canonical
JSON ahead of requests and reserve live queries for bounded operator filters.

The route reads analytics metadata only. Message and tool bodies and local paths
such as `repo_path` and `workspace_root` stay out of files, responses, and route
diagnostics. Compaction commands and runtime control are out of scope. v1 uses
the existing ASI Parquet schema without a version bump.

## Sources and harness coverage

[ASI schema v10](../../crates/semon-asi/src/schema.rs#L14) supplies
[`fact_step`](../../crates/semon-asi/src/schema.rs#L384),
[`fact_turn`](../../crates/semon-asi/src/schema.rs#L524), and
[`fact_compaction`](../../crates/semon-asi/src/schema.rs#L807). Join facts to
[`dim_session`](../../crates/semon-asi/src/schema.rs#L907) by `session_uid`.

| Harness | Context evidence | Compaction evidence |
| --- | --- | --- |
| Claude Code (`claude`) | `fact_step` has response usage. `context_tokens` is uncached input plus cache reads and writes. `usage_owner` distinguishes exclusive from copied usage. | `fact_compaction` preserves `trigger` and `pre_tokens` when the native record supplies them. |
| Codex (`codex`) | Receipt-qualified `token_usage_record` sessions have `fact_step` rows and `step_coverage = 'response'`. Legacy cumulative-snapshot sessions emit zero step rows. | Events have null `trigger` and `pre_tokens`. Use a preceding call when one is observable in the window. The trigger stays null. |
| Managed Antigravity (`antigravity`) | Zero `fact_step` rows. `fact_turn.input_tokens` is a cumulative multi-call turn sum. Comparing it with a single-call threshold produces false positives. | Zero `fact_compaction` rows. Report `turn_totals_only` and `compaction_detection: "unavailable"`. |
| Copilot (`copilot`) | No `fact_step` rows. | Recorded events have `trigger = 'manual'` and null `pre_tokens`. |

See the [call context calculation](../../crates/semon-sessions/src/events/session_activity.rs#L598-L601),
[Claude boundary parser](../../crates/semon-sessions/src/events.rs#L6667),
[Codex receipt projection](../../crates/semon-sessions/src/events/store/native_usage.rs#L93),
[session coverage projection](../../crates/semon-sessions/src/origin_projection.rs#L881),
[Codex compaction event](../../crates/semon-sessions/src/events.rs#L7101-L7103)
and [completed item](../../crates/semon-sessions/src/events.rs#L7111-L7113),
[managed Antigravity projection](../../crates/semon-sessions/src/managed_antigravity.rs#L433-L436),
and [Copilot compaction parser](../../crates/semon-sessions/src/events.rs#L7753).
The opt-in [Antigravity transcript step table](../../crates/semon-asi/src/schema.rs#L638)
is a potential source for a separate coverage enhancement outside v1.

`dim_session.machine_key` holds the origin namespace (`origin-*`).
`fact_t3_run.machine_key` and `dim_t3_thread.machine_key` hold the hostname
or received display label. Resolve the session's origin key at machine grain.
Use the receiver's [`hostnames(manifest)`](../../crates/semon-cli/src/analytics_api.rs#L1031-L1050)
mapping first, then [`dim_machine.display_name`](../../crates/semon-asi/src/schema.rs#L860-L862)
for the same key. Trim and lowercase the resolved label to produce `host`,
following the label precedence in
[task attribution](../../crates/semon-cli/src/analytics_tasks.sql#L35-L45)
and [spend attribution](../../crates/semon-asi/src/spend_usage_cost.sql#L3-L14).

For Codex attribution, match [`fact_t3_run`](../../crates/semon-asi/src/schema.rs#L1234)
on `host = lower(ltrim(rtrim(fact_t3_run.machine_key)))`, provider, and native
session ID. Choose the latest run requested before the window end, breaking
ties by `machine_key`, then `run_id`, as in
[task attribution](../../crates/semon-cli/src/analytics_tasks.sql#L20-L29).
Before joining [`dim_t3_thread`](../../crates/semon-asi/src/schema.rs#L1125),
keep one row per normalized `machine_key` (trimmed and lowercased) and
`thread_id`, ordered by `updated_at DESC, machine_key`, as in
[task attribution](../../crates/semon-cli/src/analytics_tasks.sql#L17-L19).
Left join on the normalized host and the run's `thread_id` to verify the
thread exists and attach thread metadata when needed. Both lists return the
direct `dim_t3_thread.thread_id` so alerts identify the exact thread,
including subagents with a separate `root_thread_id`. Missing attribution
retains the session or compaction with `thread_id` null.
Return only `thread_id` for orchestration attribution. The route never returns
a roster name or slug. External consumers must map `thread_id` through their
own authoritative roster or orchestration registry and must not infer the
mapping from `host` or a thread title.
The [T3 reader](../../crates/semon-sessions/src/t3_telemetry.rs#L116) extracts
only strong Codex native references into `fact_t3_run.native_session_id`.
Claude alerts use `thread_id: null` until the reader qualifies strong Claude
references in that same column.

## Alert evaluation

Let `A` be the report's `as_of`. Use the half-open rolling UTC window
`[A - window, A)` for step, compaction, and turn membership. Render timestamps
as ISO 8601 UTC with a `Z` suffix. Exclude undated facts. Keep copied context
readings on each session's timeline, as in context growth. There is no usage
summation. Use `fact_turn` only to count observed managed Antigravity sessions
by turn start time.

Use the latest observed call, ordered by timestamp then step UID, for
`high_context` at 100,000 tokens and `critical_context` at 272,000 tokens.
Both bounds are inclusive. Emit only the critical reason when that bound is
met. `peak_context_tokens` is the maximum in-window call context.
[`dim_model`](../../crates/semon-asi/src/schema.rs#L1039) contains no context
window capacity. Thresholds use absolute tokens.

The token thresholds (100,000 and 272,000) and storm thresholds (3 events in
900 seconds) returned in `thresholds` are advisory display defaults.
`alert_reasons` is advisory only. External policy remains authoritative, and
the route's display defaults follow changes to those policy thresholds. The
route does not evaluate policy or define a second source of truth. Consumers
must not use this route to send `/compact` or trigger any runtime control
action.

Share the definitions in [compaction context SQL](../../crates/semon-cli/src/compaction_context.sql#L1),
already used by [context growth](../../crates/semon-cli/src/context_growth.sql#L4)
and [lane health](../../crates/semon-cli/src/lane_health.sql#L1). This route
supplies in-window facts to the shared calculation.

- `storm` marks each compaction that participates in at least three distinct
  compactions in one session within 900,000 ms, including exactly 900,000 ms.
  A participating event gives its session the `compaction_storm` reason.
- `post_refill_tokens` is the next timestamped call's context in the same
  session, or null. At equal timestamps, order steps before compactions and
  break ties within each kind by UID, as in the shared SQL.
- `pre_tokens` uses the recorded value first. For Codex, use the last
  timestamped call before the event in that ordered timeline when the value
  is missing. `pre_tokens_source` is `recorded`, `preceding_step`, or
  `unknown`. For `unknown`, `pre_tokens` is null.
- `early` is true when `trigger = 'auto' AND pre_tokens * 2 < peak_context_tokens`.
  Use widened integer arithmetic from the shared SQL. A true event gives its
  session the `early_compaction` reason. Missing evidence yields false.

## Published snapshots

Use [Option A](published-spend-snapshots.md#files-and-refresh) in
`semon analytics materialize --watch`, under `analytics.lock` and its thermal
pause and resume behavior. Read the sibling `materialize-watermark.json`
record alongside `manifest.json`. Published spend snapshots share this
record. Use the same matched `(manifest_generation, as_of)` for both context
alert renders. The watermark advances after `status = complete`,
`more_work = false`, and zero errors. A healthy idle pass can advance `as_of` at the same
generation. An unmatched pair or failed render leaves the last files available.

| File under `{store_root}/analytics/published/context-alerts/` | Canonical request |
| --- | --- |
| `24h-utc.json` | No parameters or `window=24h` |
| `7d-utc.json` | `window=7d` |

Use directory mode `0700` and file mode `0600`. The envelope contains
`schema_version` (file format 1), `manifest_generation`, `as_of`,
`evaluated_at`, `generated_at`, and `payload`. Render both files before
replacement. Write sibling `.tmp` files and call `sync_all()` on each before
replacing each final path with `fs::rename()`. Call `sync_dir()` on the
directory. Each replacement is atomic. Separate requests during replacement
can observe adjacent passes.

Publish once inputs are ready. Coalesce changes with a 300-second debounce and
refresh every 300 seconds in steady state. Capture `evaluated_at` at render
start and `generated_at` when rendering finishes. After a successful pass,
emit `context_alerts_snapshot_published` on stderr with `as_of`, `evaluated_at`,
`generated_at`, `manifest_generation`, and `duration_ms`.

## HTTP serving

`GET /api/analytics/context-alerts` follows the receiver's
[spend and completeness authorization](../../crates/semon-sessions/src/viewer.rs#L1062).
Require a valid `Authorization: Bearer` credential. Reject cookie-only
requests and `?t=` credentials with 403, even when a valid Bearer credential
accompanies `?t=`. Authorize before parsing parameters or loading report data.

Canonical requests use a per-file
[`FileStamp`](../../crates/semon-cli/src/analytics_api.rs#L48)-keyed `Arc` cache
in `semon receive`. Target under 10 ms of receiver handling time, including the
first disk read after restart. Canonical requests perform zero DuckDB calls
and use no live query slots. Return 200 with `served_from: "published_snapshot"`.
The viewer's [`SECURITY_HEADERS`](../../crates/semon-sessions/src/viewer.rs#L416-L422)
sets `Cache-Control: no-store` by default. Reuse the published spend snapshot
header override to emit a single `Cache-Control: max-age=300` header.
Keep report bounds and publish times fixed.
Compute `snapshot_age_seconds = max(0, floor((serve_now - as_of) / 1000))`
from millisecond timestamps. Set `stale` when age exceeds 900 seconds.

Validate the envelope version, requested window, and payload before replacing
the cached copy. If a later file is missing, unreadable, or invalid, serve the
last-known-good copy with HTTP 200 and `stale: true` for diagnostic display
only, regardless of its age. Automated consumers must treat any response with
`stale: true` as no data. They must not emit alerts or act on that response.
With no usable copy, return 503 with
`code: "not_materialized"` and `detail: "snapshot_uninitialized"` for a
missing file. Return 500 with `code: "internal_error"` and
`detail: "snapshot_corrupt"` for an unreadable or invalid file. Extend
[`asi_reply`](../../crates/semon-sessions/src/viewer.rs#L840) for these results.
Canonical requests never fall back to a live query.

| Parameter | Validation and effect |
| --- | --- |
| `window` | `24h` (default) or `7d`. Either value alone is canonical. |
| `host` | One nonempty resolved host label, in the same namespace as `sessions[].host` and `compactions[].host`. Trim and lowercase for exact match. |
| `harness` | Exact match on one of the four harness keys above. |
| `min_context_tokens` | Nonnegative integer. Keep sessions whose latest context meets this floor and events from those sessions. Missing measurements fail the filter. |
| `limit` | Integer from 1 through 200. Sets the independent cap of each list. Defaults to 100 for each list. |

Reject unknown, duplicate, or invalid parameters with 400. Only explicit
filters or overrides use `served_from: "live_query"`, even if their values
equal the defaults. Live results use the same evaluation and the matched
watermark's `as_of`. If an admitted manifest has no matching watermark
(absent, unreadable, or a different generation), use `as_of = evaluated_at`
for the rolling window and freshness fields, as in live spend queries.
If `manifest.json` is absent, return 503 with `error.code: "not_materialized"`
and `error.detail: "manifest_uninitialized"`.
Share the receiver's concurrency-one admission under
`--query-workers 1` via the [query pool](../../crates/semon-cli/src/analytics_api.rs#L960-L962).
Limit this route to one live query in flight on larger pools too. Use the
existing bounded wait and deadline. On admission timeout, reuse the
[analytics error mapping](../../crates/semon-cli/src/analytics_api.rs#L1065-L1077)
and [error envelope](../../crates/semon-cli/src/analytics_api.rs#L1362-L1368).
Return HTTP 503 with
`{"error":{"code":"capability_unavailable","message":"Analytics report unavailable","detail":"store_busy"}}`.
Bind parameters and prune `fact_step`, `fact_compaction`, and `fact_turn` by
`dt` in their first scans before joins and window functions, then apply
exact timestamp bounds. Keep SQL within
[`MAX_SQL_BYTES = 16,384`](../../crates/semon-asi/src/query.rs#L33). Send
`Cache-Control: no-store` on live responses.

## Response contract

Use `schema: "semon-analytics-context-alerts/v1"` and `snake_case` keys.
Serialize only the fields below. Use null for missing measurements and
attribution, and empty arrays for empty lists.

| Field | Type and meaning |
| --- | --- |
| `schema`, `asi_schema_version` | String API identifier and integer ASI schema version (10 at launch). |
| `as_of`, `evaluated_at`, `generated_at` | UTC timestamp strings for the report cutoff (the watermark when available), evaluation start, and render completion. |
| `snapshot_age_seconds`, `stale` | Integer age and boolean staleness computed at serve time, including for live results. A last-known-good fallback always sets `stale` to true. |
| `stale_after_seconds`, `refresh_interval_seconds` | Integers 900 and 300. Refresh interval describes the publisher. |
| `served_from` | `published_snapshot` or `live_query`. |
| `window` | Object with `kind: "rolling"`, `tz: "UTC"`, requested `range`, and UTC `start` and `end`. |
| `thresholds` | Advisory display defaults as integers. `high_context_tokens` (100000), `critical_context_tokens` (272000), `storm_count` (3), and `storm_window_seconds` (900). |
| `summary` | Integer counts after filters and before caps. `alerting_sessions` counts distinct sessions with any reason. `high_context_sessions` and `critical_context_sessions` count their distinct reasons. `storm_sessions` counts sessions with a storm. `early_compactions` and `compactions` count events. |
| `coverage` | Object keyed by the four harness keys. Each value has `context_measurement` (`response`, `receipt_qualified_response`, `turn_totals_only`, or `unavailable`), `compaction_detection` (`recorded` or `unavailable`), and integer `observed_sessions` counting distinct sessions with eligible facts after filters. Include entries with zero observations. |
| `sessions[]` | String `session_uid`, `host`, and `harness`, nullable string `thread_id`, nullable integer `latest_context_tokens` and `peak_context_tokens`, nullable UTC `latest_context_at`, integer `compaction_count`, string array `alert_reasons`, and nullable `last_compaction` with the same fields as `compactions[]`. |
| `compactions[]` | String `compaction_uid`, `session_uid`, and `host`, nullable string `thread_id`, UTC `occurred_at`, nullable `trigger` (`auto` or `manual`), nullable integers `pre_tokens` and `post_refill_tokens`, string `pre_tokens_source`, and booleans `early` and `storm`. |

Return sessions with at least one reason. Sort critical sessions first, then
high-context sessions, then other alerting sessions. Within each group, sort
by latest context descending (null last), then `session_uid` ascending.
List all observed compactions subject to the cap, including those without
an alert reason. Sort by `occurred_at` descending, then `compaction_uid`
ascending. Pick each session's `last_compaction` before applying the cap.

```json
{
  "schema": "semon-analytics-context-alerts/v1",
  "asi_schema_version": 10,
  "as_of": "2026-01-02T12:00:00Z",
  "evaluated_at": "2026-01-02T12:00:05Z",
  "generated_at": "2026-01-02T12:00:06Z",
  "snapshot_age_seconds": 60,
  "stale": false,
  "stale_after_seconds": 900,
  "refresh_interval_seconds": 300,
  "served_from": "published_snapshot",
  "window": {
    "kind": "rolling", "tz": "UTC", "range": "24h",
    "start": "2026-01-01T12:00:00Z", "end": "2026-01-02T12:00:00Z"
  },
  "thresholds": {
    "high_context_tokens": 100000, "critical_context_tokens": 272000,
    "storm_count": 3, "storm_window_seconds": 900
  },
  "summary": {
    "alerting_sessions": 1, "high_context_sessions": 1, "critical_context_sessions": 0,
    "storm_sessions": 0, "early_compactions": 1, "compactions": 1
  },
  "coverage": {
    "claude": {
      "context_measurement": "response", "compaction_detection": "recorded", "observed_sessions": 1
    },
    "codex": {
      "context_measurement": "receipt_qualified_response", "compaction_detection": "recorded",
      "observed_sessions": 0
    },
    "antigravity": {
      "context_measurement": "turn_totals_only", "compaction_detection": "unavailable",
      "observed_sessions": 1
    },
    "copilot": {
      "context_measurement": "unavailable", "compaction_detection": "recorded", "observed_sessions": 0
    }
  },
  "sessions": [{
    "session_uid": "origin-0000000000000000000000000000000000000000000000000000000000000000/claude/example-session",
    "host": "example-host", "harness": "claude", "thread_id": null,
    "latest_context_tokens": 120000, "latest_context_at": "2026-01-02T11:58:00Z",
    "peak_context_tokens": 240000, "compaction_count": 1,
    "alert_reasons": ["high_context", "early_compaction"],
    "last_compaction": {
      "compaction_uid": "origin-0000000000000000000000000000000000000000000000000000000000000000/claude/example-session/c/example-event",
      "session_uid": "origin-0000000000000000000000000000000000000000000000000000000000000000/claude/example-session",
      "host": "example-host", "thread_id": null, "occurred_at": "2026-01-02T11:55:00Z",
      "trigger": "auto", "pre_tokens": 90000, "pre_tokens_source": "recorded",
      "post_refill_tokens": 120000, "early": true, "storm": false
    }
  }],
  "compactions": [{
    "compaction_uid": "origin-0000000000000000000000000000000000000000000000000000000000000000/claude/example-session/c/example-event",
    "session_uid": "origin-0000000000000000000000000000000000000000000000000000000000000000/claude/example-session",
    "host": "example-host", "thread_id": null, "occurred_at": "2026-01-02T11:55:00Z",
    "trigger": "auto", "pre_tokens": 90000, "pre_tokens_source": "recorded",
    "post_refill_tokens": 120000, "early": true, "storm": false
  }]
}
```

## Rollout and verification

Ship golden `24h-utc.json` and `7d-utc.json` fixtures, a JSON Schema at
`docs/reference/schemas/analytics-context-alerts-v1.schema.json`, a reference at
`docs/reference/analytics-context-alerts.md`, and
[deploy verification probes](../../scripts/deploy_verify.py). Use synthetic
identities. Cover window and storm boundaries, equal-time ordering, nullable
attribution, all three pre-token sources, and managed turn totals above the
critical threshold that produce no context alert. Verify that a normalized
host filter finds the session and its compactions, and that mixed-case T3
thread rows yield one alert for the directly attributed subagent.

Seed both files before enabling serving. Probe the canonical aliases, schema,
bounds, freshness, cache header, and first read before query worker warmup.
Check Bearer authorization and query-token rejection. Under CPU throttling,
verify zero canonical query admissions, read latency, and the live admission
cap. Exercise idle watermark advance, a stalled watermark, first-read absence,
corrupt-file refusal, and last-good recovery with HTTP 200 and `stale: true`,
including before the age threshold. Exercise live queries with a
missing manifest and with an absent or mismatched watermark. Compare live and
canonical results on the same generation and watermark with equivalent
inputs. If verification fails, redeploy the previous receiver and materializer
builds and preserve the ASI store and derived files.

## Settled design decisions

1. Track Claude strong-reference extraction in a separate follow-up issue
   outside v1. In v1, `thread_id: null` makes Claude alerts report-only.
   `alert_reasons` is advisory and no automated action depends on this route.
2. Use `high_context_tokens: 100000`, `critical_context_tokens: 272000`,
   `storm_count: 3`, and `storm_window_seconds: 900` as advisory display defaults.
   Cap `sessions` and `compactions` independently at 100 by default. Live
   requests may set `limit` up to 200. `summary` counts before either cap so
   truncation remains visible.
3. Require `Authorization: Bearer <secret>` for all requests. Keep session
   cookies out of the route to minimize CSRF and token exposure. Revisit this
   decision only if a browser consumer is introduced.
