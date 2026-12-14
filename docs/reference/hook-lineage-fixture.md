# Synthetic hook lineage and usage fixture

The December 20, 2026 review at 12:00 UTC uses a two-day UTC window from
November 30 at 00:00 inclusive to December 2 at 00:00 exclusive.
The [positive fixture](fixtures/hook-lineage-v1/positive.json) extends the
`delegate-first` continuation from Semon #967 and Ostrom #1150. Its SHA-256 is
`4f44f568449a0600167cf7ae287a15c1bb2ba2055f6e198d1c533aa05b0da0aa`.
It contains synthetic metadata for a contract review. Only the AWB rows use
a wire format. The Claude and T3 excerpts retain the source identity fields
needed to explain the joins.

## Deterministic dry read

1. Read `hook_delivery.rows` in order. A monitored `github-polling` warning
   precedes the invocation's `PreToolUse` allow. Both rows carry the synthetic
   Claude `session_id` and `tool_use_id` from the hook envelope. AWB leaves
   origin, run, turn and parent call null. Its T3 thread and environment are
   ambient hints. The allow records the policy decision.
2. Bind the delivery source through `collector_origin_crosswalk`. Use the
   registered origin with the harness, native session and call IDs to match
   the independent Claude `tool_use` and successful `tool_result`. That result
   supplies execution evidence. Follow `call_to_step` through the originating
   assistant message to the one exclusive `fact_step`. The turn separately
   records 42,000 context tokens from that step.
3. For the run link, join the run and provider-thread excerpts on the app
   thread, provider thread and provider instance. The strong Claude native
   thread reference supplies the session ID for the environment-scoped
   `thread-claude/run-claude-retry` pair. The pinned continuation binds the
   retry to `delegate-first`. The linked `usage-retry` at December 1 00:12 UTC
   retains its $0.75 metered proxy valuation. Exact metered dollars in this
   slice are zero. Shared parent overhead has no valuation in this slice
   and stays outside the retry's usage. There is no residual allocation.
4. Append `hook_delivery.replay_rows`. For this delivery source, the repeated
   rule has the same invocation, event kind, group and rule ID. The read still
   yields one hook invocation, one distinct rule, one executed native call
   and one exclusive metered fact worth $0.75 in proxy valuation. The verified
   links stay stable. Then apply `ambiguous_run_variant` by dropping both
   run-binding inputs. The ambient thread alone leaves two candidate runs
   and an unresolved run and dispatch link. Native execution, the verified
   call-to-step link and the proxy total retain their independent evidence.

## Source pins

| Source | Commit | File SHA-256 |
| --- | --- | --- |
| AWB [policy hooks](https://github.com/onsager-ai/agent-workbench/blob/092111e8d86bece3a1129c4ef338621d73e7c641/website/docs/policy-hooks.md#awb-hookv1-schema) | `092111e8d86bece3a1129c4ef338621d73e7c641` | `75f24513b25308f0f4084d7a1a99e3614bcbf4f6e4d2d1bbcb3a2f5e401cdb7e` |
| AWB [producer fixture](https://github.com/onsager-ai/agent-workbench/blob/092111e8d86bece3a1129c4ef338621d73e7c641/tests/fixtures/hook-lineage-v1.jsonl) | `092111e8d86bece3a1129c4ef338621d73e7c641` | `d75d9f80836df969dde96658c1134cddbb68fa240125ac8a16c0b1fd0e939803` |
| Semon [T3 delegation fixture](https://github.com/onsager-ai/semon/blob/04d1e5bc453a88ff909305a9bc6598a3e5164de1/tests/fixtures/compatibility/t3-delegation.sql) | `04d1e5bc453a88ff909305a9bc6598a3e5164de1` | `1cfafd2ba63c97018476917a775659a2946aa04b87e7f22bfbe00a2950792b2b` |
| Ostrom [goal-work projection fixture](https://github.com/onsager-ai/ostrom/blob/634953a459acd02d71fe885872a9880126fb0430/src/platform/goal-work-projection.test.ts) | `634953a459acd02d71fe885872a9880126fb0430` | `cb0866a655d37b594635a5ee89b58e81a5da3d2680de4113154c7d855b6b072e` |
