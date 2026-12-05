, spend_bounds AS (
    SELECT *, CAST($6 AS VARCHAR) AS lanes, TRY_CAST($7 AS TIMESTAMPTZ) AS quota_observed,
           now_utc - INTERVAL '24 hours' AS start_24h, now_utc - INTERVAL '7 days' AS start_7d,
           now_utc - INTERVAL '30 days' AS start_30d, now_utc - INTERVAL '1 day' AS yesterday_end
    FROM bounds
), threads AS (
    SELECT th.machine_key, th.thread_id, th.updated_at,
           coalesce(root.workspace_root, th.workspace_root) AS workspace_root,
           coalesce(CASE WHEN th.repo_key <> 'unknown' THEN th.repo_key END, root.repo_key) AS repo_key
    FROM dim_t3_thread th
    LEFT JOIN dim_t3_thread root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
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
), day_usage AS (
    SELECT DISTINCT p.id, p.is_turn, s.host,
           CASE WHEN NOT p.is_turn AND p.harness_key = 'codex' THEN s.native_session_id END AS native_session_id,
           p.thread_id, CASE WHEN p.is_turn THEN s.repo_key ELSE p.repo_key END AS repo_key
    FROM priced p JOIN sessions s ON s.session_uid = p.session_uid CROSS JOIN bounds
    WHERE p.dt = CAST($8 AS VARCHAR) AND p.ts >= today
      AND (NOT p.is_turn OR s.harness_key = 'antigravity')
), lanes_today AS (
    SELECT id, is_turn, coalesce(
             CASE WHEN workspace_root IS NOT NULL THEN json_extract_string(lanes,
                 concat('/projects/', replace(replace(host, '~', '~0'), '/', '~1'), ':',
                     replace(replace(workspace_root, '~', '~0'), '/', '~1'))) END,
             json_extract_string(lanes, concat('/repos/', replace(replace(repo_key, '~', '~0'), '/', '~1'))),
             json_extract_string(lanes, concat('/repos/', replace(split_part(repo_key, '/', -1), '~', '~0'))),
             'unattributed'
           ) AS lane
    FROM (
        SELECT u.id, u.is_turn, u.host, coalesce(st.workspace_root, tt.workspace_root) AS workspace_root,
               coalesce(CASE WHEN u.repo_key <> 'unknown' THEN u.repo_key END,
                        st.repo_key, tt.repo_key, u.repo_key) AS repo_key
        FROM day_usage u
        LEFT JOIN step_threads st ON st.host = u.host AND st.native_session_id = u.native_session_id
        LEFT JOIN turn_threads tt ON tt.host = u.host AND tt.thread_id = u.thread_id
    ) attributed CROSS JOIN spend_bounds
), periods AS (
    SELECT 'today' AS period, today AS from_ts, now_utc AS to_ts FROM spend_bounds
    UNION ALL SELECT '24h', start_24h, now_utc FROM spend_bounds
    UNION ALL SELECT '7d', start_7d, now_utc FROM spend_bounds
    UNION ALL SELECT '30d', start_30d, now_utc FROM spend_bounds
    UNION ALL SELECT 'same_time_yesterday', today - INTERVAL '1 day', yesterday_end FROM spend_bounds
    UNION ALL SELECT 'prev_7d', today - INTERVAL '7 days', today - INTERVAL '1 millisecond' FROM spend_bounds
), report_groups AS (
    SELECT date_trunc('day', p.ts) AS day_bucket,
           -- Split only the UTC days crossed by a rolling-period boundary.
           greatest(day_bucket,
               CASE WHEN p.ts >= start_24h THEN start_24h END,
               CASE WHEN p.ts > yesterday_end THEN yesterday_end + INTERVAL '1 millisecond' END,
               CASE WHEN p.ts >= start_7d THEN start_7d END,
               CASE WHEN p.ts >= start_30d THEN start_30d END) AS period_bucket,
           CASE WHEN p.ts >= date_trunc('hour', now_utc) - INTERVAL '47 hours'
                THEN date_trunc('hour', p.ts) END AS hour_bucket,
           l.lane, CASE WHEN p.ts >= today THEN p.harness_key END AS harness,
           CASE WHEN p.ts >= today THEN p.model_key END AS model,
           p.exact, p.usd, p.is_turn, p.tokens, p.row_count
    FROM priced p LEFT JOIN lanes_today l USING (id, is_turn) CROSS JOIN spend_bounds
), bucket_costs AS (
    SELECT period_bucket, day_bucket, hour_bucket, lane, harness, model,
           coalesce(sum(exact), 0.0) AS exact_usd,
           coalesce(sum(usd) FILTER (WHERE NOT is_turn), 0.0) AS metered_exact_plus_proxy_usd,
           coalesce(sum(usd) FILTER (WHERE is_turn), 0.0) AS antigravity_list_usd,
           coalesce(sum(usd), 0.0) AS exact_plus_proxy_usd,
           coalesce(sum(tokens), 0) AS total_tokens,
           coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0) AS unpriced_tokens,
           coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NOT NULL), 0) AS priced_steps,
           coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NULL), 0) AS unpriced_steps
    FROM report_groups
    GROUP BY GROUPING SETS ((period_bucket), (day_bucket), (hour_bucket), (lane), (harness, model))
), costs AS (
    SELECT 'period' AS section, w.period AS label, NULL AS model,
           coalesce(sum(p.exact_usd), 0.0) AS exact_usd,
           coalesce(sum(p.metered_exact_plus_proxy_usd), 0.0) AS metered_exact_plus_proxy_usd,
           coalesce(sum(p.antigravity_list_usd), 0.0) AS antigravity_list_usd,
           coalesce(sum(p.exact_plus_proxy_usd), 0.0) AS exact_plus_proxy_usd,
           coalesce(sum(p.total_tokens), 0) AS total_tokens,
           coalesce(sum(p.unpriced_tokens), 0) AS unpriced_tokens,
           coalesce(sum(p.priced_steps), 0) AS priced_steps,
           coalesce(sum(p.unpriced_steps), 0) AS unpriced_steps
    FROM periods w LEFT JOIN bucket_costs p ON p.period_bucket BETWEEN w.from_ts AND w.to_ts
    GROUP BY w.period
    UNION ALL
    SELECT CASE WHEN day_bucket IS NOT NULL THEN 'daily_90d'
                WHEN hour_bucket IS NOT NULL THEN 'hourly_48h'
                WHEN lane IS NOT NULL THEN 'by_lane' ELSE 'by_harness_model' END AS section,
           coalesce(strftime(day_bucket, '%Y-%m-%d'), strftime(hour_bucket, '%Y-%m-%dT%H'), lane, harness) AS label,
           model, exact_usd, metered_exact_plus_proxy_usd, antigravity_list_usd, exact_plus_proxy_usd,
           total_tokens, unpriced_tokens, priced_steps, unpriced_steps
    FROM bucket_costs
    WHERE label IS NOT NULL
), latest AS (
    SELECT max(last_step) AS last_step, max(last_turn) AS last_turn,
           greatest(max(last_step), max(last_turn)) AS last_activity
    FROM activity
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
), quota AS (
    SELECT coalesce(sum(p.row_count) FILTER (WHERE p.ts > l.last_turn - INTERVAL '5 hours'), 0) AS burn_proxy_5h_turns,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts > l.last_turn - INTERVAL '5 hours'), 0) AS burn_proxy_5h_tokens,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts > l.last_turn - INTERVAL '7 days'), 0) AS burn_proxy_7d_tokens,
           strftime(l.last_turn, '%Y-%m-%dT%H:%M:%S.%gZ') AS burn_proxy_as_of_utc,
           quota_observed IS NOT NULL AS cache_valid,
           coalesce(epoch_ms(now_utc) - epoch_ms(quota_observed) > 3600000, false) AS stale
    FROM spend_bounds CROSS JOIN latest l LEFT JOIN priced p ON p.is_turn
    GROUP BY l.last_turn, now_utc, quota_observed

)
SELECT 'cost' AS section, CAST(to_json(c) AS VARCHAR) AS payload FROM costs c
UNION ALL SELECT 'quota', CAST(to_json(q) AS VARCHAR) FROM quota q
UNION ALL SELECT 'freshness', CAST(to_json(f) AS VARCHAR) FROM freshness f
UNION ALL SELECT 'host_provider', CAST(to_json(h) AS VARCHAR) FROM host_provider h
UNION ALL SELECT 't3_source', CAST(to_json(t) AS VARCHAR) FROM t3_sources t
UNION ALL SELECT 'source_freshness', CAST(to_json(s) AS VARCHAR) FROM source_freshness s
