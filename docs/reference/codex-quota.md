# Codex quota API

`GET /api/analytics/codex-quota?source_key=...` returns Codex's latest native
rate-limit observation from one configured receiver source. Send an
`Authorization: Bearer` header with a receiver read token. The response is
`Cache-Control: no-store`. Unknown, duplicate, or absent query parameters are
rejected; the `source_key` must identify a currently configured receiver source.

The response schema is [`semon.codex_quota/v1`](schemas/codex-quota-v1.schema.json).
`account` is always the literal `unknown`: Semon does not infer account identity.
Percentages describe the provider's account-level limits as last observed at the
selected source. Several sources may see the same account, so responses are not
independent account quotas and must not be summed.

`observed_at_ms` and `resets_at` are Unix timestamps in milliseconds. Each
window is reported independently as `primary` or `secondary`. A window is
`available` only when its percentage is finite and within 0–100, its duration is
positive, its reset follows the observation, the observation is no more than 60
minutes old, and the reset has not elapsed. Otherwise its state is `unknown`
with one fixed reason: `no_snapshot`, `window_missing`, `malformed`, `stale`, or
`reset_elapsed`. Missing and unknown values are never converted to zero and are
not alert evidence. The fixed 60-minute limit matches the fleet's hourly warning
poll; it does not promise a producer cadence.

The parser version changes because the Event Index now retains quota window
names and malformed-window observations. Its schema adds a partial index for
latest-observation selection. An older index is refused under the current
pre-release contract and must be rebuilt from its authorized native sources;
this does not remove or rewrite native logs or receiver custody records.

The read uses the existing receiver Bearer authorization. Per-source token
scoping is future work; this endpoint adds no account or provider-wide access
model.
