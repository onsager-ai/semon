# Requested-route list estimate pilot

Run the report on the origin using an ASI-query-capable `semon` and its
published analytics snapshot. The pilot starts at **2026-12-01 01:25:00 UTC**.
The window uses the execution timestamp, with an inclusive start and exclusive
end. The report calls the bounded ASI read surface and checks the fingerprint
of the origin's compact, writer-produced models.dev rate history. `semon query
sql` acquires its usual query admission lock and uses temporary scratch space.
The report leaves the published facts and rate history untouched.

```sh
python3 scripts/pricing/requested_route_pilot.py
```

To add verified execution evidence for fixed gateway routes, use the
[origin-local Magpie flags](fixed-gateway-pricing.md).

Run on hp-code-2 for the hp-code-2 pilot. The command defaults to the local
`semon` on `PATH`, its default ASI cache, and
`$XDG_STATE_HOME/semon/models-dev-rate-history.json` (or the standard
`~/.local/state` location). For another origin-local cache, pass `--cache` and
the matching writer-produced `--rates` path. Use `--since` and `--until` with
ISO 8601 UTC timestamps to narrow the report. If the bounded ASI reader
times out or truncates its result, shorten the window and rerun. Keep each
result with its timestamps, ASI snapshot ID and scenario rate fingerprint.

Both coverage percentages use the same denominator. It includes positive
measured tokens from the live, exclusively owned Codex and Claude Code steps
in the window. Codex input is already net of cache reads in ASI. Claude Code
fresh input, cache reads and cache writes are recorded separately. The report
sums each once with output, which already includes reasoning. Copy-owned rows,
zero-token rows, and Antigravity are outside this cohort.

- `verified_token_coverage_pct` counts tokens from Claude Code steps with a
  native, unqualified Claude response model, a complete recorded list estimate
  and a matching observed rate for every used category at execution. The
  rates must match the step's exact model, speed, service tier and context
  tier, and reproduce the recorded amount. Cache writes require a known
  split. When a fast rate applies to the model and service tier at execution,
  speed must be recorded. `verified_native_list_usd` sums those estimates. The
  Codex model label comes from turn configuration. Plain model IDs can also
  belong to gateway sessions, so Codex contributes measured tokens to the
  denominator and needs additional response evidence for verified coverage.
- `requested_route_standard_list_scenario_usd` values only the incremental
  steps that qualify for the scenario. The `onsager/codex/<model>` route
  selects the exact OpenAI catalog ID. The `group/auto-claude-<id>`
  route gives the exact Anthropic catalog ID after removing `group/auto-`, for
  example `claude-opus-5-5` or `claude-sonnet-5-5`. These labels identify the
  requested model. The executed model and gateway response remain unverified.
- `verified_or_scenario_token_coverage_pct` adds the scenario-only tokens to
  the verified numerator. Unknown, unpriced and incomplete rows keep their
  measured tokens in the denominator. A zero denominator yields `null` for
  both percentages. A scenario with no fully valued steps yields `null` USD.

The scenario assumes standard list rates when the source omits speed or
service tier. Explicitly incompatible speed or tier leaves the step unpriced.
Each used billing category needs an observed models.dev interval effective
and already learned at execution time. The observed prompt threshold selects
the context tier, even if that tier has yet to publish monetary rates. A
missing required rate or an unknown nonzero cache-write split leaves the whole
step unpriced.

Either harness can contribute to either route family when the published
counters support the target prices. The OpenAI scenario excludes Claude Code
steps with separate cache writes. The Codex projection omits cache-write TTLs,
so a Codex step can contribute to the Anthropic scenario only when its measured
uncached input is zero. These exclusions leave measured tokens in the shared
coverage denominator.

API versus subscription billing mode, billing region and provider-reported
USD are unavailable in this step snapshot. The report labels billing mode
unknown and reported USD unavailable. Session charges and Antigravity
personal OAuth usage are outside the USD calculations. Use the scenario as a
list-price comparison for this pilot. Keep it out of gateway reconciliation,
production cost rollups and verified coverage.
