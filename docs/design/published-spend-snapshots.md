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

Use existing `agg_task_usage` and `agg_usage_daily` facts and the report's
pricing and scope resolution. The ASI Parquet schema stays unchanged.

1. **UTC calendar day.** `totals.today` reports elapsed UTC-day spend with the
   declared window and the verified and estimated amounts below.
2. **Seven completed UTC days.** `totals.prev_7d` adds `days: 7` and `daily_avg`
   with `verified_usd`, `estimate_usd`, `combined_usd`,
   `metered_exact_plus_proxy_usd`, and `exact_plus_proxy_usd`. Divide each
   corresponding period amount by seven, including zero-usage days.
3. **Verified and estimated spend.** Add the following to `totals.today`,
   `totals.prev_7d`, and hourly attribution buckets.

   | Field | Calculation |
   | --- | --- |
   | `verified_usd` | Exact catalog or override metered step spend (`NOT is_turn AND method = 'exact'`). |
   | `estimate_components.metered_proxy_usd` | Metered point estimates (`NOT is_turn AND method LIKE 'proxy:%'`). |
   | `estimate_components.subscription_list_usd` | Subscription list-rate point estimates (`is_turn AND NOT cache_unknown`). |
   | `estimate_usd` | Sum of the two estimate components. |
   | `combined_usd` | `verified_usd + estimate_usd`. |
   | `cache_unknown_usd_range` | Sum of eligible lower and upper USD endpoints as `[low, high]`, or `null` when no row has both rates. |
   | `unpriced_steps`, `unpriced_tokens` | Preserve the existing spend report counting rules. |

   Sum available point amounts, using zero for empty sums. Keep cache-unknown
   ranges outside point amounts. Classify subscription turns separately before
   aggregating the new fields. Executed-model turns can receive `method = 'exact'`
   in [spend pricing](../../crates/semon-asi/src/spend_usage_cost.sql). The
   existing `pricing_coverage.*.by_method.exact` is a pricing-method count.
   Consumers should use `verified_usd` for verified metered spend.
4. **Hourly attribution.** `hourly_attribution` covers `[D, A)` even when the
   requested calendar window differs. Emit elapsed UTC hours in chronological
   order, including empty hours. `bucket` is the UTC hour's ISO 8601 start.
   `start` and `end` are the bucket bounds, with the current hour clipped to
   `A`. Mark that bucket `partial: true`. At an exact hour boundary, omit the
   new zero-length bucket. Each bucket has the costs and counts above plus
   `total_tokens`, `priced_steps`, and `top_scopes`.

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
`as_of`, `generated_at`, and `payload` (the spend `v2` response). Set `as_of`
once before querying and `generated_at` when rendering completes. Prepare all
three sibling `.tmp` files and call `sync_all()` on each before replacing the
published files with `fs::rename()`. Call `sync_dir()` on the containing
directory. Each rename is atomic. Separate route requests can observe adjacent
publish passes during replacement, and a completed pass uses the same `as_of`
and generation across all three files.

**Option A (primary).** Publish from `semon analytics materialize --watch`
under `analytics.lock`, using its thermal pause and resume and systemd watchdog.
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
match the canonical UTC shapes. Bare requests, `?range=today`, `?tz=UTC`,
`?range=today&tz=UTC`, and `?range=today&granularity=hour&tz=UTC` all read
`today-utc.json`. Normalize the omitted granularity on `7d` and `30d` to `day`.
An explicit `date` or `from`/`to` can reuse an existing snapshot when its
resolved dates, timezone, and granularity match the payload. Preserve the
request's selector metadata when reusing that payload. Other explicit dates
and spans, non-UTC timezones, `90d`, and noncanonical granularities use the
existing bounded live DuckDB path.

Canonical reads load the published file through a `FileStamp`-keyed in-memory
`Arc` cache. Target under 10 ms of receiver handling time even on the first read
after restart, before the DuckDB worker warms. This path never invokes DuckDB,
takes `SpendCache` locks, or queues work on the DuckDB pool. Skip
`refresh_report_clock` for published payloads. Keep their `as_of`, generated
time, windows, and projections fixed.

Expose `as_of`, `generated_at`, `snapshot_age_seconds`, `stale`,
`stale_after_seconds`, and `served_from` at the HTTP response root alongside
the existing fields. `snapshot_age_seconds` is elapsed time since `as_of`,
clamped at zero. Set `stale` when age exceeds `stale_after_seconds` (default
900). Use `served_from: "published_snapshot"` for disk-backed responses and
`"live_query"` for the bounded query path, with the live result's evaluation
and completion times. During a delayed publish, serve the last good snapshot
with HTTP 200 and flag it when stale, including across UTC rollover. Use HTTP
503 with `detail: "snapshot_uninitialized"` only when the canonical snapshot
file has yet to be published. Report unreadable or invalid files and keep
serving the last good cached snapshot when available. Return HTTP 500 if an
invalid or unreadable file leaves no usable snapshot.

Keep external cash and quota reconciliation in
[the gateway overlay](../../crates/semon-cli/src/analytics_magpie.rs) outside
the on-disk snapshot. Serve the applicable cached overlay or `null` while
refreshing asynchronously. HTTP snapshot reads never wait for outbound HTTPS.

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
the live path. Check HTTP 503 on an uninitialized store. Verify a paused
publisher serves the last good result through rollover and sets `stale` after
900 seconds without advancing `as_of`. If verification fails, redeploy the
previous receiver and materializer builds. Leave the derived files in place
and preserve the ASI store.

## Review alignment points

1. Confirm the 300-second refresh cadence and 900-second stale threshold.
2. Confirm additive `snake_case` fields in `v2` versus `camelCase`.
3. Confirm the materialize watch publisher (Option A) with the receiver
   background publisher (Option B) available if the timing evidence warrants it.
4. Confirm half-open UTC bounds and UTC-today scope for hourly attribution
   versus a trailing 24-hour window.
