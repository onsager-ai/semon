, spend_bounds AS (
    SELECT *, TRY_CAST($6 AS TIMESTAMPTZ) AS quota_observed,
           now_utc - INTERVAL '24 hours' AS start_24h, now_utc - INTERVAL '7 days' AS start_7d,
           now_utc - INTERVAL '30 days' AS start_30d, now_utc - INTERVAL '1 day' AS yesterday_end
    FROM bounds
)
, periods AS (
    SELECT w.* FROM spend_bounds, (VALUES
        ('today', today, now_utc),
        ('24h', start_24h, now_utc),
        ('7d', start_7d, now_utc),
        ('30d', start_30d, now_utc),
        ('same_time_yesterday', today - INTERVAL '1 day', yesterday_end),
        ('prev_7d', today - INTERVAL '7 days', today)
    ) w(period, from_ts, to_ts)
), report_groups AS (
    SELECT date_trunc('day', p.ts) AS day_bucket,
           -- Split only the UTC days crossed by a rolling-period boundary.
           greatest(day_bucket,
               if(p.ts >= start_24h, start_24h, NULL),
               if(p.ts >= yesterday_end, yesterday_end, NULL),
               if(p.ts >= start_7d, start_7d, NULL),
               if(p.ts >= start_30d, start_30d, NULL)) AS period_bucket,
           CASE WHEN p.ts >= date_trunc('hour', now_utc) - INTERVAL '47 hours'
                THEN date_trunc('hour', p.ts) END AS hour_bucket,
           p.exact, p.usd, p.is_turn, p.tokens, p.row_count,
           p.cache_unknown, p.cache_low, p.cache_high
    FROM priced p CROSS JOIN spend_bounds
    WHERE p.ts >= window_start AND p.ts < now_utc
), bucket_costs AS (
    SELECT period_bucket, day_bucket, hour_bucket,
           sum(exact) AS exact,
           sum(usd) FILTER (WHERE NOT is_turn AND NOT cache_unknown) AS metered,
           sum(usd) FILTER (WHERE is_turn) AS listed,
           sum(usd) FILTER (WHERE NOT cache_unknown) AS combined,
           sum(tokens) AS tokens,
           sum(tokens) FILTER (WHERE usd IS NULL) AS unpriced,
           sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NOT NULL) AS priced_steps,
           sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NULL) AS unpriced_steps,
           sum(cache_low) AS low, sum(cache_high) AS high,
           sum(tokens) FILTER (WHERE cache_unknown) AS cache_tokens,
           sum(row_count) FILTER (WHERE cache_unknown) AS cache_steps
    FROM report_groups
    GROUP BY GROUPING SETS ((period_bucket), (day_bucket), (hour_bucket))
), costs AS (
    SELECT 'period' AS section, w.period AS label,
           sum(exact) AS exact,
           sum(metered) AS metered,
           sum(listed) AS listed,
           sum(combined) AS combined,
           sum(tokens) AS tokens,
           sum(unpriced) AS unpriced,
           sum(priced_steps) AS priced_steps,
           sum(unpriced_steps) AS unpriced_steps,
           sum(low) AS low, sum(high) AS high,
           sum(cache_tokens) AS cache_tokens,
           sum(cache_steps) AS cache_steps
    FROM periods w LEFT JOIN bucket_costs p ON p.period_bucket >= w.from_ts AND p.period_bucket < w.to_ts
    GROUP BY w.period
    UNION ALL
    SELECT IF(day_bucket IS NOT NULL, 'daily_90d', 'hourly_48h') AS section,
           coalesce(strftime(day_bucket, '%Y-%m-%d'), strftime(hour_bucket, '%Y-%m-%dT%H')) AS label,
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
    SELECT coalesce(sum(p.row_count) FILTER (WHERE p.ts >= l.last_turn - INTERVAL '5 hours'), 0) AS burn_proxy_5h_turns,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts >= l.last_turn - INTERVAL '5 hours'), 0) AS burn_proxy_5h_tokens,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts >= l.last_turn - INTERVAL '7 days'), 0) AS burn_proxy_7d_tokens,
           strftime(l.last_turn, '%Y-%m-%dT%H:%M:%S.%gZ') AS burn_proxy_as_of_utc,
           quota_observed IS NOT NULL AS cache_valid,
           coalesce(epoch_ms(now_utc) - epoch_ms(quota_observed) > 3600000, false) AS stale
    FROM spend_bounds CROSS JOIN latest l LEFT JOIN priced p ON p.is_turn AND p.ts < now_utc
    GROUP BY l.last_turn, now_utc, quota_observed
)
/* spend breakdowns */
SELECT 'cost' AS section, to_json(c)::VARCHAR AS payload FROM (
    SELECT section, label, coalesce(exact, 0.0) AS exact_usd,
           coalesce(metered, 0.0) AS metered_exact_plus_proxy_usd,
           coalesce(listed, 0.0) AS antigravity_list_usd, coalesce(combined, 0.0) AS exact_plus_proxy_usd,
           coalesce(tokens, 0) AS total_tokens, coalesce(unpriced, 0) AS unpriced_tokens,
           coalesce(priced_steps, 0) AS priced_steps, coalesce(unpriced_steps, 0) AS unpriced_steps,
           if(isfinite(low) AND isfinite(high) AND low >= 0 AND high >= low,
              [round(low, 12), round(high, 12)], NULL) AS cache_unknown_usd_range,
           coalesce(cache_tokens, 0) AS cache_unknown_tokens, coalesce(cache_steps, 0) AS cache_unknown_steps
    FROM costs
) c
UNION ALL SELECT 'quota', to_json(q)::VARCHAR FROM quota q
UNION ALL SELECT 'freshness', to_json(f)::VARCHAR FROM freshness f
UNION ALL SELECT 'host_provider', to_json(h)::VARCHAR FROM host_provider h
UNION ALL SELECT 't3_source', to_json(t)::VARCHAR FROM t3_sources t
UNION ALL SELECT 'source_freshness', to_json(s)::VARCHAR FROM source_freshness s
/* spend breakdowns result */
