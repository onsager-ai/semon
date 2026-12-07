# Published spend snapshots

Status proposed. The [spend reference](../reference/analytics-spend.md) describes
the current API.

## Problem and goal

Canonical `/api/analytics/spend` requests can wait for foreground DuckDB work
on a cache miss. The temporary 20-second deadline gives cold queries headroom,
but concurrent requests can still contend on CPU-throttled receivers. Publish
the canonical reports ahead of requests, declare the interval behind each
total, and give hourly budget-alert consumers the daily total, seven-day
baseline, verified and estimated spend, and hourly attribution from ASI.

Keep `schema: "semon-analytics-spend/v2"`. Add fields in `snake_case` and
preserve existing fields, types, and defaults so metrics scrapers, hourly
budget-alert consumers, dashboard API clients, and deploy verification probes
can upgrade independently. Legacy `v1` remains frozen outside Semon.

## Declared windows

Each period in `totals` gets `window` with `kind`, `tz`, `start`, `end`, and
`as_of`. All timestamps are ISO 8601 UTC with a `Z` suffix. Use half-open
`[start, end)` membership (`ts >= start AND ts < end`) throughout, including
the existing period SQL where inclusive comparisons currently apply. Let `A`
be the report's `as_of`, and `D` be UTC midnight on its date.

| Total | `kind` | `tz` | `start` | `end` | `as_of` |
| --- | --- | --- | --- | --- | --- |
| `today` | `calendar` | `UTC` | `D` | `A` | `A` |
| `prev_7d` | `calendar` | `UTC` | `D - 7 days` | `D` | `A` |
| `24h` | `rolling` | `UTC` | `A - 24 hours` | `A` | `A` |
| `7d` | `rolling` | `UTC` | `A - 7 days` | `A` | `A` |
| `30d` | `rolling` | `UTC` | `A - 30 days` | `A` | `A` |
| `same_time_yesterday` | `calendar` | `UTC` | `D - 1 day` | `A - 1 day` | `A` |

Keep `totals.prev_7d` after computing the baseline and projection. The existing
`totals.eod_projection` derives from `today` and `prev_7d`.

The top-level `window` keeps its existing date labels and adds `kind: "calendar"`,
`start`, `end`, and `as_of`. Its `tz` is the requested timezone. Resolve `start`
from the first local midnight and clip the midnight after the final date to
`A`. If `A` precedes the interval, use `end = start` for the empty interval.
For `?range=7d&tz=UTC`, the top-level bounds are `[D - 6 days, A)` and
`totals.7d.window` is `[A - 7 days, A)`.

## Budget-alert fields

Use existing `agg_task_usage`, `agg_usage_daily`, and `fact_turn` (via
`_asi_spend_turn_cost`) as read inputs, with the report's pricing and scope
resolution. The ASI Parquet schema stays unchanged.

1. **UTC calendar day.** `totals.today` reports elapsed UTC-day spend with the
   declared window and the verified and estimated amounts below.
2. **Seven completed UTC days.** `totals.prev_7d` adds `days: 7` and `daily_avg`
   with `verified_usd`, `estimate_usd`, `combined_usd`,
   `metered_exact_plus_proxy_usd`, and `exact_plus_proxy_usd`. Divide each
   corresponding period amount by seven, including zero-usage days.
3. **Verified and estimated spend.** Add the following to `totals.today`,
   `totals.prev_7d`, and hourly attribution buckets.

   | Field | Calculation | Rows |
   | --- | --- | --- |
   | `verified_usd` | `COALESCE(SUM(exact), 0.0)` | `NOT is_turn AND exact IS NOT NULL` |
   | `estimate_components.metered_proxy_usd` | `COALESCE(SUM(estimate), 0.0)` | `NOT is_turn AND exact IS NULL AND NOT cache_unknown AND estimate IS NOT NULL` |
   | `estimate_components.subscription_list_usd` | `COALESCE(SUM(estimate), 0.0)` | `is_turn AND NOT cache_unknown AND estimate IS NOT NULL` |
   | `estimate_usd` | `metered_proxy_usd + subscription_list_usd` | The two estimate partitions above |
   | `combined_usd` | `verified_usd + estimate_usd` | All three point-amount partitions above |
   | `cache_unknown_usd_range` | `[SUM(low), SUM(high)]`, or `null` when no row qualifies | `cache_unknown AND method = 'range'` |
   | `unpriced_steps` | `COALESCE(SUM(row_count), 0)` | `NOT is_turn AND usd IS NULL` |
   | `unpriced_tokens` | `COALESCE(SUM(tokens), 0)` | `usd IS NULL` |

   Like `metered_exact_usd`, `verified_usd` sums exact catalog or override
   spend for metered steps and excludes gateway proxies and subscription turns.
   [Read pricing](../../crates/semon-asi/src/read_pricing.rs) excludes
   `onsager/codex/*`, `onsager/auto/*`, and `group/auto-*` from `exact`.
   The metered estimate partition includes point estimates for those gateway
   models and fallback-estimated metered steps. The partitions count every
   metered point amount once. Align
   [spend pricing](../../crates/semon-asi/src/spend_usage_cost.sql) with that
   boundary by classifying priced `is_alias` rows (`group/auto-*` and
   `onsager/auto/*`) under `proxy:*`.

   For subscription turns, `estimate` includes list-priced amounts reported
   by `antigravity_list_usd` and digest-rate fallback amounts. Executed-model
   turns can have `method = 'exact'` and belong to the subscription estimate
   partition when priced. `pricing_coverage.*.by_method.exact` is an aggregate
   object with `tokens`, `usd_est`, `usd_range`, `cache_unknown_usd_range`,
   `cache_unknown_tokens`, and `cache_unknown_steps`. Use `verified_usd` for
   verified metered spend. The unpriced counts continue to use the existing
   `usd`-based counting rules.
4. **Hourly attribution.** `hourly_attribution` covers `[D, A)` even when the
   requested calendar window differs. Emit elapsed UTC hours in chronological
   order, including empty hours. `bucket` is the UTC hour's ISO 8601 start.
   `start` and `end` are the bucket bounds, with the current hour clipped to
   `A`. Mark that bucket `partial: true` and completed buckets `partial: false`,
   as in `window.buckets`. At an exact hour boundary, omit the new zero-length
   bucket. Each bucket has the costs and counts above plus `total_tokens`,
   `priced_steps`, and `top_scopes`.

   Derive hourly groups from `compact_facts` in the
   [spend breakdown query](../../crates/semon-cli/src/analytics_spend_breakdowns.sql).
   Preserve hour and pricing-class detail for UTC-today facts even in day-grain
   reports. Apply time bounds to facts before compaction. Group by the existing
   `host`, `workspace`, `repo`, and `thread_id` scope keys. Return at most five
   scope rows per hour with their keys, verified and estimated USD, cache band,
   and token count. Order by descending `verified_usd + estimate_usd`, then
   descending band upper endpoint (nulls last), then descending `total_tokens`.
   Break remaining ties by the scope keys ascending, nulls last.

## Published snapshots

Render the three canonical UTC reports against one ASI manifest generation,
one pricing input set, and one `as_of` per publish pass.

| File | Canonical request parameters |
| --- | --- |
| `today-utc.json` | `range=today&granularity=hour&tz=UTC` |
| `7d-utc.json` | `range=7d&granularity=day&tz=UTC` |
| `30d-utc.json` | `range=30d&granularity=day&tz=UTC` |

Write under `{store_root}/analytics/published/spend/` with mode `0700` on the
spend directory and `0600` on each file. Each JSON envelope carries
`schema_version` (initially `1` for this file format), `manifest_generation`,
`as_of`, `generated_at`, `payload` (the spend `v2` response), and `route_inputs`.
During publication, use
[the route query](../../crates/semon-cli/src/analytics_spend_routes.sql) to
produce the UTC-today `RoutePayload` and extend it to include the compact
today and week (`prev_7d`) method summaries used by the billing overlay.
Retain the harness, model, method, cache status, and cost aggregates in those
summaries for route attribution and subscription valuation.
Store the route payload and both summaries in `route_inputs` alongside
`payload` in the same file. Set `as_of` once before querying and `generated_at`
when rendering completes. Prepare all three sibling `.tmp` files and call
`sync_all()` on each before replacing the published files with `fs::rename()`.
Call `sync_dir()` on the containing directory. Each rename is atomic.
Separate route requests can observe adjacent
publish passes during replacement, and a completed pass uses the same `as_of`
and generation across all three files.

**Option A (primary).** Publish from `semon analytics materialize --watch`
under `analytics.lock`, using its thermal pause and resume and systemd watchdog.
Use the same local quota cache path as the receiver. Preserve existing lane-map
input behavior until the separately queued removal of deprecated `by_lane`
fields and their lane-map input.
Publish the initial set once inputs are ready. Coalesce materialization and
price changes on a 300-second debounce. Refresh at least every 300 seconds in
steady state and schedule a refresh at UTC hour and day rollover, even with
unchanged inputs. Coalesce triggers that fall on the same pass. Failed or
delayed renders leave the last published files available.

**Option B.** If wall-clock tests on CPU-throttled hosts show Option A cannot
meet the refresh budget, move the same publisher and atomic files to a dedicated
background loop in `semon receive`. Use one publisher per store.

## HTTP serving and freshness

After existing authorization and parameter validation, normalize defaults and
match only `range=today|7d|30d` with `tz=UTC` and the corresponding default
granularity. Bare requests, `?range=today`, `?tz=UTC`,
`?range=today&tz=UTC`, and `?range=today&granularity=hour&tz=UTC` all read
`today-utc.json`. Normalize the omitted granularity on `7d` and `30d` to `day`.
Explicit `?date=` and `?from=&to=` queries, non-UTC timezones, `range=90d`,
and noncanonical granularities use the bounded DuckDB path and report
`served_from: "live_query"`. This keeps `?date=<yesterday>&tz=UTC` from
returning a stale partial-day snapshot across UTC rollover while the publisher
is paused.

Canonical reads load the published file through a `FileStamp`-keyed in-memory
`Arc` cache. Target under 10 ms of receiver handling time even on the first read
after restart, before the DuckDB worker warms. This path never invokes DuckDB,
takes `SpendCache` locks, or queues work on the DuckDB pool. Skip
`refresh_report_clock` for published payloads. Keep their `as_of`, generated
time, windows, and projections fixed.

Expose `as_of`, `generated_at`, `snapshot_age_seconds`, `stale`,
`stale_after_seconds`, and `served_from` at the HTTP response root alongside
the existing fields. Root `generated_at_utc` remains equal to `as_of`, the
evaluation time used by existing `v2` consumers. `generated_at` records
render completion time. `snapshot_age_seconds` is elapsed time since `as_of`,
clamped at zero. Set `stale` when age exceeds `stale_after_seconds` (default
900). Use `served_from: "published_snapshot"` for disk-backed responses and
`"live_query"` for the bounded query path, with the live result's evaluation
and completion times. During a delayed publish, serve the last good snapshot
with HTTP 200 and flag it when stale, including across UTC rollover. Use HTTP
503 with `detail: "snapshot_uninitialized"` only when the canonical snapshot
file has yet to be published. Report unreadable or invalid files and keep
serving the last good cached snapshot when available. Return HTTP 500 with
`code: "internal_error"` and `detail: "snapshot_corrupt"` if an invalid or
unreadable file leaves no usable snapshot. Add the `snapshot_corrupt` detail
mapping in [`asi_reply`](../../crates/semon-sessions/src/viewer.rs).

At HTTP serve time, `semon receive` applies the
[external gateway overlay](../../crates/semon-cli/src/analytics_magpie.rs)
in memory over `payload` and `route_inputs`. The overlay is non-blocking and
uses cached gateway data or `null` while refreshing asynchronously. Target
under 1 ms for the overlay with zero DuckDB queries. Update `by_route`,
`billing_headline.metered_cash`, `billing_headline.subscription_list_equivalent`,
`quota_headroom`, and `digest.markdown_lines` in the served response.

## Observability and rollout

Emit `spend_snapshot_published` on stderr after a successful publish pass with
`as_of`, `generated_at`, `manifest_generation`, and publish duration. Metrics
scrapers can derive `semon_spend_snapshot_as_of_timestamp_seconds`,
`semon_spend_snapshot_age_seconds`, and `semon_spend_snapshot_stale` from the
response.

Seed all three files before enabling canonical snapshot serving. Extend
[deploy verification](../../scripts/deploy_verify.py) to check HTTP 200, `v2`,
`served_from`, freshness, and declared bounds for the default and canonical
aliases. Exercise the first read after receiver restart and confirm it succeeds
within the read target before DuckDB warmup, with an ad-hoc query still using
the live path. Check HTTP 503 on an uninitialized store and HTTP 500 on a
corrupt snapshot with no usable cached copy. Verify a paused publisher serves
the last good result through rollover and sets `stale` after 900 seconds
without advancing `as_of`. Confirm an explicit UTC date for yesterday uses the
live path across that rollover. If verification fails, redeploy the previous
receiver and materializer builds. Leave the derived files in place and preserve
the ASI store.

## Review alignment points

1. Confirm the 300-second refresh cadence and 900-second stale threshold.
2. Confirm additive `snake_case` fields in `v2` versus `camelCase`.
3. Confirm the materialize watch publisher (Option A) with the receiver
   background publisher (Option B) available if the timing evidence warrants it.
4. Confirm half-open UTC bounds and UTC-today scope for hourly attribution
   versus a trailing 24-hour window.
