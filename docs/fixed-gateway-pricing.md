# Verified fixed gateway list price

Run the [requested-route pilot](requested-route-pilot.md) with the reviewed
Magpie map from Infra #99 and the authorized read-only credential on the
origin that owns the Event Index. Use an ASI-query-capable build from this
change and the origin's existing models.dev rate history.
[Reviewed deployment map](https://github.com/tikazyq/infra/pull/99)

```sh
python3 scripts/pricing/requested_route_pilot.py \
  --magpie-map /path/to/magpie-catalog-map.json \
  --magpie-credential-file /path/to/magpie-read.hdr
```

The credential file must be a regular, owner-only `0600` file containing
one authorization header. The client sends that header only to the pinned
Magpie HTTPS endpoint. The first successful feed request takes the current
cursor and establishes a UTC cutoff. Calls from before that activation
remain eligible for the requested-route scenario only. Later runs advance
the saved cursor prospectively and evaluate one completed ASI publication
against one completed feed snapshot. Keep the private
`magpie-fixed-route/requests.sqlite3` beside the Event Index. It contains
only the cursor, source-scoped request and correlation metadata, and
the allowlisted execution fields. Its evidence stays on the origin.

The report recognizes an exact `onsager/codex/gpt-6…` request in either
Codex or Claude Code. The raw response model must equal the requested suffix,
the deployed provider and model must resolve to the same exact OpenAI
catalog ID, and one successful gateway-owned execution must match one
admitted native response. Codex uses the native four-part response tuple.
Claude Code uses the assistant record's native session ID and message ID.
The native and gateway input, cache-read and output counters must agree.
A cache write, a server tool charge, or a conflicting service tier leaves
the response unqualified. Gateway `default` and `standard` use standard
rates. `priority` requires explicit priority rates. Each used rate must
have a models.dev observation covering the gateway execution and the
applicable context tier. [Response evidence contract](https://github.com/onsager-ai/semon/pull/789)

`verified_fixed_gateway_list_usd` is separate from
`verified_native_list_usd` and the requested-route scenario USD.
Only fully valued fixed responses add to verified coverage. A fixed
response with no verifying execution can qualify for the scenario.
A proven execution with a missing applicable rate remains unpriced.
`group/auto-*` remains estimate-only. Both percentages use the pilot's
measured-token denominator and a verified response is counted once.
Provider-reported billed USD remains unavailable at response grain.

If a feed drain is interrupted, rerun with the same origin, map and
credential. The last committed cursor resumes the drain and the command
emits a report only after reaching the end of the feed. If Magpie
refuses the cursor, retain the checkpoint and confirm the original feed
scope with the operator. If ASI publication advances before the
qualification step, rerun the report against the next completed
publication. Preserve its ASI generation, feed cutoff and revision, map
digest, and rate fingerprint with the report. Qualification re-reads
the current feed observations after each completed drain. A collision
withdrawn within the drain no longer blocks a survivor. A withdrawn
execution or surviving collision loses qualification even when the
historical native file is absent.
