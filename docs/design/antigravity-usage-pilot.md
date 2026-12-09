# Managed Antigravity usage pilot

The November 30 fixture and field contract cover managed Antigravity ACP
1.5.18. The December 2 pilot targets Semon-backed session identity, completed
runs and completed provider turns for Peirce, with timing, selected model and
token usage where qualified. Semon owns session usage, reference prices and costs
across harnesses.
Semon ingests the origin-local T3 metadata into its session model. Peirce reads the
result from Semon, with sources named in the scorecard. `peers.md` remains lane
configuration. Parent relationships, rework, review outcomes and Agent Workbench
denials are outside this pilot.

## Source identity and custody

| Source | Qualified evidence |
| --- | --- |
| Antigravity `conversations/<cascade-id>.db` | The filename stem must equal a unique `trajectory_meta.cascade_id`. The Semon native key is `(origin, harness_key = antigravity, cascade_id)`. `trajectory_id` identifies the trajectory and is a distinct field. |
| Antigravity `steps` | Read `idx`, `step_type`, `status` and `has_subtrajectory` as opaque native metadata. Step count and subtrajectory presence do not establish turns, model calls, token usage or cost. |
| Current T3 provider thread | Require projection `driver = antigravity` and a matching `nativeThreadRef.driver` with `strength = strong` for current identity. Match its `nativeId` exactly to the origin's native cascade ID. The current reference can change when T3 reuses a provider thread. |
| Historical T3 attempt | Bind each completed attempt to the origin's native cascade using its recorded `payload_json.nativeThreadId`. The attempt, run and provider thread must agree on the originating T3 thread, provider thread and provider instance, and the provider thread's driver must be Antigravity. Use the attempt's own native binding even when the provider thread now points to a different cascade. Missing or conflicting historical bindings leave session attribution unknown. Current references, `provider_session_id` and selected model cannot substitute. |

The Semon producer reads the already-present stores on their origin using
indexed SQLite reads with WAL-aware read-only access. It projects only the
qualified metadata and provenance into Semon. Native databases, bodies,
binary step payloads, paths and raw T3 payloads stay under their existing
custody. The T3 runtime service is not a dependency. This evidence grants no
new body access, archive access or control authority.
[Source custody](session-source-reader.md)

## Pilot fields

ASI v6 exposes the managed snapshot in `dim_session`, `fact_antigravity_run`
and `fact_turn`. The generated [schema reference](../reference/asi-schema.md)
lists the exact types, nullability and field meanings.

Use the T3 provider-thread ID to select completed runs and join `run_id` to
completed attempts. Attribute a run to a native session only when its
completed-attempt bindings agree on one same-origin cascade. Join each
completed attempt to the completed provider turn's `run_attempt_id`. Turn
rows must agree on their T3 thread and provider thread. A non-null forward
`provider_turn_id` must agree with the turn reached by that back-reference.
Qualify each completed attempt's link independently and retain each qualified
turn on the attributed run. An ambiguous, conflicting or missing link leaves
that attempt's turn unknown. Keep the completed run if its native binding still
qualifies. The run's `turn_uid` and `executed_model` require one qualified turn.

Identical replay contributes one observation per stable key. When observations
for that key disagree, keep an agreed identity and completion status and mark
the conflicting fields unknown. Neither row order nor the current projection
breaks a tie. Identity, timing, selected model, execution evidence and usage
can qualify independently.

| Semon field or measure | Pilot meaning |
| --- | --- |
| `dim_session.harness_key`, `dim_session.session_uid` | Use `antigravity` and the full machine-qualified UID `{machine}/antigravity/{cascade_id}` with each component encoded by the existing ASI UID rules. Resolve by exact qualified identity because the final component can recur on another machine. Keep the native session even when its supplemental link is unavailable. |
| T3 thread and provider instance | Resolve `provider_threads.thread_id` against `threads.thread_id` on the same origin. Attribute the provider instance from the qualified provider thread and require its ID to agree with the run and attempt. Driver qualifies the harness. Instance identifies the specific T3 provider configuration. |
| Session timestamps and selected model | With a qualified current link, the joined T3 app thread's `created_at` and `updated_at` provide UTC thread creation and last update. Its `modelSelection.model` is the current thread selection. Label all three as T3 thread observations. Native start/end timestamps are unknown from this metadata projection. |
| Completed run ID and count | Count distinct origin-local T3 `run_id` values in the qualified session whose run status is completed. Count a completed run even when its timing or provider-turn link is unknown. |
| Run start, completion and latency | Use the run's `startedAt` and `completedAt` as UTC instants. Latency is completion minus start. Publish unknown when a timestamp is missing, invalid or reversed. Include only valid pairs in the timing denominator and report that denominator alongside completed runs. An observed zero duration is valid. |
| `fact_turn.turn_uid`, `fact_turn.session_uid` and completed turn count | Use the qualified session UID and the origin-local T3 `provider_turn_id` as the final component of `{session_uid}/t/{id}`. Identical observations or replays of the same key count once. A weak `nativeTurnRef` supplies no extra identity. Failed attempts contribute no completed turn. A missing link leaves coverage incomplete. An attributed completed turn counts even if it has no usable interval. |
| `fact_turn.started_at`, `fact_turn.ended_at` | UTC timestamps from T3 provider turn `started_at` and `completed_at`. Calculate duration only from a valid, ordered pair. For p50 and p90 use only timed turns and report their count as the denominator. Run timing comes from the linked run and cannot fill missing turn timing. |
| Selected model | Per-run `modelSelection.model` with T3 selected provenance. Carry only the exact linked run's selection onto its turn. A missing or ambiguous run-level selection stays unknown. The current session selection cannot fill an earlier turn. |
| Executed model | On a qualified writer, provider-turn `payload_json.model` is the reported main-agent execution model. Attribute it to a run only through that run's unique qualified turn. The shared `turnTokenUsage.models` array can identify reported execution only with verified provider provenance for that observation. An unqualified array, multiple models without allocation, or disagreement cannot establish one model for the counters. The deployed sample has neither field. The later ACP writer and shared schema are pinned in the source witness. |
| Token usage | Observe T3 provider turn `turnTokenUsage` with `usageScope`, `usageStatus`, `inputTokens`, `outputTokens`, `cachedInputTokens`, `cacheCreationTokens`, `reasoningTokens` and `hasSubagents`. Input already includes cache reads and writes. Output already includes reasoning. Keep the subsets separate and never add them back to their parents. `main_agent` with `complete` describes the main agent's reported turn usage. `hasSubagents` supplies no child counters. |
| Usage availability | Map omitted counters to null and preserve explicit zero and false. An explicit `unavailable` report preserves its scope and status with absent counters. Missing or conflicting usage stays unknown while the qualified completed turn still counts. Preserve status for partial reports and leave unsupported totals unknown. |
| Reference price and estimated cost | `fact_turn.usd_est` estimates the aggregate main-agent usage at published standard Google Gemini API list rates for Gemini 4 Neon, Hydrogen and Argon. It uses the reported executed model when available and the linked run selection otherwise, with the rate in effect at turn end or, if missing, turn start. Pricing requires complete usage with input, cached input and output counters, consistent subsets and zero reported cache writes. Cached input is deducted from fresh input, and output already includes reasoning. The estimate assumes standard service and uses one reference model for the turn. Transcript steps retain null estimates. [Runtime price history](../runtime-pricing.md) |

Peirce can group qualified turns by selected model if it labels that dimension
as selected. Unknown values remain unknown in Semon and in consumers. A sum over
observed usage must disclose its coverage. Native steps, runs, provider turns and
model calls have different grains. The pilot makes no model-call count claim.
The existing per-response accounting path cannot treat these turn counters as
response counters. [UID rules](asi-store.md#identity) ·
[Existing usage model](native-usage-storage.md)

## Materialize and query

Run the following in an authorized origin-local environment with a Semon build
that enables `asi-query`. Use the ACP `conversations` directory, the T3 SQLite
projection database on the same origin, and that origin's existing Semon cache
stem. Pass the complete provider-instance set with one
`--t3-provider-instance` argument per instance.

```sh
semon analytics materialize \
  --cache "$semon_cache" \
  --antigravity-conversations "$acp_conversations" \
  --t3-db "$t3_state_db" \
  --t3-provider-instance antigravity

peirce_params=$(jq -cn --args '$ARGS.positional' \
  "$from_utc" "$until_utc" "$semon_origin" "$original_t3_thread_id" \
  "$t3_provider_instance_id" "$neon_selected_model_id")

semon query sql --query "$(cat docs/examples/peirce-antigravity.sql)" \
  --cache "$semon_cache" \
  --params "$peirce_params"
```

Managed materialization is a one-shot snapshot of the named source inventory.
It publishes through the Analytics Store writer lock. Run it again to refresh.
The regular native-log materializer has its own inventory and checkpoint.
Native sessions absent from a later managed snapshot retain their published
facts under the Analytics Store's source-missing rule. A refused read leaves
the previous publication intact. Native start/end, step grouping, and
step-based `fact_session` totals are unavailable for these sessions.

`dim_session` exposes the native cascade as `native_session_id`, separately
from `trajectory_id`. Its `thread_id`, `provider_instance_id`,
`thread_created_at`, `thread_updated_at`, and `thread_selected_model`
describe the qualified current binding. Use the run and turn tables' own
`thread_id` and `provider_instance_id` for historical attribution.
Raw cascade, trajectory, app thread, instance, run and provider-turn IDs are
available through origin-local SQL. Governed exports use qualified UIDs under
the export policy.

The [Peirce SQL](../examples/peirce-antigravity.sql) returns per-session counts
and timing coverage within the half-open UTC interval. Pass RFC 3339 UTC bounds,
the Semon origin key, the original app thread and provider instance, and the
exact stored model selection ID for Neon. Repeat for each authorized cohort
tuple on its origin. The query filters on the historical run and turn identities
and selected model. For a general local scorecard, bind four JSON nulls after
the two bounds. Completions with unknown UTC placement have separate counts and
do not contribute to interval timing or the first run start.

A selected-model switch compares consecutive attributed turns on the same
origin, app thread, and provider instance, including across cascade changes.
With the Neon filter, the comparison population is incoming Neon selections
with a qualified predecessor of any model. A missing current or prior
selection, tied completion timestamps, or a turn without a completion
timestamp limits that comparison. The scorecard reports the comparison
denominator and one coverage count for every usage sum.

Executed models default to unknown. Supply
`--t3-executed-model-writer 5d94090ed031fd37d27cca847f571ab5ce2da26c` only
when the selected projection's model observations have verified provenance
from that writer. The option records that attestation. An installed version
alone does not establish the provenance of historical rows. The deployed
T3 v0.1.13 evidence and unqualified usage model arrays leave execution unknown.

## Acceptance evidence

The November 28 frozen cohort contained 402 runs with Neon selected, of which
27 used other drivers. The separate historical-binding audit matched all 375
completed Antigravity provider turns to their destination cascades across seven
native sessions using the attempt's recorded native ID. Every turn reported
complete main-agent usage and neither model field was present. Executed model
and spend remain unknown. Production pilot acceptance still requires Semon to
reproduce the joins and counts and expose gaps.

The [synthetic fixture](../../tests/fixtures/compatibility/antigravity-acp-1.5.18/manifest.json)
exercises the source keys, turn join, replay handling and usage gaps with
fabricated values. The feature-enabled Rust CI runs the Semon materializer and
the Peirce SQL against those projections in synthetic WAL databases. The
seven-session cohort remains the separate live pilot acceptance baseline.
[Source witness](../../tests/fixtures/compatibility/antigravity-acp-1.5.18/source-witness.md)

## Native transcript observations

To include one selected native conversation, pass the local Antigravity account
root and conversation ID when materializing the managed ACP/T3 snapshot.
The root names the account associated with the conversation's uniquely bound T3
provider instance. Pass the full set of authorized provider instances for the
managed snapshot. The T3 projection identifies the provider instance and
conversation. The operator supplies the account association.

```sh
semon analytics materialize \
  --antigravity-conversations "$conversations_dir" \
  --t3-db "$t3_projection_db" --t3-provider-instance "$instance_id" \
  --antigravity-transcript-account "$t3_base/userdata/providers/antigravity/$account_hash" \
  --antigravity-transcript-conversation "$conversation_id" --cache "$cache_path"
```

The reader derives `antigravity-acp/brain/<conversation_id>/.system_generated/logs/transcript.jsonl`
under that account. It checks the ACP cascade and a unique strong T3 reference
before opening the regular file. It reads one bounded file prefix ending at
the observed length. Parallel steps can be appended in completion order. Every
step index must be non-negative and unique across the file, and the reader
returns retained observations sorted by index. An incomplete record, invalid
step index, or ambiguous binding refuses the refresh and preserves the previous
generation. Use the same selector when refreshing a single conversation. With only
`--antigravity-transcript-account`, batch mode skips transcripts with missing
files or ambiguous bindings and publishes qualified ACP/T3 evidence for the
whole cohort. Omitting both transcript flags publishes ACP/T3 evidence alone.
The ordinary Index materializer has its own inventory and can refresh the same
store independently.

`fact_antigravity_transcript_step` identifies observations by qualified native
session UID and native step index. The November 30 transcript audit establishes
same-row model evidence for completed planner responses and separate checkpoint
observations. The file records creation time at one-second precision and
contains no native turn or request ID. The current T3 binding qualifies source
discovery. Historical Manager, run and turn attribution require their own
evidence.

Use the [planner-usage SQL](../examples/antigravity-transcript-usage.sql) with
the selected conversation's exact `session_uid` from `dim_session` and a
half-open UTC interval. Use `step_kind = 'checkpoint'` to inspect checkpoint
observations separately. ACP/T3 remains the authority for completed turns.
Its turn counts and counters have their own grain and can cover the same
executions. Transcript totals use planner observations only. Summing them
together with ACP turn usage or T3 context usage would double count.

Input and cache-read counters are disjoint. Missing counters remain SQL
`NULL`, and recorded zero contributes to coverage. The transcript records
neither cache writes nor a separate reasoning count. Whether reported output
includes reasoning is unknown. The model value preserves the observed thought
level, such as `gemini-4-neon-high`. Billing tier and billable output semantics
are unqualified, so `usd_est` is `NULL`.

The new relation is additive to ASI v6. Existing v6 manifests and table layouts
open without a rebuild, and the SQL reader exposes a typed empty relation
before transcript admission. A local custody export includes the published
metadata table and its receipt digest. Source paths, content, thinking and
tool arguments stay out of analytics, and the transcript table is excluded from
governed export. A reader from before this change ignores the unrecognized
table. An older managed writer can replace the selected session generation
with ACP/T3 evidence alone.

The [synthetic transcript](../../tests/fixtures/compatibility/antigravity-acp-1.5.18/native-transcript.jsonl)
uses the audited field names and counters, with fabricated content and records
for zero, missing usage, an unfinished response and parallel tool completions.
