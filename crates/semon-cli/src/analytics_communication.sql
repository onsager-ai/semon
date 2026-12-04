WITH args AS (
    SELECT CAST(? AS BIGINT) AS since_ms, CAST(? AS BIGINT) AS pivot_ms,
           CAST(? AS BIGINT) AS now_ms, CAST(? AS BOOLEAN) AS tasks,
           CAST(? AS VARCHAR) AS chief, CAST(? AS VARCHAR[]) AS pilot_keys
), picked_up AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host, r.thread_id,
           epoch_ms(date_trunc('day', epoch_ms(epoch_ms(r.started_at)))) AS day_ms,
           epoch_ms(r.started_at) >= pivot_ms AS current_window,
           epoch_ms(r.started_at) - epoch_ms(r.requested_at) AS delay_ms
    FROM fact_t3_run r CROSS JOIN args
    WHERE NOT tasks AND epoch_ms(r.started_at) BETWEEN since_ms AND now_ms
      AND r.started_at >= r.requested_at
), evidence AS (
    -- A request with pilot keys looks up only the corresponding runs.
    SELECT 'thread' AS kind, lower(ltrim(rtrim(machine_key))) AS host, thread_id, root_thread_id AS item_id,
           workspace_root AS first_text, repo_key AS second_text, thread_role = 'subagent' AS flag,
           CAST(NULL AS BIGINT) AS first_ms, CAST(NULL AS BIGINT) AS second_ms,
           CAST(NULL AS BIGINT) AS row_count
    FROM dim_t3_thread CROSS JOIN args
    WHERE array_length(pilot_keys) = 0
    UNION ALL
    SELECT 'run', lower(ltrim(rtrim(r.machine_key))), r.thread_id, r.run_id, r.status, r.executed_model, NULL,
           epoch_ms(r.started_at), epoch_ms(r.completed_at), r.ordinal
    FROM fact_t3_run r CROSS JOIN args
    LEFT JOIN dim_t3_thread t ON t.machine_key = r.machine_key AND t.thread_id = r.thread_id
    WHERE tasks AND epoch_ms(r.requested_at) <= now_ms
      AND ((array_length(pilot_keys) = 0 AND t.thread_role = 'subagent' AND epoch_ms(r.started_at) <= now_ms
            AND (r.completed_at IS NULL OR epoch_ms(r.completed_at) >= since_ms))
           OR concat('t:', r.thread_id) IN (SELECT unnest(pilot_keys) FROM args)
           OR concat('r:', r.run_id) IN (SELECT unnest(pilot_keys) FROM args))
    UNION ALL
    SELECT 'pickup', host, thread_id, NULL, NULL, NULL, current_window,
           day_ms, CAST(sum(delay_ms) AS BIGINT), count(*)
    FROM picked_up GROUP BY host, thread_id, day_ms, current_window
    UNION ALL
    SELECT 'queue', lower(ltrim(rtrim(r.machine_key))), r.thread_id, NULL, r.status, NULL, NULL,
           min(epoch_ms(r.requested_at)), NULL, count(*)
    FROM fact_t3_run r CROSS JOIN args
    WHERE NOT tasks AND r.status IN ('queued', 'preparing', 'starting')
      AND epoch_ms(r.requested_at) <= now_ms
    GROUP BY lower(ltrim(rtrim(r.machine_key))), r.thread_id, r.status
    UNION ALL
    SELECT 'wait', lower(ltrim(rtrim(machine_key))), thread_id, request_id, status, NULL, has_answers,
           epoch_ms(issued_at), epoch_ms(resolved_at), NULL
    FROM fact_t3_wait CROSS JOIN args
    WHERE array_length(pilot_keys) = 0 AND kind = 'user_input' AND epoch_ms(issued_at) <= now_ms
      AND ((tasks AND status = 'pending')
       OR (NOT tasks AND (chief IS NULL OR thread_id = chief)
               AND (status = 'pending' OR epoch_ms(issued_at) >= since_ms)))
), numbered AS (
    SELECT *, row_number() OVER (PARTITION BY kind, host) AS n FROM evidence
)
SELECT kind, host,
       list(thread_id) AS thread_ids, list(item_id) AS item_ids, list(first_text) AS first_texts,
       list(second_text) AS second_texts, list(flag) AS flags, list(first_ms) AS first_times,
       list(second_ms) AS second_times, list(row_count) AS counts
FROM numbered GROUP BY kind, host, floor((n - 1) / 250.0)
