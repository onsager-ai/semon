# Analytics tasks

`GET /api/analytics/tasks` on `semon receive` returns the single current
`semon-analytics-tasks/v2` contract. The route requires a read bearer in the
`Authorization` header and rejects credential query parameters. All inputs are
published ASI usage, pricing, thread/run lineage and structured task metadata.
It reads no private message or owner-log bodies. It reports no acceptance, ROI,
merge outcome or confirmed human approval facts.

## Request and pagination

| Parameter | Meaning |
| --- | --- |
| `days` | Rolling period ending at report evaluation time; 1–90, default 30. |
| `host`, `lane` | Filter thread spend, lane overhead and task windows. Host is normalized to lowercase. Unknown thread lanes are null in the response and selected with `lane=unattributed`. |
| `status` | Task-only filter: `open`, `waiting_on_owner`, `late`, `done`. |
| `goalId` | Task-only filter by exact structured goal ID. |
| `planned` | Task-only filter: `true`, `false`, `all` (default). |
| `asOfMs` | Fixed evaluation timestamp in Unix milliseconds; defaults to the first request's current time. Required for continuation. |
| `afterHost`, `afterThreadId` | Thread continuation key; supply both, using the returned cursor. Threads sort by `(host, threadId)`. |
| `afterTaskId` | Task continuation key from the returned cursor. Tasks sort by newest opening, then task ID. |

`pagination.threads` and `pagination.tasks` each contain `limit`, `totalCount`
and nullable `nextCursor`. Thread pages contain at most 500 items; task pages
contain at most 100. Follow each independent `nextCursor` until null: copy its
fields into query parameters and keep the same filters. A thread cursor contains
`asOfMs`, `afterHost` and `afterThreadId`; a task cursor contains `asOfMs` and
`afterTaskId`. When advancing both, send their shared `asOfMs` once.

The response exposes `asOfMs`, `windowStartMs` and `windowEndMs`. Every continuation
uses that fixed evaluation time for rolling-period membership, lifecycle state,
ETA status and spend. Keyset continuation resumes strictly after the last item.
Wall-clock advances cannot skip or duplicate items on an unchanged `asiSnapshot`.
Each response uses one manifest; restart traversal if `asiSnapshot` changes.
Task filters never alter the period thread ledger or lane overhead.

Identical requests share an in-memory serialized response for up to 60 seconds,
ending at UTC midnight. `generatedAt`, `asOfMs` and pagination cursors retain the
cached report's evaluation time. New admitted ASI generations, T3 snapshot file
changes or lane/peer configuration changes invalidate reuse. The cache holds at
most eight responses and 16 MiB of response bytes; concurrent misses share one
loader. HTTP clients may request `Accept-Encoding: gzip`; eligible JSON/text
responses of at least 1 KiB use gzip only when it makes the payload smaller,
and carry `Vary: Accept-Encoding`. `gzip;q=0` keeps the original JSON bytes.

A task page also stops before its rendered items exceed 1 MiB (one larger first
item is retained so traversal advances). Before building any JSON cell, SQL caps
`threadRefs` at 128 per family: the root first, then children by most recent
`updated_at`, with thread ID breaking ties. `threadRefCount` is the full number
of distinct family threads; `threadRefsTruncated` is true when this exceeds the
emitted count. The cap affects references only; all family usage still contributes
to spend. SQL emits the bounded list once per family per internal spend query,
then diagnostic tasks share it in memory.

DuckDB aggregates usage by host and thread before returning a page. Each worker
query returns at most 500 compact rows, with a 501-row wire limit and a 1 MiB
byte budget, below the 10,000-row and 4 MiB worker ceilings. Only the current
thread page is emitted, while lane overhead is accumulated across every internal
page. Root overhead is never allocated across task windows. Task spend caches
use UTC-day-bounded moving windows, exact closed windows, host mapping, active
catalog version and published usage/lineage file identities; a newly eligible
usage timestamp expires a moving cache entry.

## Envelope and spend

The top level contains `schema`, `generatedAt` (UTC timestamp), `asiSnapshot`
(manifest generation string), `windowDays`, `threads`, `laneOverhead`, `tasks`,
`totals`, `byGoal`, `byLane`, `taskRollupScope`, `pagination`, `asOfMs`,
`windowStartMs` and `windowEndMs`.
`taskRollupScope` is `page`: task counts, lifecycle aggregates and diagnostic
spend in `totals`, `byGoal` and `byLane` describe the returned task page.
`laneOverhead` always describes the full requested rolling period.

Every `spend` object has exactly these fields:

| Field | Definition |
| --- | --- |
| `tokens` | All attributed input, output and cache tokens. |
| `pricedTokens` | Tokens on rows with catalog/override USD, including catalog-valued cache-unknown rows. |
| `cacheUnknownTokens` | Tokens on rows with unknown cache split, including those without rates. |
| `unpricedTokens` | Tokens on rows whose catalog/override USD is null. |
| `meteredExactUsd` | Known-cache metered costs classified exact by the shared pricing engine. |
| `meteredProxyUsd` | Known-cache metered point proxies, excluding exact costs and all subscription turns. |
| `subscriptionListUsd` | Managed subscription turns valued at list rates; an estimate, not marginal cash. |
| `meteredUsageRows` | Count of attributed non-subscription usage rows, including unpriced rows. |
| `subscriptionUsageRows` | Count of attributed subscription usage rows, including unpriced rows. |
| `pricingCatalogVersion` | Active ASI price version, or null when absent (also null on an empty task rollup). |

These use the same shared pricing SQL, digest-rate fallback, timestamped catalog selectors, gateway
classification, custody override precedence and subscription eligibility as
[analytics spend](analytics-spend.md). `meteredExactUsd` corresponds to exact
metered spend; `meteredProxyUsd` is the proxy-only part of
`metered_exact_plus_proxy_usd`; `subscriptionListUsd` corresponds to
`antigravity_list_usd`. Cache-unknown midpoint estimates enter none of these
three money fields. `pricedTokens` and `unpricedTokens` still use whether shared
pricing produced USD, matching spend coverage. Thus cache-unknown tokens can
also be priced or unpriced. Money fields are zero when no valued rows exist;
coverage distinguishes zero spend from missing valuation. There is no combined
metered-and-subscription amount anywhere in this response.

## Threads and lane overhead

The attribution unit is `(host, threadId)`, preserving origin-local identity.
Each `threads` item contains `host`, `threadId`, `rootThreadId`, nullable
`parentThreadId`, `threadRole`, nullable `lane`, `spend`, `nativeSessionLinked`
and `costAttributionCoverage`. A missing resolved root falls back to the thread's
own ID; this does not invent a parent or repair a broken lineage chain.

`threadRole` is `delegated_child` when T3's native role is subagent, otherwise
`root`. Explicit fork relationships keep their native top-level role even when
a parent is recorded. Native usage links use the latest host/provider/session
run mapping (normalizing the Claude provider alias); subscription turns link
by their host/thread ID. `nativeSessionLinked` means a native-session run link
exists for that thread; a subscription-only thread may be false. Threads with
usage or a run overlapping the requested period are included, including active
runs with no priced usage. Sessions without a resolvable thread are outside this
thread ledger; the ledger is not a claim to cover all spend in the spend API.

`costAttributionCoverage` is `none` for no usage rows, `unpriced` for positive
unpriced tokens with no priced tokens, `partial` when any unpriced or
cache-unknown tokens remain, otherwise `complete`. Native linkage is independent
of pricing coverage. A root thread retains its full period spend as lane overhead.
Only delegated child thread spend is available for deliverable attribution;
Semon does not assign deliverables or assert their acceptance.

The [synthetic hook lineage fixture](hook-lineage-fixture.md) traces a single
tool call in the shared Semon and Ostrom retry case, including its measured
context and proxy valuation.

`laneOverhead` has `totals` and `byLane`; each lane item adds a nullable `lane`
to the same totals shape. Each totals object has `delegatedChildSpend`,
`rootOverheadSpend`, `threadCount`, `delegatedChildThreadCount`, `rootThreadCount`,
`unlinkedThreadCount`, `unpricedThreadCount` and `coverageShares`.
Unlinked means no native-session run link; unpriced counts threads with positive
unpriced tokens. A lane follows explicit thread/root mappings, then root
workspace and repository mappings, otherwise null.

`coverageShares` has `attributed`, `overhead`, `unlinked`, `unpriced`. Each has
`tokens`, `meteredExactUsd`, `meteredProxyUsd`, `subscriptionListUsd` fractions.
Attributed and overhead partition child/root usage; unlinked overlaps either
role. Fractions use the respective class total in that lane/period as denominator,
returning null for a zero denominator. Unpriced token share uses only unpriced
tokens; its money shares are always null because no USD value exists. Shares
never combine metered and subscription estimates.

## Diagnostic task windows

Each task preserves `taskId`, nullable `goalId`, `planned`, `host`, `lane`,
`threadId`, `openedAt`, nullable `closedAt`, `status`, nullable `initialEtaAt`,
nullable `etaAt`, nullable `etaSource` (`footer` or `text_backfill`),
`etaRevisionCount`, nullable `estimateMinutes`, nullable `actualWallClockMinutes`,
nullable `deltaMinutes`, `isPastEta`, `etaCompliance`, `workerActiveMinutes`,
`costAttributionCoverage` and `replies`. It adds `rootThreadId`, deduplicated
`threadRefs`, `threadRefCount`, `threadRefsTruncated`, separated `spend` and `attribution`.

Each reference has `host`, `threadId`, nullable `parentThreadId` and `threadRole`.
References identify the published host-scoped family, including threads without
priced usage. `attribution` is `{method: "thread_family_window",
diagnosticOnly: true, overlap: boolean, nativeSessionLinked: boolean}`.
The last boolean reports any native-session run link in the family. Windows use
inclusive task opening/completion bounds, or evaluation time for an open task;
period thread spend uses half-open `[evaluation - days, evaluation)` bounds.
Task selection includes tasks opened in the period and still-open earlier tasks.

Window spend can include manager overhead and can overlap other task windows.
**Never put task-window spend or its rollups in cost-per-outcome numerators.**
The overlap flag marks intersecting task windows in the same host/family before
task filters. `workerActiveMinutes` sums clipped delegated-run intervals; it is
activity, not an acceptance signal.

Task coverage retains `attributedUsageRows`, `pricedTokens` and nullable
`pricedTokenFraction`. Replies contain `messageId`, `kind`, `host`, `threadId`,
`observedAt` and nullable `goalId`. `etaCompliance` contains `status`,
`statusRepliesTotal`, `withFooterEta`, `withTextEtaOnly`, `mismatchCount` and
nullable `maxMismatchMinutes`. Status is `compliant`, `no_eta`,
`missing_footer_eta` or `footer_text_mismatch`.

Task rollups contain `taskCount`, `byStatus`, `plannedCount`, `unplannedCount`,
nullable `plannedShare`/`unplannedShare`, `workerActiveMinutes`,
`diagnosticWindowSpend`, `diagnosticOnly: true`, `estimateMinutes`,
`actualWallClockMinutes` and `concurrentTaskOverlapCount`. `byGoal` items add
nullable `goalId` and `planned`; `byLane` items add `lane`, `calibratedTaskCount`
and nullable `calibrationRatio` (median actual/initial-estimate for completed
tasks with a positive estimate). Result replies close lifecycle tasks; they do
not establish accepted delivery.

## Complete synthetic example

```json
{
  "schema": "semon-analytics-tasks/v2",
  "generatedAt": "2026-01-02T12:00:00.000Z",
  "asiSnapshot": "42",
  "windowDays": 1,
  "asOfMs": 1767355200000,
  "windowStartMs": 1767268800000,
  "windowEndMs": 1767355200000,
  "taskRollupScope": "page",
  "totals": {
    "taskCount": 1,
    "byStatus": {
      "done": 1
    },
    "plannedCount": 1,
    "unplannedCount": 0,
    "plannedShare": 1.0,
    "unplannedShare": 0.0,
    "workerActiveMinutes": 6.0,
    "diagnosticWindowSpend": {
      "tokens": 150,
      "pricedTokens": 150,
      "cacheUnknownTokens": 0,
      "unpricedTokens": 0,
      "meteredExactUsd": 3.0,
      "meteredProxyUsd": 0.5,
      "subscriptionListUsd": 3.0,
      "meteredUsageRows": 2,
      "subscriptionUsageRows": 1,
      "pricingCatalogVersion": "catalog-example"
    },
    "diagnosticOnly": true,
    "estimateMinutes": 10.0,
    "actualWallClockMinutes": 10.0,
    "concurrentTaskOverlapCount": 0
  },
  "byGoal": [
    {
      "goalId": "goal-demo",
      "planned": true,
      "totals": {
        "taskCount": 1,
        "byStatus": {
          "done": 1
        },
        "plannedCount": 1,
        "unplannedCount": 0,
        "plannedShare": 1.0,
        "unplannedShare": 0.0,
        "workerActiveMinutes": 6.0,
        "diagnosticWindowSpend": {
          "tokens": 150,
          "pricedTokens": 150,
          "cacheUnknownTokens": 0,
          "unpricedTokens": 0,
          "meteredExactUsd": 3.0,
          "meteredProxyUsd": 0.5,
          "subscriptionListUsd": 3.0,
          "meteredUsageRows": 2,
          "subscriptionUsageRows": 1,
          "pricingCatalogVersion": "catalog-example"
        },
        "diagnosticOnly": true,
        "estimateMinutes": 10.0,
        "actualWallClockMinutes": 10.0,
        "concurrentTaskOverlapCount": 0
      }
    },
    {
      "goalId": null,
      "planned": false,
      "totals": {
        "taskCount": 0,
        "byStatus": {},
        "plannedCount": 0,
        "unplannedCount": 0,
        "plannedShare": null,
        "unplannedShare": null,
        "workerActiveMinutes": 0.0,
        "diagnosticWindowSpend": {
          "tokens": 0,
          "pricedTokens": 0,
          "cacheUnknownTokens": 0,
          "unpricedTokens": 0,
          "meteredExactUsd": 0,
          "meteredProxyUsd": 0,
          "subscriptionListUsd": 0,
          "meteredUsageRows": 0,
          "subscriptionUsageRows": 0,
          "pricingCatalogVersion": null
        },
        "diagnosticOnly": true,
        "estimateMinutes": 0.0,
        "actualWallClockMinutes": 0.0,
        "concurrentTaskOverlapCount": 0
      }
    }
  ],
  "byLane": [
    {
      "lane": "sample-lane",
      "totals": {
        "taskCount": 1,
        "byStatus": {
          "done": 1
        },
        "plannedCount": 1,
        "unplannedCount": 0,
        "plannedShare": 1.0,
        "unplannedShare": 0.0,
        "workerActiveMinutes": 6.0,
        "diagnosticWindowSpend": {
          "tokens": 150,
          "pricedTokens": 150,
          "cacheUnknownTokens": 0,
          "unpricedTokens": 0,
          "meteredExactUsd": 3.0,
          "meteredProxyUsd": 0.5,
          "subscriptionListUsd": 3.0,
          "meteredUsageRows": 2,
          "subscriptionUsageRows": 1,
          "pricingCatalogVersion": "catalog-example"
        },
        "diagnosticOnly": true,
        "estimateMinutes": 10.0,
        "actualWallClockMinutes": 10.0,
        "concurrentTaskOverlapCount": 0
      },
      "calibratedTaskCount": 1,
      "calibrationRatio": 1.0
    }
  ],
  "tasks": [
    {
      "taskId": "task-demo",
      "goalId": "goal-demo",
      "planned": true,
      "host": "host-a",
      "lane": "sample-lane",
      "threadId": "root-demo",
      "rootThreadId": "root-demo",
      "threadRefCount": 2,
      "threadRefsTruncated": false,
      "threadRefs": [
        {
          "host": "host-a",
          "threadId": "child-demo",
          "parentThreadId": "root-demo",
          "threadRole": "delegated_child"
        },
        {
          "host": "host-a",
          "threadId": "root-demo",
          "parentThreadId": null,
          "threadRole": "root"
        }
      ],
      "openedAt": "2026-01-02T00:00:00.000Z",
      "closedAt": "2026-01-02T00:10:00.000Z",
      "status": "done",
      "initialEtaAt": "2026-01-02T00:10:00.000Z",
      "etaAt": "2026-01-02T00:10:00.000Z",
      "etaSource": "footer",
      "etaRevisionCount": 0,
      "estimateMinutes": 10.0,
      "actualWallClockMinutes": 10.0,
      "deltaMinutes": 0.0,
      "isPastEta": false,
      "etaCompliance": {
        "status": "compliant",
        "statusRepliesTotal": 1,
        "withFooterEta": 1,
        "withTextEtaOnly": 0,
        "mismatchCount": 0,
        "maxMismatchMinutes": null
      },
      "workerActiveMinutes": 6.0,
      "spend": {
        "tokens": 150,
        "pricedTokens": 150,
        "cacheUnknownTokens": 0,
        "unpricedTokens": 0,
        "meteredExactUsd": 3.0,
        "meteredProxyUsd": 0.5,
        "subscriptionListUsd": 3.0,
        "meteredUsageRows": 2,
        "subscriptionUsageRows": 1,
        "pricingCatalogVersion": "catalog-example"
      },
      "attribution": {
        "method": "thread_family_window",
        "diagnosticOnly": true,
        "overlap": false,
        "nativeSessionLinked": true
      },
      "costAttributionCoverage": {
        "attributedUsageRows": 3,
        "pricedTokens": 150,
        "pricedTokenFraction": 1.0
      },
      "replies": [
        {
          "messageId": "status-demo",
          "kind": "status",
          "host": "host-a",
          "threadId": "root-demo",
          "observedAt": "2026-01-02T00:02:00.000Z",
          "goalId": "goal-demo"
        },
        {
          "messageId": "result-demo",
          "kind": "result",
          "host": "host-a",
          "threadId": "root-demo",
          "observedAt": "2026-01-02T00:10:00.000Z",
          "goalId": "goal-demo"
        }
      ]
    }
  ],
  "threads": [
    {
      "host": "host-a",
      "threadId": "child-demo",
      "rootThreadId": "root-demo",
      "parentThreadId": "root-demo",
      "threadRole": "delegated_child",
      "lane": "sample-lane",
      "spend": {
        "tokens": 100,
        "pricedTokens": 100,
        "cacheUnknownTokens": 0,
        "unpricedTokens": 0,
        "meteredExactUsd": 2.0,
        "meteredProxyUsd": 0.5,
        "subscriptionListUsd": 3.0,
        "meteredUsageRows": 1,
        "subscriptionUsageRows": 1,
        "pricingCatalogVersion": "catalog-example"
      },
      "nativeSessionLinked": true,
      "costAttributionCoverage": "complete"
    },
    {
      "host": "host-a",
      "threadId": "root-demo",
      "rootThreadId": "root-demo",
      "parentThreadId": null,
      "threadRole": "root",
      "lane": "sample-lane",
      "spend": {
        "tokens": 50,
        "pricedTokens": 50,
        "cacheUnknownTokens": 0,
        "unpricedTokens": 0,
        "meteredExactUsd": 1.0,
        "meteredProxyUsd": 0.0,
        "subscriptionListUsd": 0.0,
        "meteredUsageRows": 1,
        "subscriptionUsageRows": 0,
        "pricingCatalogVersion": "catalog-example"
      },
      "nativeSessionLinked": true,
      "costAttributionCoverage": "complete"
    }
  ],
  "laneOverhead": {
    "totals": {
      "delegatedChildSpend": {
        "tokens": 100,
        "pricedTokens": 100,
        "cacheUnknownTokens": 0,
        "unpricedTokens": 0,
        "meteredExactUsd": 2.0,
        "meteredProxyUsd": 0.5,
        "subscriptionListUsd": 3.0,
        "meteredUsageRows": 1,
        "subscriptionUsageRows": 1,
        "pricingCatalogVersion": "catalog-example"
      },
      "rootOverheadSpend": {
        "tokens": 50,
        "pricedTokens": 50,
        "cacheUnknownTokens": 0,
        "unpricedTokens": 0,
        "meteredExactUsd": 1.0,
        "meteredProxyUsd": 0.0,
        "subscriptionListUsd": 0.0,
        "meteredUsageRows": 1,
        "subscriptionUsageRows": 0,
        "pricingCatalogVersion": "catalog-example"
      },
      "threadCount": 2,
      "delegatedChildThreadCount": 1,
      "rootThreadCount": 1,
      "unlinkedThreadCount": 0,
      "unpricedThreadCount": 0,
      "coverageShares": {
        "attributed": {
          "tokens": 0.6666666666666666,
          "meteredExactUsd": 0.6666666666666666,
          "meteredProxyUsd": 1,
          "subscriptionListUsd": 1
        },
        "overhead": {
          "tokens": 0.3333333333333333,
          "meteredExactUsd": 0.3333333333333333,
          "meteredProxyUsd": 0,
          "subscriptionListUsd": 0
        },
        "unlinked": {
          "tokens": 0,
          "meteredExactUsd": 0,
          "meteredProxyUsd": 0,
          "subscriptionListUsd": 0
        },
        "unpriced": {
          "tokens": 0,
          "meteredExactUsd": null,
          "meteredProxyUsd": null,
          "subscriptionListUsd": null
        }
      }
    },
    "byLane": [
      {
        "lane": "sample-lane",
        "delegatedChildSpend": {
          "tokens": 100,
          "pricedTokens": 100,
          "cacheUnknownTokens": 0,
          "unpricedTokens": 0,
          "meteredExactUsd": 2.0,
          "meteredProxyUsd": 0.5,
          "subscriptionListUsd": 3.0,
          "meteredUsageRows": 1,
          "subscriptionUsageRows": 1,
          "pricingCatalogVersion": "catalog-example"
        },
        "rootOverheadSpend": {
          "tokens": 50,
          "pricedTokens": 50,
          "cacheUnknownTokens": 0,
          "unpricedTokens": 0,
          "meteredExactUsd": 1.0,
          "meteredProxyUsd": 0.0,
          "subscriptionListUsd": 0.0,
          "meteredUsageRows": 1,
          "subscriptionUsageRows": 0,
          "pricingCatalogVersion": "catalog-example"
        },
        "threadCount": 2,
        "delegatedChildThreadCount": 1,
        "rootThreadCount": 1,
        "unlinkedThreadCount": 0,
        "unpricedThreadCount": 0,
        "coverageShares": {
          "attributed": {
            "tokens": 0.6666666666666666,
            "meteredExactUsd": 0.6666666666666666,
            "meteredProxyUsd": 1,
            "subscriptionListUsd": 1
          },
          "overhead": {
            "tokens": 0.3333333333333333,
            "meteredExactUsd": 0.3333333333333333,
            "meteredProxyUsd": 0,
            "subscriptionListUsd": 0
          },
          "unlinked": {
            "tokens": 0,
            "meteredExactUsd": 0,
            "meteredProxyUsd": 0,
            "subscriptionListUsd": 0
          },
          "unpriced": {
            "tokens": 0,
            "meteredExactUsd": null,
            "meteredProxyUsd": null,
            "subscriptionListUsd": null
          }
        }
      }
    ]
  },
  "pagination": {
    "threads": {
      "limit": 500,
      "totalCount": 2,
      "nextCursor": null
    },
    "tasks": {
      "limit": 100,
      "totalCount": 1,
      "nextCursor": null
    }
  }
}
```

Thread spend reuses priced usage for complete, closed UTC days (at most 128
cached days). Each day follows its own usage file generations, host mapping,
active price version, catalog and override files. Thread metadata and native run
links are read from the current snapshot, so new runs do not evict closed-day
usage. Leading and trailing partial UTC days are queried live. Daily regrouping
can change DOUBLE USD sums by up to 1e-9 USD; token and row counts, thread
metadata, and pagination retain exact parity. The v2 response contract is unchanged.
