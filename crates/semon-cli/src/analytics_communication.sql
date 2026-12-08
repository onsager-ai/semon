WITH args AS (
    SELECT CAST(? AS BIGINT) AS since_ms, CAST(? AS BIGINT) AS pivot_ms,
           CAST(? AS BIGINT) AS now_ms, CAST(? AS BOOLEAN) AS tasks,
           CAST(? AS VARCHAR) AS chief,
           CAST(? AS STRUCT(host VARCHAR, thread VARCHAR, family VARCHAR)[]) AS parents,
           CAST(? AS BOOLEAN) AS all_threads,
           CAST(? AS VARCHAR) AS referenced_threads
), threads AS MATERIALIZED (
    SELECT machine_key, lower(ltrim(rtrim(machine_key))) AS host,
           thread_id, root_thread_id, workspace_root, repo_key, thread_role
    FROM dim_t3_thread
), parent_threads AS (
    SELECT p.* FROM (SELECT unnest(parents) AS p FROM args)
), requested_families AS MATERIALIZED (
    SELECT DISTINCT p.host, coalesce(t.root_thread_id, t.thread_id, p.family) AS family
    FROM parent_threads p LEFT JOIN threads t ON t.host = p.host AND t.thread_id = p.thread
), task_waits AS MATERIALIZED (
    SELECT lower(ltrim(rtrim(machine_key))) AS host, thread_id, request_id, status, has_answers,
           epoch_ms(issued_at) AS issued_ms, epoch_ms(resolved_at) AS resolved_ms
    FROM fact_t3_wait CROSS JOIN args
    WHERE tasks AND kind = 'user_input' AND status = 'pending'
), extra_threads AS (
    SELECT host, thread AS thread_id FROM parent_threads
    UNION
    SELECT host, thread_id FROM task_waits
    UNION
    SELECT host, family AS thread_id FROM requested_families
), scoped_threads AS MATERIALIZED (
    SELECT t.*, f.family IS NOT NULL AS in_family
    FROM threads t LEFT JOIN requested_families f
      ON f.host = t.host AND f.family = coalesce(t.root_thread_id, t.thread_id)
), task_runs AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host,
           coalesce(t.root_thread_id, t.thread_id) AS thread_id,
           r.status IN ('running', 'waiting') AS is_open,
           epoch_ms(r.started_at) AS started_ms,
           epoch_ms(r.completed_at) AS completed_ms,
           epoch_ms(r.requested_at) AS requested_ms
    FROM fact_t3_run r CROSS JOIN args
    JOIN scoped_threads t ON t.machine_key = r.machine_key AND t.thread_id = r.thread_id
    WHERE tasks AND t.thread_role = 'subagent' AND r.started_at IS NOT NULL
      AND r.run_id IS NOT NULL
      AND (r.completed_at IS NULL OR epoch_ms(r.completed_at) >= since_ms)
      AND (parents IS NULL OR t.in_family)
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(r.machine_key))),
                     coalesce(t.root_thread_id, t.thread_id), r.run_id
        ORDER BY r.started_at, r.thread_id
    ) = 1
), picked_up AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host, r.thread_id,
           epoch_ms(date_trunc('day', epoch_ms(epoch_ms(r.started_at)))) AS day_ms,
           epoch_ms(r.started_at) >= pivot_ms AS current_window,
           epoch_ms(r.started_at) - epoch_ms(r.requested_at) AS delay_ms
    FROM fact_t3_run r CROSS JOIN args
    WHERE NOT tasks AND epoch_ms(r.started_at) BETWEEN since_ms AND now_ms
      AND r.started_at >= r.requested_at
), queued AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host, r.thread_id, r.status,
           min(epoch_ms(r.requested_at)) AS oldest_ms, count(*) AS runs
    FROM fact_t3_run r CROSS JOIN args
    WHERE NOT tasks AND r.status IN ('queued', 'preparing', 'starting')
      AND epoch_ms(r.requested_at) <= now_ms
    GROUP BY host, r.thread_id, r.status
), communication_waits AS (
    SELECT lower(ltrim(rtrim(machine_key))) AS host, thread_id, request_id, status, has_answers,
           epoch_ms(issued_at) AS issued_ms, epoch_ms(resolved_at) AS resolved_ms
    FROM fact_t3_wait CROSS JOIN args
    WHERE NOT tasks AND kind = 'user_input' AND epoch_ms(issued_at) <= now_ms
      AND (chief IS NULL OR thread_id = chief)
      AND (status = 'pending' OR epoch_ms(issued_at) >= since_ms)
), active_threads AS (
    SELECT host, thread_id FROM picked_up
    UNION SELECT host, thread_id FROM queued
    UNION SELECT host, thread_id FROM communication_waits
    -- Keep host-qualified lane-map keys recognizable even on inactive hosts.
    UNION SELECT host, min(thread_id) FROM threads GROUP BY host
), communication_threads AS MATERIALIZED (
    SELECT t.host, t.thread_id, t.root_thread_id FROM threads t CROSS JOIN args
    WHERE NOT tasks AND (
        t.thread_role IS DISTINCT FROM 'subagent'
        OR referenced_threads IS NULL
        OR t.thread_id IN (SELECT unnest(json_extract_string(coalesce(referenced_threads, '[]'), '$[*]')) FROM args)
        OR EXISTS (SELECT 1 FROM active_threads a WHERE a.host = t.host AND a.thread_id = t.thread_id)
    )
), communication_keys AS (
    SELECT host, thread_id FROM communication_threads
    UNION SELECT host, root_thread_id FROM communication_threads WHERE root_thread_id IS NOT NULL
), evidence AS (
    SELECT 'thread' AS kind, t.host, t.thread_id, t.root_thread_id AS item_id,
           t.workspace_root AS first_text, t.repo_key AS second_text, t.thread_role = 'subagent' AS flag,
           CAST(NULL AS BIGINT) AS first_ms, CAST(NULL AS BIGINT) AS second_ms,
           CAST(NULL AS BIGINT) AS row_count, CAST(NULL AS BIGINT) AS requested_ms
    FROM scoped_threads t CROSS JOIN args
    WHERE (tasks AND ((t.thread_role IS DISTINCT FROM 'subagent'
           AND (all_threads OR parents IS NULL OR t.in_family))
       OR EXISTS (SELECT 1 FROM extra_threads e WHERE e.host = t.host AND e.thread_id = t.thread_id)))
       OR (NOT tasks AND EXISTS (
           SELECT 1 FROM communication_keys c
           WHERE c.host = t.host AND c.thread_id = t.thread_id
       ))
    UNION ALL
    SELECT 'run', host, thread_id, NULL, NULL, NULL, is_open,
           started_ms, completed_ms, NULL, requested_ms
    FROM task_runs
    UNION ALL
    SELECT 'wait', host, thread_id, request_id, status, NULL, has_answers,
           issued_ms, resolved_ms, NULL, NULL
    FROM task_waits
    UNION ALL
    SELECT 'pickup', host, thread_id, NULL, NULL, NULL, current_window,
           day_ms, CAST(sum(delay_ms) AS BIGINT), count(*), NULL
    FROM picked_up GROUP BY host, thread_id, day_ms, current_window
    UNION ALL
    SELECT 'queue', host, thread_id, NULL, status, NULL, NULL,
           oldest_ms, NULL, runs, NULL
    FROM queued
    UNION ALL
    SELECT 'wait', host, thread_id, CASE WHEN status = 'pending' THEN request_id END,
           status, NULL, has_answers, issued_ms, resolved_ms, NULL, NULL
    FROM communication_waits
), numbered AS (
    -- Evidence repeats long thread IDs across runs and metadata rows.
    -- Emit each string once per host and refer to it by its rank.
    SELECT *, row_number() OVER (PARTITION BY kind, host) AS n,
           dense_rank() OVER (PARTITION BY host ORDER BY thread_id) AS thread_ref,
           row_number() OVER (PARTITION BY host, thread_id) AS appearance
    FROM evidence
)
SELECT kind, host,
       list(CASE WHEN appearance = 1 THEN thread_id END) AS thread_ids,
       CASE WHEN count(item_id) > 0 THEN list(item_id) END AS item_ids,
       CASE WHEN count(first_text) > 0 THEN list(first_text) END AS first_texts,
       CASE WHEN count(second_text) > 0 THEN list(second_text) END AS second_texts,
       CASE WHEN count(flag) > 0 THEN list(flag) END AS flags,
       CASE WHEN count(first_ms) > 0 THEN list(first_ms) END AS first_times,
       CASE WHEN count(second_ms) > 0 THEN list(second_ms) END AS second_times,
       CASE WHEN count(row_count) > 0 THEN list(row_count) END AS counts,
       CASE WHEN count(requested_ms) > 0 THEN list(requested_ms) END AS requested_times,
       list(thread_ref) AS thread_refs
FROM numbered CROSS JOIN args GROUP BY kind, host, floor((n - 1) / 250.0), tasks
