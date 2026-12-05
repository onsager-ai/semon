-- One statement pins pricing, T3 evidence and usage to the same snapshot.
WITH bounds AS (
    SELECT epoch_ms(CAST($1 AS BIGINT)) AS now_utc, CAST($2 AS VARCHAR) AS hosts,
           date_trunc('day', now_utc) AS today, epoch_ms(CAST($5 AS BIGINT)) AS window_start
), sessions AS (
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
    WHERE f.dt <= CAST($4 AS VARCHAR) AND /* activity_floor */ true
    UNION ALL
    SELECT s.host, s.session_uid, 'antigravity', epoch_ms(epoch_ms(t.started_at)), true, true, true
    FROM fact_turn t JOIN sessions s ON s.session_uid = t.session_uid
    WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
      AND t.dt <= CAST($4 AS VARCHAR) AND /* activity_floor */ true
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
        /* historical_activity */
    ) combined
    GROUP BY host, provider
), source_times AS (
    SELECT s.source, max(a.last_ingest) AS last_ingest
    FROM (VALUES ('claude'), ('codex'), ('kiro'), ('antigravity')) s(source)
    LEFT JOIN activity a ON s.source = a.provider
    GROUP BY s.source
    UNION ALL
    SELECT 't3', epoch_ms(epoch_ms(max(materialized_at))) FROM dim_t3_source
), source_freshness AS (
    SELECT source,
           strftime(last_ingest, '%Y-%m-%dT%H:%M:%S.%gZ') AS last_ingest_utc,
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
    SELECT *, greatest(last_step, last_turn) AS last_seen
    FROM activity
    WHERE last_seen IS NOT NULL AND provider IN ('codex', 'claude', 'kiro', 'antigravity')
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
), priced_facts AS (
    SELECT f.step_uid AS id, f.session_uid, f.dt, f.repo_key, NULL AS thread_id,
           epoch_ms(epoch_ms(f.ts)) AS ts, false AS is_turn, s.harness_key, f.model_key,
           f.exact_usd AS exact, coalesce(f.exact_usd, f.proxy_usd) AS usd,
           f.input_tokens + f.output_tokens + f.cache_read_tokens + f.cache_write_5m_tokens
               + f.cache_write_1h_tokens AS tokens, 1::BIGINT AS row_count
    FROM v_step_cost f JOIN sessions s ON s.session_uid = f.session_uid CROSS JOIN bounds
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
      AND f.dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
      AND epoch_ms(epoch_ms(f.ts)) BETWEEN window_start AND now_utc
    UNION ALL
    SELECT t.turn_uid, t.session_uid, t.dt, NULL, t.thread_id, epoch_ms(epoch_ms(t.started_at)), true,
           'antigravity', coalesce(t.executed_model, t.selected_model, 'unknown'), NULL, t.usd_est,
           greatest(0, t.input_tokens - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0))
               + coalesce(t.output_tokens, 0) + coalesce(t.cached_input_tokens, 0) + coalesce(t.cache_creation_tokens, 0),
           1::BIGINT
    FROM v_turn_cost t CROSS JOIN bounds
    WHERE t.dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
      AND epoch_ms(epoch_ms(t.started_at)) BETWEEN window_start AND now_utc
), priced_raw AS (
    SELECT * FROM priced_facts WHERE /* raw_pricing_days */ true
), priced AS (
    SELECT * FROM priced_raw
    /* daily_usage */
)
