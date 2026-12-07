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

The receiver reuses the ASI result for the same inputs for up to 60 seconds
after the query completes. A new snapshot, a UTC hour or requested calendar
boundary, or the Antigravity quota becoming stale invalidates the result.
Rolling totals use the query's evaluation time during that interval.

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
`window.by_scope`, `window.by_lane`, and `window.by_harness_model` include
`prior_exact_usd` for comparisons across the two intervals. Daily averages on
window rows use the seven calendar dates immediately before the requested
interval.

The top-level totals, hourly and daily history, completeness, and Antigravity
quota retain their UTC definitions. Top-level lane, model, route, coverage,
billing, and digest rows use UTC today and the preceding seven completed UTC
dates.

`by_scope` and `window.by_scope` group spend by observed facts. Each key is a
string or null when the fact is unavailable.

| Key | Value |
| --- | --- |
| `host` | Lowercase observed hostname from the origin-to-host map. |
| `workspace` | Matched T3 root thread's workspace, then the matched thread's workspace, then the native session's working directory from its origin index. |
| `repo` | Lowercase canonical ASI repository key, for example `github.com/owner/repo` or an opaque `local-…` key. Semon preserves the host and path components of remote keys. The native session or usage fact takes precedence over a matched T3 thread's key. An empty or unknown key is null. |
| `thread_id` | Recorded root T3 thread ID when the session or turn matches a thread on the unique observed host. When the source has no resolved root, Semon uses the matched thread ID. Standalone sessions have null. |

Each scope row includes `exact_usd`, `metered_exact_usd`,
`metered_exact_plus_proxy_usd`, `antigravity_list_usd`, `exact_plus_proxy_usd`,
`total_tokens`, `unpriced_tokens`, `priced_steps`, `unpriced_steps`, `usd_est`,
`usd_range`, and `prev_7d_daily_avg_usd`. Scopes with usage only in a comparison
period are included with zero current counts and null current estimates. Scope
totals sum to UTC today for `by_scope` and to the requested interval for
`window.by_scope`.

`by_scope_model` groups UTC today's usage by the four scope keys plus `harness`
and `model`. The root thread ID in all three breakdowns lets Ostrom's roster attribute delegated worker spend to its owning Manager thread. Each row includes `total_tokens`, `unpriced_tokens`, `usd_est`, and
`usd_range`. Rows are ordered by descending estimate with nulls last, then by
descending token count and ascending scope, harness, and model.

`by_lane`, `window.by_lane`, and `top_drivers_today` are deprecated and scheduled
for removal after Ostrom Phase 2b switches to roster mapping. Lane attribution
uses the configured lane map first. Set `SEMON_PEERS_FILE` to the absolute
path of an operator-managed peer registry before starting `semon receive` or
running `semon analytics spend` to use the registry's active rows when no map
is configured. The receiver also uses those rows for task and communication
analytics. The pricing digest script accepts `SEMON_PEERS_FILE`, with
`--peers-file` taking precedence. Project matches use T3
workspace evidence. With no T3 workspace, an unknown repository or an
unassigned peers repository can use a Claude or Codex session's working
directory from the native index if the origin has a unique observed hostname.
An explicit repository assignment can supply the lane when project evidence is
unavailable.

`billing_headline` separates metered harness API costs, recorded monthly plans,
and subscription usage valued at list rates. Kiro cache-unknown usage uses a
range from cached to uncached input prices and stays outside the digest
projection ratio. `digest.markdown_lines` contains the same report values in the
CLI's Markdown format.

Magpie usage and quotas share a 60-second cache. The first lookup for a UTC day
waits for a fetch. An expired same-day lookup serves the cached values while a
background refresh runs. Set `SEMON_NO_MAGPIE=1` to
disable the lookup. `SEMON_MAGPIE_URL` and `SEMON_MAGPIE_QUOTAS_URL` override the
HTTPS endpoints. The quota endpoint must share the usage endpoint's origin. The
default read-header file is `~/.config/magpie/semon-read.hdr`. An alternate usage
origin requires `SEMON_MAGPIE_HEADER_FILE`. ASI totals and subscription estimates
remain available during a Magpie outage. Missing metered cash stays null and
unavailable quota headroom is an empty array. Set `SEMON_ANTIGRAVITY_PLAN_USD` to
override the recorded monthly Google AI Ultra price.
