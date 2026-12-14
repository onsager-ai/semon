# Factory digest SQL

Run these queries against the ASI v11 store on each T3 origin after
`semon analytics materialize --t3-db PATH`. Pass a SQL block to
`semon query sql --query '…'` or save it as a file and run
`semon query sql --query "$(cat query.sql)"`. Check `truncated` in the
response and use `--limit` if needed. [T3 delegation lineage](t3-delegation.md) provides exact dispatch and child-run keys.

A lane is a T3 thread family identified by `(machine_key, root_thread_id)`.
Join T3 facts to threads on both `machine_key` and `thread_id`. Use the root
thread ID to match your lane roster. Project titles are display labels and
can repeat. Materialization derives repository keys from the Git origin at each
project's workspace root. Workspaces without a remote Git origin and snapshots
materialized with recorded facts use `unknown`. The wait recipes retain
observations with an unknown lane when a thread or its root cannot be resolved.

## Owner touches per UTC day

Count typed messages, recorded user-input answers, and saved secrets. Prompts
are listed separately as demand signals. A resolved approval has no owner
attribution in this snapshot.

```sql
SELECT date_key,
       sum(typed_messages + user_input_answered + secret_saved) AS owner_touches,
       sum(typed_messages) AS typed_messages,
       sum(user_input_answered) AS user_input_answers,
       sum(secret_saved) AS secrets_saved,
       sum(user_input_issued) AS user_input_requests,
       sum(secret_prompts) AS secret_requests
FROM fact_t3_owner_interaction_hour
GROUP BY date_key
ORDER BY date_key DESC
```

Answered user-input requests are the owner-touch component attributable to a lane
and repo. The hourly source aggregates messages and secrets before attribution.
Converting through epoch milliseconds gives `strftime` a UTC timestamp
regardless of the session time zone.

```sql
SELECT CAST(strftime(epoch_ms(epoch_ms(w.resolved_at)), '%Y%m%d') AS INTEGER) AS date_key,
       w.machine_key, t.root_thread_id AS lane_thread_id,
       coalesce(t.repo_key, 'unknown') AS repo_key,
       count(*) AS user_input_answers
FROM fact_t3_wait w
LEFT JOIN dim_t3_thread t USING (machine_key, thread_id)
WHERE w.kind = 'user_input' AND w.status = 'resolved' AND w.has_answers
  AND w.resolved_at IS NOT NULL
GROUP BY date_key, w.machine_key, lane_thread_id, repo_key
ORDER BY date_key DESC, w.machine_key, lane_thread_id, repo_key
```

## Lane active hours and idle time

Measure the 24 hours ending at each origin's latest materialization, clipped to
source coverage and the root thread's creation time. Active hours count the
union of recorded run intervals across the lane. A started run in `running`
or `waiting` without a completion counts through the snapshot. Run intervals
can include time spent waiting. Idle hours are observed window hours with no
active run, and the trailing idle gap starts at the last active interval end or
the window start. Whether goal work was available during an idle gap comes
from the digest's goal roster.

```sql
WITH lanes AS (
    SELECT t.machine_key, t.thread_id AS lane_thread_id, t.project_title, t.repo_key,
           greatest(epoch_ms(s.coverage_start_at), epoch_ms(t.created_at),
                    epoch_ms(s.materialized_at) - 86400000) AS window_start,
           epoch_ms(s.materialized_at) AS window_end
    FROM dim_t3_thread t
    JOIN dim_t3_source s USING (machine_key)
    WHERE t.thread_id = t.root_thread_id AND s.coverage_start_at IS NOT NULL
), intervals AS (
    SELECT l.machine_key, l.lane_thread_id, r.run_id,
           greatest(epoch_ms(r.started_at), l.window_start) AS start_ms,
           least(l.window_end,
                 coalesce(epoch_ms(r.completed_at), l.window_end)) AS end_ms
    FROM fact_t3_run r
    JOIN dim_t3_thread t USING (machine_key, thread_id)
    JOIN lanes l ON l.machine_key = t.machine_key AND l.lane_thread_id = t.root_thread_id
    WHERE r.started_at IS NOT NULL
      AND (r.completed_at IS NOT NULL OR r.status IN ('running', 'waiting'))
), ordered AS (
    SELECT machine_key, lane_thread_id, start_ms, end_ms,
           max(end_ms) OVER (
               PARTITION BY machine_key, lane_thread_id
               ORDER BY start_ms, end_ms, run_id
               ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
           ) AS prior_end_ms
    FROM intervals
    WHERE end_ms > start_ms
), activity AS (
    SELECT machine_key, lane_thread_id, max(end_ms) AS last_end_ms,
           sum(greatest(0, end_ms - greatest(start_ms, coalesce(prior_end_ms, start_ms)))) AS active_ms
    FROM ordered
    GROUP BY machine_key, lane_thread_id
)
SELECT l.machine_key, l.lane_thread_id, l.project_title, l.repo_key,
       coalesce(a.active_ms, 0) / 3600000.0 AS active_hours,
       (l.window_end - l.window_start - coalesce(a.active_ms, 0)) / 3600000.0 AS idle_hours,
       (l.window_end - coalesce(a.last_end_ms, l.window_start)) / 3600000.0 AS trailing_idle_hours
FROM lanes l
LEFT JOIN activity a USING (machine_key, lane_thread_id)
WHERE l.window_end > l.window_start
ORDER BY l.machine_key, l.lane_thread_id
```

## Lane wait latency

Report valid resolved wait durations separately from the age of open pending
waits. Open ages use the origin's materialization time so they reflect the
snapshot.

```sql
WITH waits AS (
    SELECT w.machine_key, t.root_thread_id AS lane_thread_id,
           coalesce(t.repo_key, 'unknown') AS repo_key, w.kind, w.status,
           CASE WHEN w.status = 'resolved' THEN w.duration_ms
                WHEN w.status = 'pending' AND w.resolved_at IS NULL
                THEN epoch_ms(s.materialized_at) - epoch_ms(w.issued_at) END AS wait_ms
    FROM fact_t3_wait w
    JOIN dim_t3_source s USING (machine_key)
    LEFT JOIN dim_t3_thread t USING (machine_key, thread_id)
    WHERE w.kind IN ('user_input', 'approval')
      AND w.status IN ('resolved', 'pending')
)
SELECT machine_key, lane_thread_id, repo_key, kind, status,
       count(*) AS waits,
       quantile_cont(wait_ms, 0.5) / 60000.0 AS p50_minutes,
       quantile_cont(wait_ms, 0.9) / 60000.0 AS p90_minutes
FROM waits
WHERE wait_ms >= 0
GROUP BY machine_key, lane_thread_id, repo_key, kind, status
ORDER BY machine_key, lane_thread_id, repo_key, kind, status
```

## Worker run duration

Measure wall-clock minutes from run start to completion for subagent threads,
including failed runs that have both timestamps. Queue time is outside this
interval. The role identifies a T3 subagent and does not distinguish implementers
from reviewers. A Worker thread can have several runs, so each percentile
describes individual runs.

```sql
SELECT r.machine_key, t.root_thread_id AS lane_thread_id, t.repo_key, t.thread_role,
       coalesce(r.executed_model, r.selected_model) AS model,
       count(*) AS runs,
       quantile_cont(r.duration_ms, 0.5) / 60000.0 AS p50_minutes,
       quantile_cont(r.duration_ms, 0.9) / 60000.0 AS p90_minutes
FROM fact_t3_run r
JOIN dim_t3_thread t USING (machine_key, thread_id)
WHERE t.thread_role = 'subagent' AND r.duration_ms IS NOT NULL
GROUP BY r.machine_key, lane_thread_id, t.repo_key, t.thread_role, model
ORDER BY r.machine_key, lane_thread_id, t.repo_key, t.thread_role, model
```
