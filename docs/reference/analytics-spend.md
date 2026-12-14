# Analytics spend

`GET /api/analytics/spend` on `semon receive` reports costs from one published
ASI snapshot. It requires a read bearer in the `Authorization` header.
Credential query parameters return HTTP 403.

```sh
semon analytics spend --range 7d --tz Asia/Shanghai --format json
semon analytics spend --format markdown
```

With no arguments, the response uses today's UTC calendar date and hourly
buckets. The response schema is `semon-analytics-spend/v2`.

Canonical UTC requests read snapshots written by the materializer. The
receiver serves them before the DuckDB worker is ready.

| Request | Snapshot |
| --- | --- |
| Bare request or `range=today` with hourly buckets | [today-utc.json](fixtures/spend-v2/today-utc.json) |
| `range=7d` with daily buckets | [7d-utc.json](fixtures/spend-v2/7d-utc.json) |
| `range=30d` with daily buckets | [30d-utc.json](fixtures/spend-v2/30d-utc.json) |

Omit `tz` or set it to `UTC`. Omit `granularity` or set it to the default
shown in the table. Canonical responses send `Cache-Control: max-age=300`,
`served_from: "published_snapshot"`, and `refresh_interval_seconds: 300`.
The receiver returns HTTP 503 with `snapshot_uninitialized` when a file has
yet to be seeded. If a file becomes unreadable or invalid, the receiver serves
its last good cached copy. Without a good copy it returns HTTP 500 with
`code: "internal_error"` and `detail: "snapshot_corrupt"`.

Explicit dates, date spans, other timezones, `range=90d`, and nondefault
granularities use DuckDB and report `served_from: "live_query"`. The receiver
runs one live spend request at a time and returns HTTP 503 with `store_busy`
for a competing live spend request. The spend detail and route queries each
have a 20-second deadline.

`as_of` records the last complete materialization cutoff for the report's
manifest generation and equals `generated_at_utc`. A live request uses its
evaluation time when the generation has no matching watermark.
`evaluated_at` anchors calendar windows and `generated_at` records render
completion. A published response keeps these values and its windows and
projections fixed. At serve time `snapshot_age_seconds` counts elapsed whole
seconds since `as_of` and `stale` becomes true above `stale_after_seconds` (900).
`stale_reason` is an optional root string on canonical published responses.
`"partial_drain_deferred"` means a materialization session drain reported
remaining work against the same completed generation and cutoff as the served
snapshot. A clean pass clears that evidence, even before the next snapshot is
published. Keep the stale banner keyed to `stale`. For this token the banner
can say “The last recorded drain left work pending.” Use a generic stale
message for an absent or unrecognized reason. This evidence cannot establish
that the materializer is currently running or when it will finish.
`overlay_as_of` and `overlay_reason` report external gateway freshness
independently of materialization.

A clean `semon analytics materialize` pass writes
`analytics/materialize-watermark.json` alongside the ASI manifest. Quiet
passes advance that record without replacing Parquet files. With an
`asi-query` build, `semon analytics materialize --watch` writes the three files
under `analytics/published/spend/` at startup once the watermark matches, then
every 300 seconds and at UTC hour rollover. For standalone seeding,
run one unbounded `semon analytics materialize
--publish-spend` with the same cache and machine-selection arguments as the
watch service. Spend publication uses the receiver's local quota cache.

For a binary cutover, run `scripts/deploy_verify.py --seed-first` with the
analytics store and a verified rollback pin. The verifier waits for the
materializer to publish all three snapshots before restarting the receiver.
After restart, it polls `/api/analytics/checkpoints` until
`queryWorkerReady` is `true`; only then does it make the single cold canonical
`/api/analytics/spend` request, run the receive-route verification, and take
five dedicated repeat reads. This keeps the cold disk read separate from
DuckDB query-worker startup inside the shared receiver cgroup. The default
acceptance limits are a cold read below 250 ms
(`--spend-cold-budget-ms 250`), a warm median below 10 ms
(`--spend-warm-p50-budget-ms 10`), and cold CPU at most 20 ms
(`--spend-cold-cpu-budget-ms 20`). Missing CPU measurement fails with this
default CPU budget. For untimed backfill or cursor-migration rollouts,
`--no-spend-budgets` disables all three thresholds while still measuring and
reporting cold and repeat reads; it requires `--seed-first` and conflicts with
individual spend budget options. CPU time comes from `cpu.stat` for the whole
receiver cgroup, so it includes other receiver work during the measurement;
it is reported on success and failure. All measured cold and repeat-read fields
remain in the failure report after rollback.
With `--no-spend-budgets`, the cold read uses `--probe-timeout` instead of
`--cold-spend-timeout`.

A canonical read arriving during roughly the first four seconds after a
receiver restart can take about 200 ms while the DuckDB query worker boots
inside the shared cgroup CPU quota. This is a known startup cost, not a defect.
The verifier waits for `queryWorkerReady` before measuring its cold read to
keep that startup cost out of the cold disk-read measurement.

Releases that bump persisted cursor versions, such as a `CURSOR_VERSION` change
that triggers a one-time telemetry backfill, need a longer seed deadline. Set
`--seed-timeout-secs 600` for those releases.

The verifier reports the cold timing, the minimum, median, and maximum of five
repeat reads, the publication log entry, and the installed SHA-256. Set
`CANDIDATE_SHA256` and
`ROLLBACK_SHA256` to the verified digests before running the command.

```sh
python3 scripts/deploy_verify.py \
  --base-url https://example.org --token-file /srv/semon/read.token \
  --binary /srv/semon/bin/semon --candidate /srv/semon/bin/semon-candidate \
  --rollback /srv/semon/bin/semon-rollback \
  --expected-candidate-sha256 "$CANDIDATE_SHA256" \
  --expected-rollback-sha256 "$ROLLBACK_SHA256" \
  --seed-first --analytics-store /srv/semon/analytics-store \
  --exclude-machine machine-0000000000000001
```

Repeat `--exclude-machine` to omit additional received machine enrollments
from materialization without deleting their files. The seed service must
already use `--machines`. The default seed unit is
`semon-materialize-daemon.service`. Use `--seed-unit` for a different user
service or `--seed-timeout-secs` to change the 360-second deadline. With
exclusions or environment settings, the verifier updates the seed unit's
`70-spend-snapshots.conf` user drop-in as needed. If cutover fails, it restores
the drop-in and binary and restarts both units.

The linked golden envelopes use synthetic usage for a complete and a partial
UTC hour. Their `payload` conforms to the
[v2 additions JSON Schema](schemas/analytics-spend-v2-additions.schema.json).
See the [publication design](../design/published-spend-snapshots.md) for file
layout and rollout verification.

| Query parameter | Accepted values |
| --- | --- |
| `range` | `today`, `7d`, `30d`, or `90d`. The final date is today in the requested timezone. |
| `date` | One calendar date in `YYYY-MM-DD` format. |
| `from`, `to` | An inclusive span of 1 to 90 calendar dates in `YYYY-MM-DD` format. Supply both. |
| `granularity` | `hour` or `day`. Defaults to hourly for spans up to two days. Hourly spans can cover up to seven days. |
| `tz` | `UTC`, an IANA timezone such as `Asia/Shanghai`, or a signed offset in `HH:MM` format. Encode a leading plus as `%2B` in an HTTP query. |

Use one of `range`, `date`, or `from` and `to`. Invalid or repeated parameters
return HTTP 400 with `invalid_argument`. Named timezones use the host IANA
database and `zdump`. Hour labels include their UTC offset so the two hours
during a fall transition have distinct labels.

The `window` contains the requested calendar interval and the immediately
preceding interval of the same number of calendar dates. Both include ASI
estimates and token counts. `window.buckets` lists elapsed buckets in
chronological order and marks the in-progress bucket `partial`.
`window.by_scope` and `window.by_harness_model` include
`prior_exact_usd` for comparisons across the two intervals. For `range=today`,
`window.prior_comparable` and `prior_exact_usd` cover yesterday from local
midnight through the same elapsed time since local midnight as `as_of`, capped
at today's local midnight across daylight-saving transitions. Multi-day ranges and explicit
dates compare full prior calendar intervals. Daily averages on window rows use
the seven calendar dates immediately before the requested interval.

The top-level totals, hourly and daily history, completeness, and Antigravity
quota retain their UTC definitions. Top-level scope, model, route, coverage,
billing, and digest rows use UTC today and the preceding seven completed UTC
dates.

Each spend total declares its `window` with `kind`, `tz`, `start`, `end`, and
`as_of`. The three rolling windows (`24h`, `7d`, and `30d`) end at `as_of`.
The calendar totals are `today`, `same_time_yesterday`, and `prev_7d`. The
last covers the seven completed UTC dates and reports `days: 7` and a
`daily_avg` calculated across all seven days, including days with no usage.
The top-level calendar window resolves its start and end in the requested
timezone and clips the end to `as_of`. Bounds are rendered as UTC timestamps.

`verified_usd` sums exact metered spend. `estimate_usd` sums the metered proxy
and subscription list-price parts of `estimate_components`. `combined_usd`
adds the verified and estimated amounts. Some known-cache estimates come from
digest rates when catalog pricing is absent. Counts for unpriced steps and
tokens still use catalog and override availability. `pricing_coverage.*.by_method.exact`
also includes catalog-priced subscription turns. Use `verified_usd` for the
verified metered amount.

`cache_estimated_usd` is the separate **Estimated (cache split from backtest)**
amount. It values exclusive cache-unknown usage with the step's model, dated
catalog rates, service tier, speed, and context threshold. Semon applies a
token-weighted cohort split to unknown input and adds the observed output and
other priced components. A target with a same-family donor still uses its own
rates. Semon omits the amount when no point is available and emits zero when
eligible usage has a zero valuation. `usd_estimated` is true when the row has a
cache point. The point is separate from `verified_usd`, `estimate_usd`,
`combined_usd`, `metered_exact_plus_proxy_usd`, `exact_plus_proxy_usd`, known-cache
`usd_est`, and subscription or cash amounts.

`cache_unknown_steps` and `cache_unknown_tokens` count all cache-unknown usage.
The optional `cache_estimated_steps` and `cache_estimated_tokens` count usage with
a point. `cache_range_only_steps` and `cache_range_only_tokens` count usage with a
band and no point. The remaining cache-unknown usage lacks both. Scope,
scope/model, harness/model, route, period and bucket rows expose these counts
for their respective usage. `totals.prev_7d.daily_avg.cache_estimated_usd`
divides the previous seven completed UTC days' point by seven when available.

`cache_unknown_usd_range` is drill-in metadata. Its lower and upper endpoints
use the cheapest and most expensive available input rates, including cache
writes. Both endpoints add observed output, cache reads, cache writes, and web
fees. Observed writes with an unknown TTL split use the cheaper of the 5-minute
and 1-hour rates for the lower endpoint and the more expensive rate for the
upper endpoint. Semon reports these writes as a range when both rates are available.
Standard digest token rates can cover missing catalog token charges for
eligible usage. Web fees require a catalog rate. The endpoints cover only
usage with rates for all observed components and both endpoints, including usage
with a point. Amounts are rounded to 12 decimal places. The range is null when
no usage has both endpoints.
`usd_range` on breakdown and route rows denotes the same range.

`window.cache_estimation` lists the selected window's cohorts. For UTC today
and the preceding completed week, see
`pricing_coverage.{today,prev_7d}.cache_estimation`. Each row identifies the
harness, target model and donor, with `basis` set to `direct_model` or
`same_family`, the start and exclusive end of the seven-day UTC training
window, and that cohort's cost and coverage. A window with several contributing
models can have several rows. Coverage methods report points as
`cache_estimated:<donor_model>` and report range-only usage as `range`.

The bundled cohorts use checked, token-weighted known splits. Opus, Sonnet and
Haiku transfers stay within their respective Claude families. GPT-6.1 Terra
uses GPT-6.1 Sol shares from the same model generation. Additional direct GPT
cohorts use their own checked known-split samples. Models without a defensible
cohort or sufficient target rates have no point. The direct Opus 5.5
`historical_error` records the guarded backtest's 20.7% aggregate error magnitude
for December 2–5, 2026 UTC. Its estimate was 20.7% above recorded usage cost in
that sample. This historical result does not provide a confidence interval.

`hourly_attribution` lists every elapsed UTC hour of today, independent of the
requested calendar window. Empty hours have zero costs and counts. The
in-progress hour ends at `as_of` and has `partial: true`. Each hour includes up
to five observed scope and model rows ordered by the sum of known-cache and
cache-estimated points, upper cache-unknown bound, and token count, all
descending. Scope keys, harness, and model break ties in ascending order.

`by_scope` and `window.by_scope` group spend by observed facts. Each key is a
string or null when the fact is unavailable.

| Key | Value |
| --- | --- |
| `host` | Lowercase observed hostname from the origin-to-host map. |
| `workspace` | Matched T3 root thread's workspace, then the matched thread's workspace, then the native session's working directory from its origin index. |
| `repo` | Lowercase canonical ASI repository key, for example `github.com/owner/repo` or an opaque `local-…` key. Semon preserves the host and path components of remote keys. The native session or usage fact takes precedence over a matched T3 thread's key. An empty or unknown key is null. |
| `thread_id` | Recorded root T3 thread ID when the session or turn matches a thread on the unique observed host. When the source has no resolved root, Semon uses the matched thread ID. Standalone sessions have null. |

Each scope row includes `lane` (the configured `LaneMap` result, or null when
unattributed), `exact_usd`, `metered_exact_usd`,
`metered_exact_plus_proxy_usd`, `antigravity_list_usd`, `exact_plus_proxy_usd`,
`total_tokens`, `unpriced_tokens`, `priced_steps`, `unpriced_steps`, `usd_est`,
`usd_range`, and `prev_7d_daily_avg_usd`. Scopes with usage only in a comparison
period are included with zero current counts and null current estimates. Scope
totals sum to UTC today for `by_scope` and to the requested interval for
`window.by_scope`.

`by_harness_model` returns one row per `(harness, model)` identity. If that
model has both known-cache and cache-unknown usage, the row combines its known
amounts and token/step counts, reports cache-unknown usage through
`cache_unknown_steps`, `cache_unknown_tokens` and the separate
`cache_unknown_usd_range`, and keeps unpriced usage in `unpriced_steps` and
`unpriced_tokens`. `cache_unknown` is true when any usage in the combined row
has an unknown cache split. It does not make the row's exact amount exact for
all its usage.

`by_scope_model` groups UTC today's usage by the four scope keys plus `harness`
and `model`. Each row exposes `exact_usd`, `priced_steps`, and `unpriced_steps`
alongside the estimate, range and token coverage. The root thread ID in all
three breakdowns lets Ostrom's roster attribute delegated worker spend to its
owning Manager thread. Each row includes `total_tokens`, `unpriced_tokens`, `usd_est`, and
`usd_range`. Rows are ordered by descending estimate with nulls last, then by
descending band upper endpoint, descending token count, and ascending scope,
harness, and model. Scope and harness/model breakdowns retain their key order.

For spend, task and communication analytics, set `SEMON_PEERS_FILE` to the absolute
path of an operator-managed peer registry before starting `semon receive`.
An explicitly configured lane map takes precedence. The pricing digest script
also accepts `SEMON_PEERS_FILE`, with `--peers-file` taking precedence.

`billing_headline` separates metered harness API costs, recorded monthly plans,
and subscription usage valued at list rates. Kiro's cache-unknown usage is
valued separately under `digest.kiro_range`. Cache-unknown usage stays outside
the digest projection ratio. `digest.markdown_lines` shows the separate cache
point and labels its backtest basis. Its top drivers are the three highest-ranked
`by_scope_model` rows, labelled with the observed repository,
workspace, or host when available, followed by the harness and model.

Magpie usage and quotas share a 60-second cache. The receiver starts a
background fetch on the first lookup for a snapshot's UTC day and serves
the ASI report while the fetch runs. An expired same-day lookup uses the last
gateway sample while refreshing. The spend CLI waits for its first fetch.
Set `SEMON_NO_MAGPIE=1` to
disable the lookup. `SEMON_MAGPIE_URL` and `SEMON_MAGPIE_QUOTAS_URL` override the
HTTPS endpoints. The quota endpoint must share the usage endpoint's origin. The
default read-header file is `~/.config/magpie/semon-read.hdr`. An alternate usage
origin requires `SEMON_MAGPIE_HEADER_FILE`. ASI totals and subscription estimates
remain available during a Magpie outage. Missing metered cash stays null and
unavailable quota headroom is an empty array. Set `SEMON_ANTIGRAVITY_PLAN_USD`
on the materializer and receiver to override the recorded monthly Google AI
Ultra price for both published and live reports.

The root `overlay_as_of` reports when the applied gateway sample was fetched.
`overlay_reason` is null for a complete sample and otherwise reports
`refreshing`, `unavailable`, or `unconfigured` with a null timestamp.

## v2 changelog

- Fixed `window.prior_comparable` and `prior_exact_usd` for `range=today`, which
  previously covered the full 24-hour calendar day of yesterday by mistake.
  They now cover yesterday from local midnight through the same elapsed time
  since local midnight as `as_of`, capped at today's local midnight across DST
  transitions. The `semon-analytics-spend/v2` schema is unchanged.
- Spend periods and buckets use half-open `[start, end)` membership. An event
  exactly at the start is included, and an event exactly at the end is
  excluded. At an exact hour boundary, the next zero-length bucket is omitted.
- Added declared windows, the seven-day baseline, verified and estimated
  amounts, UTC-hour attribution, and freshness metadata. Priced gateway alias
  rows are counted as proxies in pricing coverage.

- Canonical UTC routes serve materialized snapshots with fixed report clocks.
  Freshness age and gateway overlay state are evaluated when the receiver
  serves the report.

Thread-level separated spend and diagnostic task windows are documented in
[Analytics tasks](analytics-tasks.md).

### Refreshing cache split cohorts

The collector and snapshot publisher use the profile values bundled with the
binary. Refresh them through a reviewed change after running the owner-local
guarded backtest with new UTC cutoffs against a pinned, complete analytics
snapshot. The run needs the snapshot's published fact-step partitions and their
live maps, dated price catalog and evidence-matched overrides. Keep the
complete-day training window strictly before each held-out test date. Admit
exclusive, known-split steps and reject cache-capable Claude/GPT samples with
positive input and all cache components zero. Require at least 200 training
steps per cohort, confirm its shares sum to one, and use the held-out known
costs to check the result. Update only the reviewed shares, UTC training dates
and historical error metadata. Keep inputs, raw evidence and reports in
owner-local storage.

## Daily spend by Ostrom lane

`GET /api/analytics/spend/lane-daily` accepts a receiver read bearer in the
`Authorization` header. It reads the published UTC 30-day lane series and
accepts no query arguments. See the
[response schema](schemas/analytics-spend-lane-daily-v1.schema.json) and
[synthetic rollover example](fixtures/spend-lane-daily-v1/30d-utc.json).

The report has one entry for each calendar date, oldest first. The dates follow
`evaluated_at`; `as_of` is the actual complete materialization cutoff for
`manifest_generation`, and `generated_at` records report generation time.
`window.start` and `window.calendar_end` bound the declared calendar interval.
Usage belongs to the half-open interval `[window.start, window.end)`, where
`window.end` is the cutoff clipped to the calendar interval. A day is `complete`
when the cutoff reaches its end, `partial` when the cutoff is inside the day,
and `unobserved` when the cutoff is at or before its start. An empty `lanes`
array means no recorded usage in the observed portion of the day. An unobserved
day has an empty array and supplies no zero-spend observation.

The materializer aggregates every scope using the same Spend pricing inputs.
Configure the publisher's existing `SEMON_LANE_MAP` with a `canonical_lanes`
object that maps the exact lane labels emitted by its thread, project, or
repository mappings to canonical Ostrom slugs. Map a slug to itself when it
already appears as a label. For example, `"canonical_lanes": {"Example lane":
"example-lane", "other-lane": "other-lane"}` declares two trusted labels.
The publisher uses `unassigned` when there is no trusted slug for a scope.
It ignores host/workspace matches when the hostname identifies multiple origins.

`lane_map_revision` is the SHA-256 digest of the effective canonical slug map
and the thread, project, and repository mappings with their keys sorted.
Whitespace, key order, and unrelated configuration do not affect the digest.
The revision is `unconfigured` when there are no valid canonical slug mappings.
The next successful publication picks up map edits even if
`manifest_generation` and `as_of` stay the same. The receiver serves the
revision recorded in the snapshot. Only dates, canonical slugs, pricing,
coverage counts and publication metadata appear in the report.

USD values are nullable when no qualifying valuation contributes. Verified
metered USD, metered proxy estimates, subscription list estimates and the
cache-unknown range are reported separately. `usd_est` is Spend's known-cache
point estimate. The lane series includes the range for cache-unknown usage
with both endpoints and leaves cohort point estimates to the Spend report.
`priced_steps`, `unpriced_steps` and
`unpriced_tokens` use the same catalog and override coverage as Spend.
`usage_rows` counts included usage facts, including subscription turns. The
series includes no allocated subscription fees or gateway billing overlay.
Compare lane amounts with the corresponding Spend fields over identical UTC
bounds and the same `as_of`. Spend's `totals.30d` uses a rolling interval,
while the lane series follows the UTC calendar. Spend's estimate components
report zero where a lane component with no contributing valuation is null.
The point estimate can include a fallback rate where the older catalog-priced
totals have no value.

The watch publisher refreshes the lane series after the existing Spend and
context alert work, on a five-minute schedule with UTC hour-boundary refreshes.
`materialize --publish-spend` also attempts the lane publication. Its batch
query and file have independent 4 MiB and 16 MiB caps. Failure leaves the last
good file available. Consumers can check its cutoff, generation and freshness
against the main Spend report when comparing results.
