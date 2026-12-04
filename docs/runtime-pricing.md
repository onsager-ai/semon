# Runtime model pricing

Long-running `semon sessions --serve`, `semon sessions --watch`, `semon mcp`,
`semon receive` (server mode), `semon analytics materialize --watch`, and the
Hub server refresh public model reference prices in a background thread at
startup and every **six hours**. A failed fetch retries after 30 minutes.
Foreground reads use an immutable in-memory snapshot and never wait for HTTP.
One-shot commands load local reference data without starting network requests.

`SEMON_PRICING_REFRESH=off` disables network refresh. Local cost recomputation
still runs in long-running processes. `SEMON_PRICING_REFRESH_SECS` accepts a
positive interval in seconds (default 21600). Neither setting enables paid
provider calls or changes provider authentication or application authority.

The public endpoint is <https://models.dev/api.json>; its
[API documentation](https://github.com/anomalyco/models.dev#api) describes a
community-maintained catalog. Prices are estimates, not provider invoices.
The local cache is `models-dev-rate-history.json` in Semon's existing XDG state
directory, or Hub's configured data root. Startup loads the validated observation
cache and adds the bundled, dated Google rates to the effective history. The
bundled `pricing.json` supplies reference metadata for normalization.
Corruption, network errors, invalid prices or
persistence failures retain the previous effective table. Fetches have a
10-second connection timeout, a 30-second total timeout, no redirects and a
16 MiB streaming response limit. A normalized cache is fsynced and atomically
renamed in its directory before it becomes active.

Native `anthropic` and `openai` catalogs are required, with at least two
explicitly priced models per provider. For plain IDs, Claude usage selects
Anthropic and Codex selects OpenAI. Routed IDs normally use the final segment
and accept exact IDs and the existing dated/bracketed aliases. The match must
belong to exactly one provider. An `onsager/codex/<model>` route requires the
exact bare OpenAI ID and a sourced interval covering the step. It uses that
rate as a proxy. Newly listed IDs do not require a release.
Nonnumeric, negative or
nonfinite values in mapped fields and invalid context boundaries reject the
entire v1 update with provider/model/field context. Unknown cost keys and
non-context tiers are ignored; they do not freeze otherwise valid updates.

The optional native `google` catalog contributes standard-tier input, cache
read and output rates through the same v1 importer. A Google valuation requires
the source to qualify the Google provider, exact executed model ID and standard
service tier. The exact catalog ID can also be written as `google/<id>`.
Google lookup has no aliases or cross-provider routing. Use fresh input for the
input category, and count reasoning in output only when the source establishes
that its output counter includes it. Missing billing evidence leaves the total
unknown. Managed Antigravity turns use those standard API list rates as an
estimate for Gemini 4 Neon, Hydrogen and Argon. The bundled history records the
published rates, including Argon's change from introductory to regular rates at
00:00 UTC on December 1, 2026. The latest published rate for each category stays
effective until a subsequent runtime observation begins. The observation cache
keeps its original evidence.
[Google Gemini API pricing](https://ai.google.dev/gemini-api/docs/pricing)

For each category, precedence is valid explicit v1, valid exact-ID Anthropic v2
TTL supplement, same-model bundled value, then unknown. Explicit v1 categories
override bundled categories for the same model, including rows protected from
the HTML synchronizer by `sync: false`. The v2 supplement only maps
`anthropic.models[id].cost.text.input.cache.write.{5m,1h}` and only for exact
Anthropic IDs already present in the merged v1/bootstrap table. A mapped value
must be finite and nonnegative. Long-context TTL values are used only when a v2
context tier has the same explicit threshold as the model's v1 context tier.
Unknown v2 fields, aliases and non-Anthropic rows are ignored. OpenAI generic,
30m and 12h writes remain unmapped to Anthropic TTL categories.

The required endpoint is <https://models.dev/api.json>. Runtime then requests
the optional <https://models.dev/experimental/v2.0/api.json> with the same
10-second connect timeout, 30-second total timeout, no redirects and 16 MiB
streaming cap. A v2 request, parse or schema failure never blocks valid v1
prices. Exact IDs retain their last-known-good v2 TTLs, including their separate
`v2_fetched_at`, until a later valid v2 response replaces them. An invalid v2
entry fails closed for that entry and retains its previous supplement. v1 still
outranks a retained v2 field. The valuation fingerprint includes the interval history, its provenance and the lookup rules. Reobserving unchanged prices leaves it stable.

The TTL split follows models.dev's upstream implementation: `packages/core/src/translate.ts`
reduces cache-write TTLs to the first v1 price, while `packages/core/src/generate-v2.ts`
preserves them. The web build publishes `_experimental_v2.0_api.json` in
`packages/web/script/build.ts`, and `packages/web/src/server.ts` serves it at
`/experimental/v2.0/api.json`. Normalized rows retain per-category
`models_dev`, `models_dev_v2` or `bundled` provenance. `scripts/pricing` and the
weekly price-sync workflow continue maintaining the bundled offline bootstrap;
they are no longer the only way runtime reference prices change.

Context tiers use the explicit `cost.tiers[].tier.size` (for example 272000),
with `context_over_200k` used only without an explicit tier. The observed context boundary is part of each tier rate's identity. The current native
calculator supports one context boundary; updates with multiple context tiers
are rejected rather than flattened. Non-context tiers are ignored. Tier categories fall back to an
authored tier only at the same boundary. Fast mode uses explicit
`experimental.modes.fast.cost` categories for Anthropic and OpenAI, preserving nonuniform rates. Missing
fast categories use only the same model's authored fast fallback. A bundled
multiplier is retained when no explicit fast table is supplied. Missing fast
long-context categories remain unknown unless a same-boundary fallback exists.

The sampled API's generic `cache_write` has no TTL in its API contract. It is
therefore **not** mapped to native five-minute or one-hour writes. Anthropic's
explicit `cache_write_5m`/`cache_write5m` and
`cache_write_1h` fields can map to those categories. OpenAI's generic and 30m/12h
writes never map to them. Bundled Anthropic five-minute/one-hour and web-search
rates remain distinct, with their recorded provenance. Actual usage of an
unavailable category makes the total unknown, never free.

## Execution-time valuation

Initial admission, archive replay, a fresh Index rebuild, and the pending-owner
repricer use the same lookup. Each supported models.dev rate has an interval
for its exact provider, model, category, speed and context threshold. Times
are UTC epoch milliseconds. A successful observation opens an interval at the
observation time. It covers steps at or after that instant and strictly before
its end. A changed or removed rate closes the interval. Reappearance opens a
new one. Unchanged categories keep their first observation, including explicit
zero rates. A context threshold selects a tier. Pricing requires a monetary
rate within the selected tier. A malformed v2 cache-write object or context
size retains the affected supplement at its existing v1 boundary. A valid
response that removes the rate or changes its boundary closes that interval.

Lookup resolves exact IDs and aliases against intervals covering the execution.
An active exact ID takes precedence. If the base ID also has no active rate,
there must be exactly one matching dated alias. Overlapping fallback candidates
leave the estimate unknown.

Only amounts attributed to models.dev enter valuation history. Bundled
fallbacks, model release dates, log ingestion times and the latest fetch date
cannot establish a price for an earlier execution. An earlier effective start
requires evidence for that exact rate and a recorded source for the date. The
HTTP refresher uses first observations exclusively. Without execution
time or a covering interval the list cost is unknown, including for a zero-token
step. Its unused components still cost zero. Known component amounts
and token coverage remain available for partially priced steps. When
`cache_unknown` is true, the step estimate and all its cost components are
unknown. The digest can display a range from all-cached and all-uncached
bounds using the known token counts.

The cache is independent of the Index. Refresh holds a cross-process file lock
from cache read through atomic publication. A corrupt history blocks refresh
until recovered. One-shot commands and refresh-disabled processes read the
same durable history without adding observations. A previous current-price
cache supplies no interval history. An ASI pricing snapshot records the
valuation fingerprint and projects the individual intervals into `dim_price`;
`valid_from` distinguishes separate intervals of the same rate selector.
For `onsager/codex/<model>`, `dim_price` also publishes the mapped interval
with the full gateway ID and `provider = 'proxy:openai'`. `fact_step` retains
the gateway ID and the valuation fingerprint. The digest counts the recorded
amount as a proxy. A change to the lookup rules advances the valuation
fingerprint independently of the cache checksum. Repricing republishes
eligible retained steps and price intervals through normal materialization.

### Backfill rates with dated models.dev evidence

Build a seed with Python 3.11+ from a complete local checkout of the
models.dev catalog branch. Use the commit that put the exact rate on that
branch. Each seed row records a pinned GitHub blob URL, the model TOML path and
the UTC committer timestamp, which also determines the interval start. A change
or removal ends the interval. Unchanged rates keep their original citation.
The cutoff is exclusive. Use `--model provider/model` repeatedly to target the
IDs being verified.

```bash
python3 scripts/pricing/backfill_models_dev_history.py \
  --models-dev-repo "$models_dev_repo" \
  --until "$observation_cutoff_utc" \
  --model openai/gpt-6.2-sol \
  > "$seed"
```

The source builder follows the catalog's v1 projection for text token rates,
context thresholds and fast-mode prices. It also reads explicit Anthropic v2
5-minute and 1-hour cache-write rates. A generic cache-write price supplies
neither TTL. When dated evidence for a category starts later than the execution,
that category remains unpriced.

Copy a verified `models-dev-rate-history.json` into the `semon` subdirectory of
an isolated XDG state directory. Review the seed against the pinned commits
before importing it. The importer checks the citation's shape, path and date
offline. Under the refresh lock, it caps each interval at that selector's first
live observation, or at the cache's last refresh for a selector with no live
observations. It rejects intervals starting at or after the cap and conflicting
overlaps. A seed with the same source citation and rate can extend a previously
backfilled interval into a gap before that cap. The extended interval records
when the later evidence was imported. Live observations keep their original
values and dates.

```bash
XDG_STATE_HOME="$stage_xdg_state" "$semon" pricing backfill-history --input "$seed" --dry-run
XDG_STATE_HOME="$stage_xdg_state" "$semon" pricing backfill-history --input "$seed"
```

Both commands print JSON with counts of intervals added or extended, selectors touched and
preserved live observations, plus the old and proposed or applied valuation
fingerprints. Dry run leaves the history bytes intact. The fingerprint includes
when Semon learns the intervals, so applying later can produce a different
fingerprint from dry run. Reapplying the same seed makes no changes.

Before promoting the staged history, run materialization with an isolated
Index and native inputs, with `XDG_STATE_HOME` pointing at the staged state and
`SEMON_PRICING_REFRESH=off`. Compare `dim_price` and `usd_est` against a
baseline built from the same inputs. Check that execution dates outside the
admitted intervals retain their previous estimates and that `reported_usd`
matches the baseline, including nulls. Reported USD still requires native or
receipt evidence of actual usage. Backfilled rates affect list estimates and
their price dimension only. Existing unverified-route and `group/auto-*`
provenance rules still apply.

### Restore recorded ASI v5 step estimates

ASI materialization can restore historical step estimates from a v5 custody
export produced by the matching v5 binary. Stage an immutable copy of that
export as the real directory `analytics-v5-price-custody` beside the Event Index.
Keep its `export.json`, `analytics-namespace` and `analytics/` layout intact.
The writer verifies the receipt and requires the same analytics namespace and
origin incarnation. Start each comparison from staged state with that producer
identity, isolated native inputs and the same local rate history. For example,
with `materialize_args` a shell array of your isolated native inputs,
`stage_cache` the isolated cache path, and `stage_state` the directory of the
active Event Index resolved from that cache:

```bash
cp -a -- "$v5_export" "$stage_state/analytics-v5-price-custody"
SEMON_PRICING_REFRESH=off XDG_STATE_HOME="$stage_xdg_state" \
  "$semon" analytics materialize --cache "$stage_cache" "${materialize_args[@]}"
"$semon" analytics export "$stage_after_export" --cache "$stage_cache"
```

The writer loads the bundle once at startup. Keep it beside the Index for
later materialization and rebuilds, and restart the writer after changing it.
Only live, priced v5 rows can supply a saved estimate. The native session and
step IDs, execution timestamp, model, usage owner and billing inputs must match.
A fully priced current step keeps its current estimate. Restored steps carry
`custody-v5:<receipt fingerprint>:<v5 price version>` and their four recorded USD
components retain their v5 values and nulls. At session grain the price version
identifies both the current valuation and the custody export when used. The
existing source witness describes the admitted native input. The recovery
supplies step amounts for analytics and adds no rate intervals to `dim_price`.

Before publishing staged output, compare the v5 custody export with a v6 export
from the restored stage. In each export, join `analytics/fact_step/*.parquet`
to `analytics/live/*.parquet` on `(session_uid, _gen)` to select live rows.
Left join all priced v5 rows to the v6 rows on `(session_uid, step_uid)`. Check
that there are no missing or duplicate matches and that every USD estimate and
each of the four component columns match, using null-safe equality. For the
hp-code-2 recovery this must retain 50,490 priced rows totaling $7,593.67 rounded
to cents. Compare unmatched v6 steps with an isolated run without the bundle
to verify that their prices and nulls are identical. Materialize again with
the same staged inputs to verify that the estimates survive replay.

## Retained derived costs

Every newly computed cost records its pricing fingerprint, which includes an
explicit lookup-rules version as well as effective table contents. Increment that
version when alias or provider resolution changes so retained costs are repriced.
Coverage counts tokens with known rates and tokens without rates separately;
web-search requests are not tokens. A separate producer
revisits admitted SQLite indexes in the background. Its cursor and partial
accumulator live in the existing `meta` table and survive restart. Normalized
Codex `native_usage_facts` are replayed in batches of 128 accepted model facts;
`files.codex_native_usage` and `native_usage_dimensions` cost-model/cost-day rows
are replaced together. Native facts, identity outcomes, source receipts,
original references and parser version 27 remain unchanged. No native log is
opened or rescanned to refresh a price.

The producer then handles one Catalog owner per transaction, qualifying its
retained source generations and token totals. It updates the Catalog, matching
history, saved description, Home/Analytics and trace costs from retained usage.
A separate bounded family pass updates trace family totals. Previously captured
reported/computed comparisons become unknown until normal description derivation
recomputes them. Provider-reported historical invoice totals are never repriced.
In-memory description reuse also includes the pricing fingerprint.

The additive SQLite schema-31 pricing projection stores `target_fingerprint`,
phase, cursor and `completed_fingerprint` separately in the existing `meta`
projection. Nullable `files.codex_pricing_fingerprint` and
`session_catalog.pricing_fingerprint` columns are stamped by writer triggers and
the bounded pass; indexes select rows whose stamp differs before payload JSON
is decoded. A completed fingerprint is idle: one read-only metadata query checks
it and the pending queue, without a write transaction or payload decode. The
worker parks on a wake channel while idle; price swaps, stale-owner enqueues and
new index registrations wake it. A five-minute fallback performs only the same
read-only check. The process-local
index registry is capped at 64 entries and retires paths not touched for 30
minutes or whose files have disappeared. An empty registry parks the worker.

Writers enqueue a stale source or Catalog owner in the same SQLite transaction
that saves its retained facts or derived cost. Repricing drains those owners in
bounded transactions and does not revisit unrelated owners. Reads and repeated
index registration do not enqueue work. Selected recomputation admits at most
64 sources and 4096 retained usage facts or normalized dimensions per owner,
with 1 MiB metadata values. Legacy, over-budget, changed-source or incomplete
observations retain their prior cost and older/absent fingerprint. They are not
zeroed or relabeled as current and are reconsidered only after a price change or
a new retained-fact write. Appends onto a restored stale accumulator stay
explicitly unpriced until its retained facts are recomputed. When a one-shot
read combines restored Codex files, it counts tokens from stale files as
unpriced and keeps only amounts verified against the selected fingerprint.
A superseded table
cannot publish further work in the process; an older fetched table cannot roll
back a newer durable job.

If `events.rs` finds a pricing-only in-memory Codex fingerprint mismatch, it
falls back to `SqliteStore::load_file`/`read_one`, restoring the saved index and
retained usage facts from SQLite. It does not reopen or parse the native log
body for a pricing-only change. The asynchronous repricer updates derived costs
from those retained facts.

Activity `cost_by_day` remains a numeric `(UTC day start, USD)` series. Unknown
pricing is represented separately by `unpriced_models` and incomplete-usage
fields; the per-day series may contain a numeric partial amount. Repricing only
replaces a retained day when new retained facts produced that day and otherwise
keeps the existing value, rather than inventing a zero.

Offline unit fixtures cover the adapter, cache failures, retained session and
Home updates, and normalized Codex dimension updates across partial-job reloads.
All Rust compilation, Clippy and tests run in CI under the thermal policy.
