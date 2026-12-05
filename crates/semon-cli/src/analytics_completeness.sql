, step_ingest AS (
    SELECT max(f.ts) FILTER (WHERE s.harness_key = 'claude' AND NOT f.cache_unknown) AS claude,
           max(f.ts) FILTER (WHERE s.harness_key = 'codex') AS codex,
           max(f.ts) FILTER (WHERE s.harness_key = 'kiro'
                             OR (s.harness_key = 'claude' AND f.cache_unknown)) AS kiro
    FROM fact_step f JOIN dim_session s ON s.session_uid = f.session_uid
    WHERE f.dt <= CAST($7 AS VARCHAR)
), source_times AS (
    SELECT 'claude' AS source, claude AS last_ingest FROM step_ingest
    UNION ALL SELECT 'codex', codex FROM step_ingest
    UNION ALL SELECT 'kiro', kiro FROM step_ingest
    UNION ALL SELECT 'antigravity', max(t.started_at)
    FROM fact_turn t JOIN dim_session s ON s.session_uid = t.session_uid
    WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL AND t.dt <= CAST($7 AS VARCHAR)
    UNION ALL SELECT 't3', max(materialized_at) FROM dim_t3_source
), source_freshness AS (
    SELECT source,
           strftime(epoch_ms(epoch_ms(last_ingest)), '%Y-%m-%dT%H:%M:%S.%gZ') AS last_ingest_utc,
           CASE WHEN last_ingest IS NOT NULL
                THEN round(greatest(0.0, (epoch_ms(now_utc) - epoch_ms(last_ingest)) / 60000.0), 2)
           END AS lag_minutes
    FROM source_times CROSS JOIN bounds
), t3_sources AS (
    SELECT lower(machine_key) AS host,
           strftime(epoch_ms(epoch_ms(coverage_start_at)), '%Y-%m-%dT%H:%M:%S.%gZ') AS coverage_start_utc,
           strftime(epoch_ms(epoch_ms(latest_interaction_at)), '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_interaction_utc,
           strftime(epoch_ms(epoch_ms(latest_run_at)), '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_run_utc,
           strftime(epoch_ms(epoch_ms(materialized_at)), '%Y-%m-%dT%H:%M:%S.%gZ') AS materialized_at_utc
    FROM dim_t3_source
), t3_activity AS (
    SELECT lower(r.machine_key) AS host, lower(r.provider) AS provider,
           count(*) FILTER (WHERE epoch_ms(epoch_ms(r.requested_at)) >= now_utc - INTERVAL '24 hours') AS runs_24h,
           count(*) FILTER (WHERE epoch_ms(epoch_ms(r.requested_at)) >= now_utc - INTERVAL '7 days') AS runs_7d,
           max(epoch_ms(epoch_ms(r.requested_at))) AS last_run
    FROM fact_t3_run r CROSS JOIN bounds
    WHERE epoch_ms(epoch_ms(r.requested_at)) <= now_utc
    GROUP BY lower(r.machine_key), lower(r.provider)
), semon_activity AS (
    SELECT host, provider,
           count(DISTINCT session_uid) FILTER (WHERE ts >= now_utc - INTERVAL '24 hours') AS sessions_24h,
           count(DISTINCT session_uid) FILTER (WHERE ts >= now_utc - INTERVAL '7 days') AS sessions_7d,
           count(*) FILTER (WHERE NOT is_turn AND ts >= now_utc - INTERVAL '24 hours') AS steps_24h,
           count(*) FILTER (WHERE NOT is_turn AND ts >= now_utc - INTERVAL '7 days') AS steps_7d,
           count(*) FILTER (WHERE is_turn AND ts >= now_utc - INTERVAL '24 hours') AS turns_24h,
           count(*) FILTER (WHERE is_turn AND ts >= now_utc - INTERVAL '7 days') AS turns_7d,
           max(ts) AS last_seen
    FROM usage CROSS JOIN bounds
    WHERE ts <= now_utc AND provider IN ('codex', 'claude', 'kiro', 'antigravity')
    GROUP BY host, provider
), host_provider AS (
    SELECT coalesce(t.host, s.host) AS host, coalesce(t.provider, s.provider) AS provider,
           coalesce(t.runs_24h, 0) AS t3_runs_24h, coalesce(t.runs_7d, 0) AS t3_runs_7d,
           strftime(t.last_run, '%Y-%m-%dT%H:%M:%S.%gZ') AS t3_last_run_utc,
           coalesce(s.sessions_24h, 0) AS semon_sessions_24h,
           coalesce(s.sessions_7d, 0) AS semon_sessions_7d,
           coalesce(s.steps_24h, 0) AS semon_steps_24h, coalesce(s.steps_7d, 0) AS semon_steps_7d,
           coalesce(s.turns_24h, 0) AS semon_turns_24h, coalesce(s.turns_7d, 0) AS semon_turns_7d,
           strftime(s.last_seen, '%Y-%m-%dT%H:%M:%S.%gZ') AS semon_last_seen_utc,
           coalesce(t.runs_24h, 0) > 0 AND coalesce(s.steps_24h, 0) = 0
               AND coalesce(s.turns_24h, 0) = 0 AS silent_over_24h_with_t3_runs
    FROM t3_activity t FULL OUTER JOIN semon_activity s ON t.host = s.host AND t.provider = s.provider
)
SELECT 'cost' AS section, CAST(to_json(c) AS VARCHAR) AS payload FROM costs c
UNION ALL SELECT 'quota', CAST(to_json(q) AS VARCHAR) FROM quota q
UNION ALL SELECT 'freshness', CAST(to_json(f) AS VARCHAR) FROM freshness f
UNION ALL SELECT 'host_provider', CAST(to_json(h) AS VARCHAR) FROM host_provider h
UNION ALL SELECT 't3_source', CAST(to_json(t) AS VARCHAR) FROM t3_sources t
UNION ALL SELECT 'source_freshness', CAST(to_json(s) AS VARCHAR) FROM source_freshness s
