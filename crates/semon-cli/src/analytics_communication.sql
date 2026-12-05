WITH args AS (
    SELECT CAST(? AS BIGINT) AS since_ms, CAST(? AS BIGINT) AS pivot_ms,
           CAST(? AS BIGINT) AS now_ms, CAST(? AS BOOLEAN) AS tasks,
           CAST(? AS VARCHAR) AS chief, CAST(? AS VARCHAR) AS packed_keys,
           CAST(? AS BOOLEAN) AS base_evidence,
           CAST(? AS STRUCT(host VARCHAR, thread VARCHAR, family VARCHAR)[]) AS parents,
           CAST(? AS BOOLEAN) AS all_threads
), pilot_keys AS (
    SELECT unnest(json_extract_string(
        CASE WHEN starts_with(packed_keys, '[') THEN packed_keys
             ELSE concat('["', replace(packed_keys, ',', '","'), '"]') END,
        '$[*]')) AS lookup_key
    FROM args
), threads AS MATERIALIZED (
    SELECT machine_key, lower(ltrim(rtrim(machine_key))) AS host,
           thread_id, root_thread_id, workspace_root, repo_key, thread_role
    FROM dim_t3_thread CROSS JOIN args WHERE base_evidence
), parent_threads AS (
    SELECT p.* FROM (SELECT unnest(parents) AS p FROM args)
), requested_families AS MATERIALIZED (
    SELECT DISTINCT p.host, coalesce(t.root_thread_id, t.thread_id, p.family) AS family
    FROM parent_threads p LEFT JOIN threads t ON t.host = p.host AND t.thread_id = p.thread
), task_waits AS MATERIALIZED (
    SELECT lower(ltrim(rtrim(machine_key))) AS host, thread_id, request_id, status, has_answers,
           epoch_ms(issued_at) AS issued_ms, epoch_ms(resolved_at) AS resolved_ms
    FROM fact_t3_wait CROSS JOIN args
    WHERE tasks AND base_evidence AND kind = 'user_input' AND status = 'pending'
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
), task_run_matches AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host, r.thread_id, r.run_id, r.status,
           r.executed_model, epoch_ms(r.started_at) AS started_ms,
           epoch_ms(r.completed_at) AS completed_ms, r.ordinal,
           epoch_ms(r.requested_at) AS requested_ms,
           t.thread_role = 'subagent' AND r.started_at IS NOT NULL
               AND (parents IS NULL OR t.in_family) AS base_run,
           (concat('t:', r.thread_id) IN (SELECT lookup_key FROM pilot_keys)
             OR concat('r:', r.run_id) IN (SELECT lookup_key FROM pilot_keys)) AS pilot_run
    FROM fact_t3_run r CROSS JOIN args
    LEFT JOIN scoped_threads t ON t.machine_key = r.machine_key AND t.thread_id = r.thread_id
    WHERE tasks AND (base_evidence OR packed_keys <> '[]')
), picked_up AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host, r.thread_id,
           epoch_ms(date_trunc('day', epoch_ms(epoch_ms(r.started_at)))) AS day_ms,
           epoch_ms(r.started_at) >= pivot_ms AS current_window,
           epoch_ms(r.started_at) - epoch_ms(r.requested_at) AS delay_ms
    FROM fact_t3_run r CROSS JOIN args
    WHERE NOT tasks AND epoch_ms(r.started_at) BETWEEN since_ms AND now_ms
      AND r.started_at >= r.requested_at
), evidence AS (
    SELECT 'thread' AS kind, t.host, t.thread_id, t.root_thread_id AS item_id,
           t.workspace_root AS first_text, t.repo_key AS second_text, t.thread_role = 'subagent' AS flag,
           CAST(NULL AS BIGINT) AS first_ms, CAST(NULL AS BIGINT) AS second_ms,
           CAST(NULL AS BIGINT) AS row_count, CAST(NULL AS BIGINT) AS requested_ms
    FROM scoped_threads t CROSS JOIN args
    WHERE NOT tasks OR all_threads OR parents IS NULL OR t.in_family
       OR EXISTS (SELECT 1 FROM extra_threads e WHERE e.host = t.host AND e.thread_id = t.thread_id)
    UNION ALL
    SELECT unnest(CASE WHEN base_run AND pilot_run THEN ['run', 'pilot_run']
                       WHEN base_run THEN ['run'] ELSE ['pilot_run'] END),
           host, thread_id, run_id, status, executed_model, NULL,
           started_ms, completed_ms, ordinal, requested_ms
    FROM task_run_matches WHERE base_run OR pilot_run
    UNION ALL
    SELECT 'wait', host, thread_id, request_id, status, NULL, has_answers,
           issued_ms, resolved_ms, NULL, NULL
    FROM task_waits
    UNION ALL
    SELECT 'pickup', host, thread_id, NULL, NULL, NULL, current_window,
           day_ms, CAST(sum(delay_ms) AS BIGINT), count(*), NULL
    FROM picked_up GROUP BY host, thread_id, day_ms, current_window
    UNION ALL
    SELECT 'queue', lower(ltrim(rtrim(r.machine_key))), r.thread_id, NULL, r.status, NULL, NULL,
           min(epoch_ms(r.requested_at)), NULL, count(*), NULL
    FROM fact_t3_run r CROSS JOIN args
    WHERE NOT tasks AND r.status IN ('queued', 'preparing', 'starting')
      AND epoch_ms(r.requested_at) <= now_ms
    GROUP BY lower(ltrim(rtrim(r.machine_key))), r.thread_id, r.status
    UNION ALL
    SELECT 'wait', lower(ltrim(rtrim(machine_key))), thread_id, request_id, status, NULL, has_answers,
           epoch_ms(issued_at), epoch_ms(resolved_at), NULL, NULL
    FROM fact_t3_wait CROSS JOIN args
    WHERE NOT tasks AND base_evidence AND kind = 'user_input' AND epoch_ms(issued_at) <= now_ms
      AND (chief IS NULL OR thread_id = chief)
      AND (status = 'pending' OR epoch_ms(issued_at) >= since_ms)
), numbered AS (
    SELECT *, row_number() OVER (PARTITION BY kind, host) AS n FROM evidence
)
SELECT kind, host,
       list(thread_id) AS thread_ids, list(item_id) AS item_ids, list(first_text) AS first_texts,
       list(second_text) AS second_texts, list(flag) AS flags, list(first_ms) AS first_times,
       list(second_ms) AS second_times, list(row_count) AS counts, list(requested_ms) AS requested_times
FROM numbered GROUP BY kind, host, floor((n - 1) / 250.0)
