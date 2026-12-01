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

Run on hp-code-2 for the hp-code-2 pilot. The command defaults to the local
`semon` on `PATH`, its default ASI cache, and
`$XDG_STATE_HOME/semon/models-dev-rate-history.json` (or the standard
`~/.local/state` location). For another origin-local cache, pass `--cache` and
the matching writer-produced `--rates` path. Use `--since` and `--until` with
ISO 8601 UTC timestamps to narrow the report. If the bounded query times out
or truncates the measured rows, shorten the window. Keep each result with its
timestamps, ASI snapshot ID and rate-history fingerprint.

The cohort includes positive measured tokens from live, exclusively owned Codex
and Claude Code steps. ASI Codex input is already net of cache reads. Claude
Code captures fresh input, cache reads and cache writes separately. Output
already includes reasoning. Each counter contributes once. Copied usage,
zero-token steps, and Antigravity are outside this cohort.

## Valuation and coverage

The verified list value requires an unqualified Claude Code response model and a
recorded native list estimate. One rate selector checks the exact model, provider,
speed, and applicable context tier against the sealed rate history and reproduces
the recorded USD. Explicit service tiers must be standard. A model with an active
fast selector requires recorded speed for verification. The current Codex
publication carries turn configuration, which leaves the served model unknown
even for plain GPT labels.

The requested-route estimate maps `onsager/codex/<model>` to the exact OpenAI
catalog ID and `group/auto-claude-<id>` to the exact Anthropic ID after removing
`group/auto-`. Either harness can publish either label. The Claude Code label
`codex/gpt-6.2-sol` selects the same OpenAI catalog ID through Magpie's
provider/model request syntax and contributes to the existing requested-route
estimate. These labels identify configured requests. The executed backend can
differ. [Magpie resolver](https://github.com/yetone/magpie/blob/9c68fed9588e6a00f765c4b4433a99a5ead7e018/internal/provider/models.go#L4151-L4204)
· [Reviewed deployment map](https://github.com/tikazyq/infra/blob/a9db216f5e908ebff810c4b6f3f26eded82c9bbc/inventory/magpie-catalog-map.json#L15-L26)

The scenario uses standard list rates, including when speed and service tier
are absent. A known
fast step stays outside that scenario. Both calculations require observed rates
that were already learned at execution, including the rates for every nonzero
billing category. An observed context boundary still selects the relevant tier
if it has published no monetary rates.

The plain Codex estimate covers exact OpenAI catalog IDs in the GPT‑6 Sol,
Astra and Luna families, including `gpt-6-luna`. Published ASI rows lack the
gateway provider. The pilot applies the same requested-model estimate to the
matching Codex labels on hp-code-2, regardless of routing. Its label is
`estimate: requested-model list rate, served model unverified`.

This estimate uses standard-global list rates at execution and prices the
published fresh input, cache reads and output. It leaves independent cache
writes out of the amount because ASI does not measure them for Codex. A
measured category still needs a compatible rate. Explicitly incompatible
speed or tier is excluded from the estimate. No actual provider, served
model, tier or billed amount is inferred. The existing routed scenario has
its own counter requirements and remains a separate USD field.

- `verified_token_coverage_pct` uses supported tokens as its denominator.
  The plain Codex estimate remains outside the verified numerator because
  turn configuration does not establish the served model.
- `verified_or_scenario_token_coverage_pct` adds the separate routed and plain
  Codex estimates to the verified numerator without counting a step twice.
  `verified_or_scenario_95_pct_gate_met` checks this combined supported-token
  coverage against 95% before rounding. It is unavailable when there are no
  supported tokens.
- The two `raw_*_coverage_pct` fields use all measured tokens. The report also
  shows the count and share of unsupported tokens.
- `unvalued_tokens_by_cause` partitions the tokens outside the verified or
  scenario union. Each row assigns all its measured tokens to one reason.
  Model or route eligibility comes first, then cache-counter compatibility,
  then rates and recorded USD. Unsupported rows include known routes with no
  independent Codex cache-write counter, incompatible or unknown write TTLs,
  unmapped Claude Code `codex/` labels, unsupported speed or
  service tier, an observed tier with missing required rates, and a confirmed
  fast native step with measured writes and no matching fast write rate. The Codex
  projection fills the Anthropic TTL columns with zeros even if the source
  counted independent cache writes. OpenAI's write TTL prices are outside
  the normalized rate history.
- Missing response-model proof, exact catalog matches, ordinary dated rates,
  and native USD evidence remain in the supported denominator. Rows whose
  recorded value disagrees with the sealed history also stay there. A rate
  gap for an auto route's requested model also keeps the row supported because
  the served model is unknown. The
  `supported_unpriced_tokens` count is the supported remainder after the
  verified and scenario union.

An empty cohort yields `null` for coverage percentages and USD. API versus
subscription billing mode, billing region and provider-reported USD are
unavailable in this step snapshot. Verified and scenario USD are list values.
The scenarios stay outside gateway reconciliation, production cost rollups
and verified coverage.
