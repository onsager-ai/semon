, spend_bounds AS (
    SELECT *, $6::VARCHAR AS lanes, TRY_CAST($7 AS TIMESTAMPTZ) AS quota_observed,
           now_utc - INTERVAL '24 hours' AS start_24h, now_utc - INTERVAL '7 days' AS start_7d,
           now_utc - INTERVAL '30 days' AS start_30d, now_utc - INTERVAL '1 day' AS yesterday_end
    FROM bounds
)
/* legacy lane attribution begin */
, threads AS (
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
)
/* spend lanes */
/* legacy lane attribution end */
, periods AS (
    SELECT w.* FROM spend_bounds, (VALUES
        ('today', today, now_utc),
        ('24h', start_24h, now_utc),
        ('7d', start_7d, now_utc),
        ('30d', start_30d, now_utc),
        ('same_time_yesterday', today - INTERVAL '1 day', yesterday_end),
        ('prev_7d', today - INTERVAL '7 days', today - INTERVAL '1 millisecond')
    ) w(period, from_ts, to_ts)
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
           /* legacy lane fields begin */
           l.lane, CASE WHEN p.ts >= today THEN p.harness_key END AS harness,
           CASE WHEN p.ts >= today THEN p.model_key END AS model,
           /* legacy lane fields end */
           p.exact, p.usd, p.is_turn, p.tokens, p.row_count,
           p.cache_unknown,
           /* legacy cache bands begin */ NULL::DOUBLE AS cache_low, NULL::DOUBLE AS cache_high /* legacy cache bands end */
    /* legacy lane join begin */
    FROM priced p LEFT JOIN lanes_today l USING (/* lane key columns */) CROSS JOIN spend_bounds
    /* legacy lane join end */
), bucket_costs AS (
    SELECT period_bucket, day_bucket, hour_bucket,
           /* legacy lane columns begin */ lane, harness, model, /* legacy lane columns end */
           coalesce(sum(exact), 0.0) AS exact,
           coalesce(sum(usd) FILTER (WHERE NOT is_turn AND NOT cache_unknown), 0.0) AS metered,
           coalesce(sum(usd) FILTER (WHERE is_turn), 0.0) AS listed,
           coalesce(sum(usd) FILTER (WHERE NOT cache_unknown), 0.0) AS combined,
           coalesce(sum(tokens), 0) AS tokens,
           coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0) AS unpriced,
           coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NOT NULL), 0) AS priced_steps,
           coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NULL), 0) AS unpriced_steps,
           sum(cache_low) AS low, sum(cache_high) AS high,
           coalesce(sum(tokens) FILTER (WHERE cache_unknown), 0) AS cache_tokens,
           coalesce(sum(row_count) FILTER (WHERE cache_unknown), 0) AS cache_steps
    FROM report_groups
    GROUP BY GROUPING SETS ((period_bucket), (day_bucket), (hour_bucket)
        /* legacy lane groups begin */, (lane), (harness, model) /* legacy lane groups end */)
), costs AS (
    SELECT 'period' AS section, w.period AS label, NULL AS model,
           coalesce(sum(p.exact), 0.0) AS exact,
           coalesce(sum(p.metered), 0.0) AS metered,
           coalesce(sum(p.listed), 0.0) AS listed,
           coalesce(sum(p.combined), 0.0) AS combined,
           coalesce(sum(p.tokens), 0) AS tokens,
           coalesce(sum(p.unpriced), 0) AS unpriced,
           coalesce(sum(p.priced_steps), 0) AS priced_steps,
           coalesce(sum(p.unpriced_steps), 0) AS unpriced_steps,
           sum(p.low) AS low, sum(p.high) AS high,
           coalesce(sum(p.cache_tokens), 0) AS cache_tokens,
           coalesce(sum(p.cache_steps), 0) AS cache_steps
    FROM periods w LEFT JOIN bucket_costs p ON p.period_bucket BETWEEN w.from_ts AND w.to_ts
    GROUP BY w.period
    UNION ALL
    SELECT /* legacy bucket labels begin */ CASE WHEN day_bucket IS NOT NULL THEN 'daily_90d'
                WHEN hour_bucket IS NOT NULL THEN 'hourly_48h'
                WHEN lane IS NOT NULL THEN 'by_lane' ELSE 'by_harness_model' END AS section,
           coalesce(strftime(day_bucket, '%Y-%m-%d'), strftime(hour_bucket, '%Y-%m-%dT%H'), lane, harness) AS label,
           model, /* legacy bucket labels end */
           exact, metered, listed, combined, tokens, unpriced, priced_steps, unpriced_steps,
           low, high, cache_tokens, cache_steps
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
    FROM spend_bounds CROSS JOIN latest l LEFT JOIN priced p ON p.is_turn AND p.ts <= now_utc
    GROUP BY l.last_turn, now_utc, quota_observed

)
/* report watermark */
/* spend breakdowns */
SELECT 'cost' AS section, to_json(c)::VARCHAR AS payload FROM (
    SELECT section, label, model, exact AS exact_usd, metered AS metered_exact_plus_proxy_usd,
           listed AS antigravity_list_usd, combined AS exact_plus_proxy_usd, tokens AS total_tokens,
           unpriced AS unpriced_tokens, priced_steps, unpriced_steps,
           CASE WHEN isfinite(low) AND isfinite(high) AND low >= 0 AND high >= low
                THEN [round(low, 12), round(high, 12)] END AS cache_unknown_usd_range,
           cache_tokens AS cache_unknown_tokens, cache_steps AS cache_unknown_steps
    FROM costs
) c
UNION ALL SELECT 'quota', to_json(q)::VARCHAR FROM quota q
UNION ALL SELECT 'freshness', to_json(f)::VARCHAR FROM freshness f
UNION ALL SELECT 'host_provider', to_json(h)::VARCHAR FROM host_provider h
UNION ALL SELECT 't3_source', to_json(t)::VARCHAR FROM t3_sources t
UNION ALL SELECT 'source_freshness', to_json(s)::VARCHAR FROM source_freshness s
/* watermark result */
/* spend breakdowns result */
