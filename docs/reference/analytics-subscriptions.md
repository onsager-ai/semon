# Analytics subscriptions

Use `GET /api/analytics/subscriptions` on an `asi-query` build of
`semon receive`. Send a read bearer in the `Authorization` header. The route
accepts only GET, takes no query parameters, and sends
`Cache-Control: no-store`. An anonymous request receives HTTP 403 with
`error.code = "not_allowed"` and `error.detail = "authorization"`. The local
command reads the same published Spend snapshot and prints JSON.

```sh
semon analytics subscriptions --json --cache PATH
```

The response is [semon-analytics-subscriptions/v1](schemas/analytics-subscriptions-v1.schema.json).
The [synthetic example](fixtures/subscriptions-v1/today-utc.json) shows a stale
Antigravity reading and cached gateway evidence. Pin the schema and fixture
to the same Semon commit when adopting the contract.

## Data and freshness

- The projection reads `analytics/published/spend/today-utc.json` through
  Spend's existing snapshot reader. `spend_snapshot.as_of` and
  `spend_snapshot.stale` describe that publication. A missing snapshot returns
  HTTP 503 with `snapshot_uninitialized`, or a CLI error. The materializer's
  existing Spend publication supplies the file.
- The opaque `subscription_id` identifies the one configured Antigravity
  quota feed in this projection. Its scope is the Semon receiver or local store.
  The ID stays stable across observations and carries no account identity.
  Its canonical `plan_id` is `google_ai_ultra`.
  Lane slugs are empty and assignment is `unassigned` because the inputs
  have no verified subscription-to-lane mapping.
- An Antigravity quota row carries a canonical `bucket_id` and `window`.
  Its measurement uses `observation.source = "antigravity_quota_cache"` and
  the published provider cache fetch time. A limit of 100 describes the
  percentage scale. The projection preserves the published stale flag and
  also marks samples more than one hour old as stale.
- Missing or null resets yield `quota_reset_missing`. Malformed timestamps
  and timestamps at or before the Unix epoch yield `quota_reset_invalid`.
  Both cases return null `reset_at`. A reset at or before evaluation yields
  `quota_reset_elapsed`. Each of these reasons takes precedence over sample
  age. For a valid future reset, a future-dated observation yields
  `observation_in_future` and a stale reading yields `provider_reading_stale`.
  In every case with a reason, the observed values remain under
  `observation` and current `used` and `remaining` are null.
- The receiver can include sanitized Magpie quota rows already in Spend's
  in-process cache for the snapshot's UTC day. `gateway_overlay.fetched_at`
  and `stale` describe the complete gateway fetch and its 60-second cache
  age when that provenance is available. Partial refreshes can retain rows
  without a complete fetch timestamp. The existing gateway sanitizer
  publishes one selected quota per provider. It omits account identity,
  window identity and provider observation time. These readings use
  `observation.source = "magpie_quota_cache"` and keep the reported values
  under `observation`. Their bucket ID, window, provider observation time,
  subscription ID, and current usage and remaining are null. The standalone
  CLI has no receiver cache and reports `no_cached_overlay`. Reading either
  entry point starts no polling or refresh.
- Burn, lookback and time to exhaustion are null with
  `no_comparable_reading_pair`. A rate needs two compatible provider
  observations from the same quota window. Spend's token counts do not
  supply those observations.

## Response limits

The fixed route returns one subscription. The Spend snapshot size limit
bounds the quota input. The projection omits well-formed Antigravity buckets
with unfamiliar IDs and applies the row limit to the recognized buckets.
An observation with no recognized buckets returns an empty quota array and
`no_recognized_quota_bucket`.

| Array | Maximum rows | Allowed keys |
| --- | ---: | --- |
| `subscriptions[0].quotas` | 3 | `gemini-5h` (`5h`), `gemini-weekly` (`weekly`), `3p-weekly` (`weekly`) |
| `gateway_overlay.unassigned_quotas` | 4 | `copilot`, `kiro`, `codex`, `grok` |
| `billing.subscription_list_equivalent` | 4 | `antigravity`, `codex`, `copilot`, `kiro` |
| `billing.recorded_plan_prices` | 4 | `google_ai_ultra`, `codex`, `copilot`, `kiro` (Spend input keys) |

Lane slug arrays are empty. Malformed rows, duplicate recognized keys,
unsupported keys in the gateway or billing arrays, and evidence above these
row limits fail the request with HTTP 500 and `error.code = "internal_error"`.
A recognized Antigravity ID paired with a different window is malformed.
The `error.detail` identifies the input as
`invalid_antigravity_quota_evidence`, `invalid_magpie_quota_evidence`,
`invalid_subscription_list_price_evidence`, or
`invalid_subscription_plan_evidence`. The CLI also returns an error for
invalid evidence.

## Money

`billing.window` is the UTC day interval carried by the Spend snapshot.
`verified_metered_usd` is Spend's exact-rate metered telemetry total.
`exact_billed_usd` is null because the inputs cannot verify a billed total.
`subscription_list_equivalent` quotes Spend's subscription list-price rows.
Spend publishes Kiro's cache-unknown range under `digest.kiro_range`.
`recorded_plan_prices` shows the separate monthly and amortized
plan amounts published by Spend. The Google row carries
`plan_id = "google_ai_ultra"`. Provider rows without a known plan ID carry
null. Missing amounts are null. The published monetary figures are provider
or fleet totals. Lane allocation is unavailable.
