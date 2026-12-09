WITH args AS (SELECT $3::BIGINT AS since_ms, $4::BIGINT AS now_ms), families AS (
    SELECT lower(ltrim(rtrim(th.machine_key))) AS host, th.thread_id,
           coalesce(th.root_thread_id, th.thread_id) AS family, th.machine_key, th.workspace_root, th.repo_key, th.parent_thread_id,
           IF(th.thread_role = 'subagent', 'delegated_child', 'root') AS thread_role
    FROM dim_t3_thread th
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(th.machine_key))), th.thread_id ORDER BY th.updated_at DESC, th.machine_key
    ) = 1
), native_links AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host,
           IF(r.provider = 'claudeAgent', 'claude', r.provider) AS provider,
           r.native_session_id, r.thread_id
    FROM fact_t3_run r
    WHERE r.native_session_id IS NOT NULL
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(r.machine_key))),
                     IF(r.provider = 'claudeAgent', 'claude', r.provider), r.native_session_id
        ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), active_runs AS (
    SELECT DISTINCT lower(ltrim(rtrim(r.machine_key))) AS host, r.thread_id
    FROM fact_t3_run r CROSS JOIN args
    WHERE epoch_ms(r.requested_at) < now_ms
      AND (epoch_ms(coalesce(r.completed_at, r.started_at, r.requested_at)) >= since_ms
           OR r.status IN ('running', 'waiting', 'queued', 'preparing', 'starting'))
)
SELECT f.host, f.thread_id, f.family, f.parent_thread_id, f.thread_role,
       coalesce(root.workspace_root, f.workspace_root),
       coalesce(CASE WHEN f.repo_key <> 'unknown' THEN f.repo_key END, root.repo_key),
       EXISTS (SELECT 1 FROM native_links n WHERE n.host = f.host AND n.thread_id = f.thread_id),
       EXISTS (SELECT 1 FROM active_runs r WHERE r.host = f.host AND r.thread_id = f.thread_id)
FROM families f LEFT JOIN families root ON root.host = f.host AND root.thread_id = f.family
WHERE f.host > $1::VARCHAR OR (f.host = $1::VARCHAR AND f.thread_id > $2::VARCHAR)
ORDER BY f.host, f.thread_id LIMIT 4000
