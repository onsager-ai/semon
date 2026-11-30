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
valuation fields and the cursor. It stays on the origin and outside analytics
exports. Each feed page and cursor commit together. Plain materialization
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
catalog model key and a `magpie-list:models.dev:` price version with the rate
table fingerprint and deployment map digest. The corresponding rate rows are
in `dim_price`. Existing reconciliation values in `fact_session.reported_usd`
keep their own source and meaning. The Magpie feed supplies no billed USD.
A subscription backend can have an eligible list estimate with billed USD
still unknown. Antigravity subscriptions are outside this feed integration.

With an `asi-query` build, inspect the estimates in the same local store.

```sh
semon query sql "SELECT model_key, count(*) AS responses, sum(usd_est) AS list_usd
                 FROM fact_step WHERE price_version LIKE 'magpie-list:models.dev:%'
                 GROUP BY model_key"
```

A call needs a successful gateway-owned response with an exact native
session and client response match, a single accepted response in each source,
and measured counters that agree with the native response scope. Claude
uses the assistant record's `sessionId` and `message.id`. Codex uses the
native per-response tuple and excludes cumulative-only observations and
unqualified cache-write counters. Kiro's unmeasured cache and Claude
server-tool usage stay unpriced. Rows with intermediate attempts, multiple
tries, conflicting identities, ambiguous mappings, or missing served model
or tier also stay unpriced. The supported tiers are Anthropic standard and
fast, and OpenAI default and priority. Each consumed rate must come from the
exact models.dev model and appropriate context and service tier effective
at execution. Gateway-reported cost, requested routes, and bundled-only
rates supply no valuation evidence.
