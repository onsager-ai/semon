, sessions AS (
    SELECT s.session_uid, s.native_session_id, s.harness_key, s.repo_key, lower(coalesce(
        json_extract_string(hosts, concat('/', s.machine_key)),
        m.display_name, s.machine_key
    )) AS host
    FROM dim_session s LEFT JOIN dim_machine m ON m.machine_key = s.machine_key CROSS JOIN bounds
), observations AS (
    SELECT s.host, s.session_uid,
           CASE WHEN s.harness_key = 'claude' AND f.cache_unknown THEN 'kiro' ELSE s.harness_key END AS provider,
           epoch_ms(epoch_ms(f.ts)) AS ts, false AS is_turn,
           f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity' AS counts_as_activity,
           s.harness_key IN ('codex', 'kiro') OR (s.harness_key = 'claude' AND f.cache_unknown IS NOT NULL)
               AS counts_as_ingest
    FROM fact_step f JOIN sessions s ON s.session_uid = f.session_uid
    WHERE f.dt <= CAST($4 AS VARCHAR)
    UNION ALL
    SELECT s.host, s.session_uid, 'antigravity', epoch_ms(epoch_ms(t.started_at)), true, true, true
    FROM fact_turn t JOIN sessions s ON s.session_uid = t.session_uid
    WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
      AND t.dt <= CAST($4 AS VARCHAR)
), recent_activity AS (
    -- Keep the distinct-session windows exact across daily partitions.
    -- Ingest also includes nonexclusive and future-dated observations.
    SELECT host, provider,
           count(DISTINCT session_uid) FILTER (WHERE active_24h) AS sessions_24h,
           count(DISTINCT session_uid) FILTER (WHERE active_7d) AS sessions_7d,
           count(*) FILTER (WHERE active_24h AND NOT is_turn) AS steps_24h,
           count(*) FILTER (WHERE active_7d AND NOT is_turn) AS steps_7d,
           count(*) FILTER (WHERE active_24h AND is_turn) AS turns_24h,
           count(*) FILTER (WHERE active_7d AND is_turn) AS turns_7d,
           max(ts) FILTER (WHERE active AND NOT is_turn) AS last_step,
           max(ts) FILTER (WHERE active AND is_turn) AS last_turn,
           max(ts) FILTER (WHERE counts_as_ingest) AS last_ingest
    FROM (
        SELECT o.*, counts_as_activity AND ts <= now_utc AS active,
               active AND ts >= now_utc - INTERVAL '24 hours' AS active_24h,
               active AND ts >= now_utc - INTERVAL '7 days' AS active_7d
        FROM observations o CROSS JOIN bounds
    ) windows
    GROUP BY host, provider
), activity AS (
    SELECT host, provider,
           sum(sessions_24h) AS sessions_24h, sum(sessions_7d) AS sessions_7d,
           sum(steps_24h) AS steps_24h, sum(steps_7d) AS steps_7d,
           sum(turns_24h) AS turns_24h, sum(turns_7d) AS turns_7d,
           max(last_step) AS last_step, max(last_turn) AS last_turn, max(last_ingest) AS last_ingest
    FROM (
        SELECT * FROM recent_activity
    ) combined
    GROUP BY host, provider
)
