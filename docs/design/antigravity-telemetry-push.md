# Antigravity telemetry push

**Protocol gate: PASS**, incorporating the required protocol-gate edits below.

## Problem and network path

Origins that collect Antigravity sessions currently materialize
`fact_antigravity_run` and `fact_antigravity_transcript_step` locally. When the
central receiver runs without local collection, those facts remain at each
origin. Add an incremental route for the body-free metadata needed by analytics.

Origins send this traffic over public HTTPS, paced by the configured
`--max-rate`. They do not send it over relayed peer-to-peer tunnels. This keeps
NAT-restricted origins off relay paths that can be saturated by bulk transfer.

## Route and admission

Add `POST /v1/push/antigravity-telemetry`, authenticated with the existing
per-machine Bearer credential. Apply the receiver's 6 MiB `MAX_BODY_BYTES`
request limit. Decode a dedicated typed request with
`#[serde(deny_unknown_fields)]`; reject unknown fields and malformed or
out-of-contract values before staging.

Admit only metadata represented by the existing projections for
`fact_antigravity_run` and `fact_antigravity_transcript_step`. The request has no
field for message text, thinking, or tool arguments. Strict decoding prevents
additional fields from entering the wire contract. Do not include transcript
bodies or source JSON. Wake the materializer after commit, as the
`/v1/push/t3-telemetry` path does.

Run metadata consists of `session_uid`, `run_id`, `thread_id`,
`provider_instance_id`, `started_at`, `ended_at`, `duration_ms`,
`selected_model`, `turn_uid`, and `executed_model`. Transcript-step metadata
consists of `session_uid`, `step_index`, `observed_at`, `step_kind`,
`executed_model`, token counts, `provider`, `model_alias`, `speed`,
`service_tier`, and `prompt_size_tokens`, matching the columns in
`crates/semon-asi/src/schema.rs`.

## Keys and updates

Derive the origin's `machine_id` strictly from the authenticated Bearer
credential; never accept it from the request payload. Scope both primary keys
by that authenticated identity: `(machine_id, run_id)` for runs and
`(machine_id, session_uid, step_index)` for transcript steps. This prevents one
origin, including one holding a leaked token, from overwriting another
origin's rows by reusing IDs.

Identify a run by its native `run_id` within the authenticated machine. Each run carries an origin-monotonic
`updated_at` timestamp (or sequence number) that the receiver uses to apply
newer-wins upserts. This lets active runs update status represented by
`ended_at`, duration, attribution, and model fields without arrival order
changing the result. Reject conflicting updates with a non-advancing version.

Identify a transcript step by `(machine_id, session_uid, step_index)`. Steps are append-only
once observed. Upsert by this key so retransmitting a chunk is harmless; a
conflicting value for an existing key is rejected rather than rewriting an
observed step. A same-version run with identical values is a successful no-op.
A same or older run version with different values, or a modified transcript
step, rejects only that row; the receiver still atomically commits all other
accepted rows in the request. Return rejected keys in the `200` response. The
origin logs those keys and advances its acknowledged watermark; operators watch
Semon's existing push error counter for rejected rows. Require an implementation
test where machine A pushes machine B's `run_id` and machine B's row remains
unchanged.

## Incremental cadence and recovery

Every cycle, defaulting to 30 minutes, the origin sends rows changed after its
last acknowledged watermark, plus every unfinished run (`ended_at` absent).
Transcript steps are append-only, so the watermark covers them. The receiver
returns the committed watermark in the `200` JSON response. Persist and advance
the origin cursor only after receiving that acknowledgement.

Once per day, send a full rolling 48-hour window to catch missed pushes and late
updates. Because the watermark is a timestamp, a row written during the origin's
read can land just behind it; the daily 48-hour catch-up covers this cleanly,
without a separate reconciliation mechanism. Split it into paced, standalone
requests no larger than 6 MiB each.
If an origin has been offline for more than 48 hours, resend forward from its
last acknowledged watermark in bounded, paced chunks. Each chunk is a complete
request and can be retried independently.

Representative active-origin sizing:

- 1,200–1,700 runs/day at about 806 JSON bytes each: 1.0–1.4 MB/day.
- 5,400–7,600 transcript steps/day at about 502 JSON bytes each: 2.7–3.8
  MB/day.
- Total daily volume: about 3.7–5.2 MB. A normal 30-minute cycle is about
  75–110 KiB, one request and well below the cap.
- A 48-hour catch-up is about 7.4–10.4 MB, or two paced standalone requests
  under the 6 MiB cap.
- Full history (about 11,000 runs and 50,000 steps, roughly 34 MB JSON) is
  never resent on routine cycles.

## Deletions and commit boundary

Analytics retain historical facts when an origin conversation is deleted.
This route defines no tombstones or delete operations.

The receiver stages each validated request under
`machines/<machine-id>/antigravity-telemetry/`, then atomically commits its rows
into the existing `fact_antigravity_run` and
`fact_antigravity_transcript_step` tables, scoped to `facts.analytics_namespace`.
Delete each staged request directory or file immediately after commit (or retain
only a strictly bounded count), so this staging directory never grows without
bound.
Requests are standalone and idempotent, so there is no multi-chunk assembly
generation and no ASI schema or T3 cursor bump.

Initial history seeding and full reseeding use the store migration/pre-seed
path, not this endpoint.

## Wire example

Each request is self-contained. Timestamps are UTC RFC 3339 strings; nullable
metadata is explicit as `null`.

```json
{
  "version": 1,
  "watermark": "2026-12-08T12:00:00Z",
  "runs": [{
    "session_uid": "origin-example/antigravity/conversation",
    "run_id": "native-run-id",
    "thread_id": "origin-thread-id",
    "provider_instance_id": "provider-instance",
    "started_at": "2026-12-08T11:45:00Z",
    "ended_at": null,
    "duration_ms": null,
    "selected_model": "model-name",
    "turn_uid": null,
    "executed_model": null,
    "updated_at": "2026-12-08T12:00:00Z"
  }],
  "transcript_steps": []
}
```

After durable commit, the response acknowledges the committed cursor:

```json
{"watermark":"2026-12-08T12:00:00Z","rejected":[]}
```

## Implementation file map

- `crates/semon-push/src/receiver.rs`: route, strict request type, body cap,
  authentication integration, staging, atomic commit, and materializer wake.
- `crates/semon-sessions/src/managed_antigravity.rs` and
  `crates/semon-sessions/src/managed_antigravity/transcript.rs`: origin reads,
  row conversion, and run/step update timestamps or sequence.
- `crates/semon-asi/src/schema.rs` and `crates/semon-asi/src/projection.rs`:
  existing fact definitions and projection mapping; no schema change is needed.
- `docs/push-protocol.md`: document the public route and its request and
  acknowledgement contract.
