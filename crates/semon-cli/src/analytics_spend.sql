-- One statement pins pricing, T3 evidence and usage to the same snapshot.
WITH bounds AS (
    SELECT epoch_ms(CAST($1 AS BIGINT)) AS now_utc, CAST($2 AS VARCHAR) AS hosts, CAST($3 AS VARCHAR) AS lanes,
           CAST($4 AS BOOLEAN) AS spend, TRY_CAST($5 AS TIMESTAMPTZ) AS quota_observed,
           date_trunc('day', now_utc) AS today,
           CASE WHEN spend THEN today - INTERVAL '89 days' ELSE now_utc - INTERVAL '24 hours' END AS window_start
), sessions AS (
    SELECT s.session_uid, s.native_session_id, s.harness_key, s.repo_key, lower(coalesce(
        json_extract_string(hosts, concat('/', s.machine_key)),
        m.display_name, s.machine_key
    )) AS host
    FROM dim_session s LEFT JOIN dim_machine m ON m.machine_key = s.machine_key CROSS JOIN bounds
), threads AS (
    SELECT th.machine_key, th.thread_id, th.updated_at,
           coalesce(root.workspace_root, th.workspace_root) AS workspace_root,
           coalesce(CASE WHEN th.repo_key <> 'unknown' THEN th.repo_key END, root.repo_key) AS repo_key
    FROM dim_t3_thread th
    LEFT JOIN dim_t3_thread root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
    WHERE (SELECT spend FROM bounds)
), step_threads AS (
    SELECT lower(r.machine_key) AS host, r.native_session_id, th.workspace_root, th.repo_key
    FROM fact_t3_run r JOIN threads th ON th.machine_key = r.machine_key AND th.thread_id = r.thread_id
    WHERE r.provider = 'codex' AND r.native_session_id IS NOT NULL
    QUALIFY row_number() OVER (
        PARTITION BY lower(r.machine_key), r.native_session_id ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), turn_threads AS (
    SELECT lower(machine_key) AS host, thread_id, workspace_root, repo_key FROM threads
    QUALIFY row_number() OVER (
        PARTITION BY lower(machine_key), thread_id ORDER BY updated_at DESC, machine_key
    ) = 1
), usage AS NOT MATERIALIZED (
    SELECT f.step_uid AS id, s.session_uid, s.host, s.harness_key, f.dt,
           CASE WHEN s.harness_key = 'claude' AND f.cache_unknown THEN 'kiro' ELSE s.harness_key END AS provider,
           false AS is_turn, epoch_ms(epoch_ms(f.ts)) AS ts, f.repo_key,
           CASE WHEN s.harness_key = 'codex' THEN s.native_session_id END AS native_session_id,
           NULL AS thread_id
    FROM fact_step f JOIN sessions s ON s.session_uid = f.session_uid
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity' AND f.dt <= CAST($7 AS VARCHAR)
    UNION ALL
    SELECT t.turn_uid, s.session_uid, s.host, s.harness_key, t.dt, 'antigravity', true,
           epoch_ms(epoch_ms(t.started_at)), s.repo_key, NULL, t.thread_id
    FROM fact_turn t JOIN sessions s ON s.session_uid = t.session_uid
    WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL AND t.dt <= CAST($7 AS VARCHAR)
), priced AS (
    SELECT f.step_uid AS id, epoch_ms(epoch_ms(f.ts)) AS ts, false AS is_turn, s.harness_key, f.model_key,
           f.exact_usd AS exact, coalesce(f.exact_usd, f.proxy_usd) AS usd,
           f.input_tokens + f.output_tokens + f.cache_read_tokens + f.cache_write_5m_tokens
               + f.cache_write_1h_tokens AS tokens
    FROM v_step_cost f JOIN sessions s ON s.session_uid = f.session_uid CROSS JOIN bounds
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
      AND f.dt BETWEEN CAST($6 AS VARCHAR) AND CAST($7 AS VARCHAR)
      AND epoch_ms(epoch_ms(f.ts)) BETWEEN window_start AND now_utc
    UNION ALL
    SELECT t.turn_uid, epoch_ms(epoch_ms(t.started_at)), true, 'antigravity',
           coalesce(t.executed_model, t.selected_model, 'unknown'), NULL, t.usd_est,
           greatest(0, t.input_tokens - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0))
               + coalesce(t.output_tokens, 0) + coalesce(t.cached_input_tokens, 0) + coalesce(t.cache_creation_tokens, 0)
    FROM v_turn_cost t CROSS JOIN bounds
    WHERE t.dt BETWEEN CAST($6 AS VARCHAR) AND CAST($7 AS VARCHAR)
      AND epoch_ms(epoch_ms(t.started_at)) BETWEEN window_start AND now_utc
), day_usage AS (
    SELECT u.id, u.is_turn, u.host, coalesce(st.workspace_root, tt.workspace_root) AS workspace_root,
           coalesce(CASE WHEN u.repo_key <> 'unknown' THEN u.repo_key END, st.repo_key, tt.repo_key, u.repo_key) AS repo_key
    FROM usage u CROSS JOIN bounds
    LEFT JOIN step_threads st ON st.host = u.host AND st.native_session_id = u.native_session_id
    LEFT JOIN turn_threads tt ON tt.host = u.host AND tt.thread_id = u.thread_id
    WHERE spend AND u.dt = CAST($8 AS VARCHAR) AND ts BETWEEN today AND now_utc
), lanes_today AS (
    SELECT id, is_turn, coalesce(
             CASE WHEN workspace_root IS NOT NULL THEN json_extract_string(lanes,
                 concat('/projects/', replace(replace(host, '~', '~0'), '/', '~1'), ':',
                     replace(replace(workspace_root, '~', '~0'), '/', '~1'))) END,
             json_extract_string(lanes, concat('/repos/', replace(replace(repo_key, '~', '~0'), '/', '~1'))),
             json_extract_string(lanes, concat('/repos/', replace(split_part(repo_key, '/', -1), '~', '~0'))),
             'unattributed'
           ) AS lane
    FROM day_usage CROSS JOIN bounds
), latest AS (
    SELECT max(ts) AS last_activity,
           max(ts) FILTER (WHERE NOT is_turn) AS last_step,
           max(ts) FILTER (WHERE is_turn) AS last_turn
    FROM usage CROSS JOIN bounds WHERE ts <= now_utc
), periods AS (
    SELECT 'today' AS period, today AS from_ts, now_utc AS to_ts FROM bounds
    UNION ALL SELECT '24h', now_utc - INTERVAL '24 hours', now_utc FROM bounds
    UNION ALL SELECT '7d', now_utc - INTERVAL '7 days', now_utc FROM bounds WHERE spend
    UNION ALL SELECT '30d', now_utc - INTERVAL '30 days', now_utc FROM bounds WHERE spend
    UNION ALL SELECT 'same_time_yesterday', today - INTERVAL '1 day', now_utc - INTERVAL '1 day' FROM bounds WHERE spend
    UNION ALL SELECT 'prev_7d', today - INTERVAL '7 days', today - INTERVAL '1 millisecond' FROM bounds WHERE spend
), report_groups AS (
    SELECT w.period, NULL AS day_bucket, NULL AS hour_bucket, NULL AS lane, NULL AS harness, NULL AS model,
           p.exact, p.usd, p.is_turn, p.tokens
    FROM periods w LEFT JOIN priced p ON p.ts BETWEEN w.from_ts AND w.to_ts
    UNION ALL
    SELECT NULL, date_trunc('day', p.ts),
           CASE WHEN p.ts >= date_trunc('hour', now_utc) - INTERVAL '47 hours'
                THEN date_trunc('hour', p.ts) END,
           l.lane, CASE WHEN p.ts >= today THEN p.harness_key END,
           CASE WHEN p.ts >= today THEN p.model_key END,
           p.exact, p.usd, p.is_turn, p.tokens
    FROM priced p LEFT JOIN lanes_today l USING (id, is_turn) CROSS JOIN bounds
    WHERE spend
), costs AS (
    SELECT CASE WHEN period IS NOT NULL THEN 'period'
                WHEN day_bucket IS NOT NULL THEN 'daily_90d'
                WHEN hour_bucket IS NOT NULL THEN 'hourly_48h'
                WHEN lane IS NOT NULL THEN 'by_lane' ELSE 'by_harness_model' END AS section,
           coalesce(period, strftime(day_bucket, '%Y-%m-%d'), strftime(hour_bucket, '%Y-%m-%dT%H'), lane, harness) AS label,
           model,
           coalesce(sum(exact), 0.0) AS exact_usd,
           coalesce(sum(usd) FILTER (WHERE NOT is_turn), 0.0) AS metered_exact_plus_proxy_usd,
           coalesce(sum(usd) FILTER (WHERE is_turn), 0.0) AS antigravity_list_usd,
           coalesce(sum(usd), 0.0) AS exact_plus_proxy_usd,
           coalesce(sum(tokens), 0) AS total_tokens,
           coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0) AS unpriced_tokens,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NOT NULL) AS priced_steps,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NULL) AS unpriced_steps
    FROM report_groups
    GROUP BY GROUPING SETS ((period), (day_bucket), (hour_bucket), (lane), (harness, model))
    HAVING label IS NOT NULL
), quota AS (
    SELECT count(*) FILTER (WHERE p.ts > l.last_turn - INTERVAL '5 hours') AS burn_proxy_5h_turns,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts > l.last_turn - INTERVAL '5 hours'), 0) AS burn_proxy_5h_tokens,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts > l.last_turn - INTERVAL '7 days'), 0) AS burn_proxy_7d_tokens,
           strftime(l.last_turn, '%Y-%m-%dT%H:%M:%S.%gZ') AS burn_proxy_as_of_utc,
           quota_observed IS NOT NULL AS cache_valid,
           coalesce(epoch_ms(now_utc) - epoch_ms(quota_observed) > 3600000, false) AS stale
    FROM bounds CROSS JOIN latest l LEFT JOIN priced p ON p.is_turn
    WHERE spend GROUP BY l.last_turn, now_utc, quota_observed
), freshness AS (
    SELECT strftime(now_utc, '%Y-%m-%dT%H:%M:%S.%gZ') AS generated_at_utc,
           strftime(today, '%Y-%m-%d') AS date_utc,
           strftime(last_activity, '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_activity_utc,
           strftime(last_step, '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_step_utc,
           strftime(last_turn, '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_turn_utc,
           CASE WHEN now_utc >= today + INTERVAL '10 minutes'
                THEN least(1.0, (epoch_ms(now_utc) - epoch_ms(today)) / 86400000.0)
           END AS elapsed_day_fraction
    FROM latest CROSS JOIN bounds
)
