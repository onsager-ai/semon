# Context alerts API

`GET /api/analytics/context-alerts` returns a body-free report of observed
session context and recorded compactions. Send an `Authorization: Bearer`
header with a receiver read token. Cookie-only requests and requests with a
`t` query credential receive HTTP 403.

## Requests

| Parameter | Values |
| --- | --- |
| `window` | `24h` (default) or `7d` |
| `host` | Exact resolved host label after trimming and lowercasing |
| `harness` | `claude`, `codex`, `antigravity`, or `copilot` |
| `min_context_tokens` | Nonnegative integer floor for the latest measured call. Sessions without a measurement and their compactions are excluded. |
| `limit` | 1–200 rows per list, independently. Default 100. |

Requests without parameters or with only `window` read published files.
Adding any filter or explicit limit runs a bounded query. Unknown, duplicate,
and invalid parameters receive HTTP 400.

## Results

The [response schema](schemas/analytics-context-alerts-v1.schema.json)
describes `semon-analytics-context-alerts/v1`. The
[24-hour](fixtures/context-alerts-v1/24h-utc.json) and
[seven-day](fixtures/context-alerts-v1/7d-utc.json) examples show the on-disk
envelope. The HTTP response is its `payload`, with freshness updated at
serve time.

The rolling UTC window includes its start and excludes `as_of`. The cutoff
comes from the materialization watermark for the admitted manifest generation.
Live queries use their evaluation start as the cutoff when a matching
watermark is unavailable. `evaluated_at` marks the start of evaluation.
`generated_at` marks render completion.

Context alerts use the latest call's token count. A session enters
`high_context` at 100,000 tokens and `critical_context` at 272,000 tokens.
The critical reason replaces the high reason. A storm includes each event
participating in three compactions within 900 seconds. An automatic compaction
is early when its pre-compaction context is strictly less than half the
session's in-window peak. The next observed call supplies the post-compaction
refill measurement. Codex uses an in-window preceding call when the event
has no pre-compaction measurement.

Claude and receipt-qualified Codex calls supply context evidence. Managed
Antigravity turn totals contribute coverage only. Copilot supplies recorded
compactions. The coverage block includes all four harnesses. A matched Codex or
Claude Code run supplies the direct T3 thread ID, including for subagents.
Claude strong references match `fact_t3_run.provider` values `claude` and
`claudeAgent` to the `claude` harness; provider and host must both match.
Consumers that need roster attribution resolve the thread ID through their
orchestration registry.

Summary counts describe the filtered result before either limit is applied.
Sessions appear in critical, high, then other alert order. Within each group
they appear by latest context descending, nulls last, then session UID.
Compactions appear by newest timestamp, then compaction UID. The session's
last compaction is chosen before applying the compaction list limit.

Thresholds and alert reasons are advisory display defaults. Treat every
`stale: true` response as no data in automation. Display clients can show a
stale response with its age. This API supplies no basis for runtime control
actions.

## Publication and freshness

`semon analytics materialize --watch` refreshes
`analytics/published/context-alerts/{24h,7d}-utc.json` every 300 seconds from
matched, clean materialization watermarks. It logs
`context_alerts_snapshot_published` after both files are replaced. Seed both
files with an unbounded `semon analytics materialize --publish-context-alerts`
one-shot using the receiver's cache and machine selection. To seed spend as
well, pass both `--publish-context-alerts` and `--publish-spend`. Use a build
with `asi-query`.

Published responses have `served_from: "published_snapshot"` and
`Cache-Control: max-age=300`. Freshness is measured from the cutoff in whole
seconds, and the report becomes stale once its age exceeds 900 seconds.
When a previously loaded file goes missing or fails validation, the receiver
serves its last good copy with `stale: true`.

Live responses have `served_from: "live_query"` and
`Cache-Control: no-store`. The receiver admits at most one live context alert
query at a time through the shared query pool. Canonical reads use neither
DuckDB nor a live query slot.

| HTTP status | Error code | Detail |
| --- | --- | --- |
| 503 | `not_materialized` | `snapshot_uninitialized` when the requested snapshot is missing on first read |
| 500 | `internal_error` | `snapshot_corrupt` when the snapshot fails validation and there is no cached copy |
| 503 | `not_materialized` | `manifest_uninitialized` when a live query has no manifest |
| 503 | `capability_unavailable` | `store_busy` when live query admission is exhausted |

After seeding, enable `--verify-context-alerts` on
[`deploy_verify.py`](../../scripts/deploy_verify.py) to probe the first read,
canonical aliases, Bearer authorization, freshness, cache headers, and an
equivalent live query during the receiver cutover.
