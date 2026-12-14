# T3 delegation lineage

Use an `asi-query` build to read T3 dispatches from the published Semon store.
The tables are populated by the existing T3 materializer, including metadata
received through T3 telemetry Push v2. Check coverage first. A missing
`dim_t3_lineage_source` row means the origin has yet to publish lineage.
`unsupported` means the app-owned subagent projection shape was absent.
`partial` means the spawn transfer or turn-item shape was absent, so direct
run links can be present while initial runs remain unmatched.
`omitted_for_size` means the lineage cohort could not be published within the
Push budget with the base thread and run rows needed to support its edges.
`invalid_identifiers` means the source had a lineage ID that failed scalar
validation. Base telemetry remains available. `runs_truncated` indicates that
the origin left out run rows to meet the Push budget.

```sh
semon query sql --limit 100 --timeout-ms 5000 --params '["origin-a"]' \
  --query 'SELECT lineage_coverage, runs_truncated, _gen FROM dim_t3_lineage_source WHERE machine_key = $1'
```

Find dispatches by parent thread and inspect each recorded parent run and node.
A dispatch with null `ambiguity_reason` has at least one verified child-run
observation for that dispatch and its recorded child thread. The same snapshot
contains both thread rows and the exact parent and child run rows.

```sh
semon query sql --limit 100 --timeout-ms 5000 --params '["origin-a","thread-parent"]' \
  --query 'SELECT delegate_id, parent_run_id, parent_node_id, child_thread_id,
                  status, started_at, completed_at, ambiguity_reason, _gen
           FROM fact_t3_delegation
           WHERE machine_key = $1 AND parent_thread_id = $2
           ORDER BY updated_at DESC, delegate_id'
```

Count dispatches in `fact_t3_delegation`. Join to `fact_t3_delegation_run` on
`(machine_key, delegate_id)` for the individual child runs. Join a local
child run to `fact_t3_run` on `(machine_key, child_thread_id, child_run_id)`
against `(machine_key, thread_id, run_id)` for run status and timestamps.
A retry has its own run ID. A follow-up that T3 records as a new dispatch
has a new delegate ID. An unresolved child-run candidate has a null
`delegate_id` and a reason. A Parquet row's `_gen` is the Semon publication
generation that wrote that slice. The query response pins the read to a
manifest generation.

## Remote children

Supply a verified mapping from the parent origin and its T3 linked environment
ID to a destination Semon machine key. For example, pass
`--params '["origin-a","environment:b","origin-b"]' --limit 100 --timeout-ms 5000`
to `semon query sql` with the query below. Keep the mapping scoped to the
origin that recorded the dispatch. The result returns a child origin only
when the mapped origin has published both the exact thread row and the exact
run on that thread. An absent source run ID stays unresolved. If the
destination published telemetry but the thread row is absent, the query
returns `remote_thread_coverage_incomplete`. Push may trim that row
independently of runs, so even a retained run cannot establish the link.
With a retained thread, a missing run is unmatched only when the destination
published complete run coverage. A positive match is usable even when the
destination dropped unrelated rows. The thread coverage reason is returned
by this query only.

```sql
SELECT d.delegate_id,
       CASE WHEN r.run_id IS NOT NULL THEN r.machine_key END AS child_machine_key,
       d.remote_environment_id, d.remote_thread_id, d.remote_run_id,
       CASE
         WHEN d.ambiguity_reason <> 'remote_origin_unmapped' THEN d.ambiguity_reason
         WHEN d.remote_environment_id IS DISTINCT FROM $2 OR $3 IS NULL OR $3 = d.machine_key
           THEN 'remote_origin_unmapped'
         WHEN dst.machine_key IS NOT NULL AND t.thread_id IS NULL
           THEN 'remote_thread_coverage_incomplete'
         WHEN r.run_id IS NULL AND dst.runs_truncated IS DISTINCT FROM FALSE
           THEN 'remote_run_coverage_incomplete'
         WHEN r.run_id IS NULL THEN 'remote_run_unmatched'
       END AS ambiguity_reason,
       d._gen
  FROM fact_t3_delegation d
  LEFT JOIN dim_t3_lineage_source dst ON dst.machine_key = $3
  LEFT JOIN dim_t3_thread t
    ON d.ambiguity_reason = 'remote_origin_unmapped'
   AND d.remote_environment_id = $2
   AND $3 <> d.machine_key
   AND t.machine_key = $3 AND t.thread_id = d.remote_thread_id
  LEFT JOIN fact_t3_run r
    ON r.machine_key = t.machine_key
   AND r.thread_id = t.thread_id AND r.run_id = d.remote_run_id
 WHERE d.machine_key = $1 AND d.remote_environment_id IS NOT NULL
 ORDER BY d.updated_at DESC, d.delegate_id
```

## Source evidence

The reader uses the app-owned `orchestration_v2_projection_subagents` record
as the dispatch. T3 derives its task node ID from the dispatch command ID.
The parent run must exist on the recorded parent thread. A local child
binding needs a valid T3 thread chain and a source-recorded run association.
The initial run can be identified by the `subagent_spawn` transfer and its
task turn item. Other runs can carry `delegatedTaskId` directly or continue
a verified run via T3's recorded continuation IDs. A local app-owned task's
`cancelledRunId` also identifies the run when it belongs to the recorded
child thread. Conflicting evidence
and broken or cyclic chains produce unresolved observations. Timestamps
describe lifecycle and never match identities. The projection includes
only scalar IDs, status, timestamps, and coverage. The governed analytics
export excludes the dispatch and run edge tables.

- T3 schema and projection writer at the pinned source revision. [SQLite migration](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/apps/server/src/persistence/Migrations/OrchestrationV2/Subagents.ts) · [Projection writer](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/apps/server/src/orchestration-v2/ProjectionStore.ts#L3103)
- Local dispatch, initial target run, and follow-up implementation. [Orchestrator](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/apps/server/src/orchestration-v2/Orchestrator.ts#L10893) · [Local lifecycle test](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/apps/server/src/orchestration-v2/DelegatedChildTerminalRetry.test.ts#L217)
- Remote record schema and idempotent dispatch test. [Contract](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/packages/contracts/src/orchestrationV2.ts#L1111) · [Remote test](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/apps/server/src/orchestration-v2/RemoteDelegatedTask.test.ts#L192)
- Semon's sanitized fixture has a nested dispatch, a retry with its own run,
  unmatched and cyclic candidates, a wrong-thread parent run, and a remote
  reference with a local ID collision. [SQLite fixture](../../tests/fixtures/compatibility/t3-delegation.sql)
- T3's ID contract and the derived dispatch and thread IDs. [Entity IDs](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/packages/contracts/src/baseSchemas.ts#L313) · [ID allocator](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/packages/provider-core/src/server/IdAllocator.ts#L299)
- T3 records the cancellation target while holding the parent and child locks. [Cancellation](https://github.com/pingdotgg/t3code/blob/6cb4a1f53391de7a374e8d5f662e7c87e283588a/apps/server/src/orchestration-v2/Orchestrator.ts#L19512)
