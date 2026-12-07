# Analytics checkpoint monitoring

`GET /api/analytics/checkpoints` reports publication freshness for the
read-authorized analytics Viewer. The `semon-analytics-checkpoints/v1` response
includes `inventoryWalks`, with one row per warehouse origin.

`queryWorkerReady` is false until the receiver's warm query pool has opened
its first DuckDB connection. The startup worker also prepares the default
spend report views when a store has been published. A Viewer without a warm
pool reports true.

| Field | Meaning |
| --- | --- |
| `origin` | Stable analytics origin namespace. Use this to track counters across scrapes. |
| `host` | Host label used for the origin's source freshness rows. |
| `started` | Cumulative full inventory walks with a committed first page, including cold starts. |
| `fallbacks` | Subset of starts caused by an existing checkpoint that cannot resume. |
| `lastStartedAt` | UTC timestamp of the latest recorded start, or null. |
| `lastFallbackAt` | UTC timestamp of the latest recorded fallback, or null. |

Use an increase in `fallbacks` per origin over the daily window to alert on
unexpected full walks. The first inventory page publishes the counter with its
checkpoint. Resuming that walk keeps the same count. An older checkpoint starts
with zero recorded walks when the writer first reads it. A store restore or
reset can reset the counters.

The writer logs `full_inventory_fallback` with `origin` and `reason` before
walking the warehouse. Cold starts log `full_inventory_start`. An attempt that
fails before its first page commits is visible in the log. Unsupported or
unreadable SQLite Index state is reported as an error.
