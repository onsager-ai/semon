# Prospective Magpie list valuation

The local ASI warehouse producer can use response metadata from Fly
`onsager-magpie` to value eligible Claude Code and Codex calls at models.dev
list rates. The native transcript and Event Index continue to own session
identity, usage and source admission. [Response identities and provenance](https://github.com/onsager-ai/semon/pull/789)

## Run the producer

On the authorized origin, point the existing materializer at the reviewed
[Infra deployment map](https://github.com/tikazyq/infra/pull/99) and the
operator's read-only Magpie credential file.

```sh
semon analytics materialize \
  --magpie-map /path/to/reviewed/magpie-catalog-map.json \
  --magpie-credential-file /path/to/operator/magpie-read.hdr
```

Use the same native homes and `--cache` as the existing local producer.
The credential file must be an owner-only regular file with mode `0600`.
It contains one `Authorization: Bearer …` header. Only the HTTPS request to
`onsager-magpie.fly.dev/v1/magpie/usage/requests` receives it. The client
disables redirects and proxy configuration.

The first successful poll requests `cursor=now&via=through` and saves that
cursor together with a UTC execution cutoff. Run the same command after new
calls, or add `--watch` to poll during the usual producer cycle. Later polls
resume the saved cursor. Both the gateway execution time and the matched
native record time must reach the cutoff. The cutover applies even to a late
feed correction. Initial rate coverage depends on the existing runtime
models.dev cache and its dated rate history. Watch mode starts the normal
pricing refresh.

Keep `magpie-execution/requests.sqlite3` beside the Event Index. Its private
directory holds source-scoped feed IDs, join identities, the allowlisted
valuation fields, cursor and withdrawal journal. It stays on the origin and
outside analytics exports. Each feed page, its withdrawals and its cursor
commit together. Plain materialization
without the feed flags uses the last complete local snapshot. The flags are
required to consume new feed changes and tombstones.

If a page or request fails, use the same command to resume the last committed
cursor. An incomplete feed drain must finish before materialization. A typed
`cursor_invalid`, `cursor_expired`, `cursor_reset`, or
`cursor_filter_changed` stops the feed and materialization at that checkpoint.
Keep the database and the last published report for diagnosis. Recover the
matching feed, filter, and credential scope with the operator before resuming.
The producer has no command that discards a refused checkpoint or scans
historical requests.

## Read the values

`fact_step.usd_est` is the list estimate. Qualifying steps use the verified
catalog model key. Their `price_version` has this format.

```text
magpie-list:models.dev:<rate-table-fingerprint>:<deployment-map-digest>:v1:<execution-ms>:<service-tier>:<speed>
```

The prefix up to `:v1:` is the shared rate version in `dim_price`.
`cost_by_day` also groups prices under that shared version.
`execution-ms` is the gateway's UTC Unix time in milliseconds used for the
rate lookup. The last two fields are the served service tier and the selected
rate mode (`standard` or `fast`). `fact_step.ts`, `service_tier` and `speed`
continue to show the harness observations. Existing reconciliation values in
`fact_session.reported_usd` keep their own source and meaning. The Magpie feed
supplies no billed USD.
A subscription backend can have an eligible list estimate with billed USD
still unknown. Antigravity subscriptions are outside this feed integration.

With an `asi-query` build, inspect the estimates in the same local store.

```sh
semon query sql "SELECT model_key, count(*) AS responses, sum(usd_est) AS list_usd
                 FROM fact_step WHERE price_version LIKE 'magpie-list:models.dev:%'
                   AND usd_est IS NOT NULL GROUP BY model_key"
```

For example, this query reproduces the uncached input cost of a priced
short-context step. Replace the example step UID with one from the store.

```sh
semon query sql "WITH applied AS (
  SELECT f.step_uid, f.input_tokens, f.input_usd, m.provider, m.model,
         split_part(f.price_version, ':v1:', 1) AS rate_version,
         TRY_CAST(split_part(f.price_version, ':', 6) AS BIGINT) AS execution_ms,
         split_part(f.price_version, ':', 7) AS applied_service_tier,
         split_part(f.price_version, ':', 8) AS applied_speed
  FROM fact_step f JOIN dim_model m ON m.model_key = f.model_key
  WHERE f.step_uid = 'origin/claude/example/s/claude/answer'
    AND f.usd_est IS NOT NULL
    AND starts_with(f.price_version, 'magpie-list:models.dev:')
    AND split_part(f.price_version, ':', 5) = 'v1'
)
SELECT a.step_uid, a.execution_ms, a.applied_service_tier, a.applied_speed,
       a.input_usd, a.input_tokens * p.usd_per_unit / 1000000 AS input_usd_from_rate
FROM applied a
JOIN dim_price p ON p.price_version = a.rate_version
                AND p.provider = a.provider AND p.model = a.model
WHERE p.rate_kind = 'input' AND p.threshold_tokens IS NULL
  AND coalesce(p.speed, 'standard') = a.applied_speed
  AND (p.service_tier IS NULL OR p.service_tier = a.applied_service_tier)
  AND epoch_ms(p.valid_from) <= a.execution_ms
  AND (p.valid_to IS NULL OR a.execution_ms < epoch_ms(p.valid_to))"
```

For a long-context rate, select the applicable `threshold_tokens` strictly
below `fact_step.prompt_size_tokens`. Apply each rate to its corresponding
token count. Rates begin at `valid_from` and stop just before `valid_to`.

A feed tombstone, a correction that supersedes execution evidence, or a newly
ambiguous response pair or route withdraws its published estimate and token-cost
components, including when the admitted source is unavailable. The session's
total list estimate becomes unknown when one of its exclusive steps loses its
estimate.
ASI commits the fact replacement and withdrawal checkpoint together, preserving
other steps and the original native source witness. The feed request ID remains
in origin-local gateway custody.

A call needs a successful gateway-owned response with an exact native
session and client response match, a single accepted response in each source,
and measured counters that agree with the native response scope. Claude
uses the assistant record's `sessionId` and `message.id`. Codex uses the
native per-response tuple and excludes cumulative-only observations and
unqualified cache-write counters. Kiro's unmeasured cache and Claude
server-tool usage stay unpriced. Rows with intermediate attempts, multiple
tries, conflicting identities, ambiguous mappings, or missing served model
or tier also stay unpriced. Anthropic's returned service tier must be
`standard`. Its response `usage.speed` must explicitly identify `standard`
or `fast`. For OpenAI, the gateway's `default` or `standard` tier selects
standard rates, and `priority` selects fast rates. Each consumed rate must
come from the exact models.dev model and applicable rate interval at execution.
Prospective gateway-only routes such as `onsager/auto/…` stay unpriced
without matching evidence, even if their final segment names a catalog model.
Direct native pricing still applies to ordinary native calls. Gateway-reported
cost, requested routes, and bundled-only rates supply no valuation evidence.
