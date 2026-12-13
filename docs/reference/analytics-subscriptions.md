# Analytics subscriptions

Use `GET /api/analytics/subscriptions` on an `asi-query` build of
`semon receive`. Send a read bearer in the `Authorization` header. The route
accepts only GET, takes no query parameters, and sends
`Cache-Control: no-store`. The local command reads the same published Spend
snapshot and prints JSON.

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
  Lane slugs are empty and assignment is `unassigned` because the inputs
  have no verified subscription-to-lane mapping.
- A recognized Antigravity bucket supplies its percentage, window, fetch time
  and any reported reset. A limit of 100 describes the percentage scale.
  The existing Spend stale flag is preserved and the read also checks whether
  the sample is now more than one hour old. A stale or future-dated sample,
  or a sample whose recorded reset has passed, keeps its values under
  `observation` and has null current `used` and `remaining`.
  A null `reset_at` means the source supplied no valid reset timestamp.
- The receiver can include sanitized Magpie quota rows already in Spend's
  in-process cache for the snapshot's UTC day. `gateway_overlay.fetched_at`
  and `stale` describe the complete gateway fetch and its 60-second cache
  age when that provenance is available. Partial refreshes can retain rows
  without a complete fetch timestamp. The existing gateway sanitizer
  publishes one selected quota per provider. It omits account identity,
  window identity and provider observation time. These readings stay
  unassigned with their original reported values under `observation` and
  null current usage and remaining. The standalone CLI has no receiver
  cache and reports `no_cached_overlay`. Reading either entry point starts
  no polling or refresh.
- Burn, lookback and time to exhaustion are null with
  `no_comparable_reading_pair`. A rate needs two compatible provider
  observations from the same quota window. Spend's token counts do not
  supply those observations.

## Money

`billing.window` is the UTC day interval carried by the Spend snapshot.
`verified_metered_usd` is Spend's exact-rate metered telemetry total.
`exact_billed_usd` is null because the inputs cannot verify a billed total.
`subscription_list_equivalent` quotes Spend's list-price valuation as points
or ranges. `recorded_plan_prices` shows the separate monthly and amortized
plan amounts published by Spend. Missing amounts are null. The published monetary figures are provider or fleet totals.
Lane allocation is unavailable.
