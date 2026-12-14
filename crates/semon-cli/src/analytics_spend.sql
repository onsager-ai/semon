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
           p.cache_unknown, p.cache_low, p.cache_high, p.point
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
           sum(row_count) FILTER (WHERE cache_unknown) AS cache_steps,
           sum(point) AS point, sum(row_count) FILTER (WHERE point IS NOT NULL) AS point_steps,
           sum(tokens) FILTER (WHERE point IS NOT NULL) AS point_tokens,
           sum(row_count) FILTER (WHERE cache_low IS NOT NULL AND point IS NULL) AS range_steps,
           sum(tokens) FILTER (WHERE cache_low IS NOT NULL AND point IS NULL) AS range_tokens
    FROM report_groups
    GROUP BY GROUPING SETS ((period_bucket), (day_bucket), (hour_bucket))
), costs AS (
    SELECT CASE WHEN w.period IS NOT NULL THEN 'period'
                WHEN day_bucket IS NOT NULL THEN 'daily_90d' ELSE 'hourly_48h' END AS section,
           coalesce(w.period, strftime(day_bucket, '%Y-%m-%d'), strftime(hour_bucket, '%Y-%m-%dT%H')) AS label,
           json_array(sum(exact), sum(metered), sum(listed), sum(combined),
               coalesce(sum(tokens), 0), coalesce(sum(unpriced), 0),
               coalesce(sum(priced_steps), 0), coalesce(sum(unpriced_steps), 0), NULL,
               sum(low), sum(high), coalesce(sum(cache_tokens), 0), coalesce(sum(cache_steps), 0), 0, NULL,
               json_array(sum(point), coalesce(sum(point_steps), 0), coalesce(sum(point_tokens), 0),
                          coalesce(sum(range_steps), 0), coalesce(sum(range_tokens), 0))) AS cost
    FROM bucket_costs FULL JOIN periods w ON period_bucket >= w.from_ts AND period_bucket < w.to_ts
    WHERE coalesce(w.period, day_bucket::VARCHAR, hour_bucket::VARCHAR) IS NOT NULL
    GROUP BY section, label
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
SELECT 'cost' AS section, json_array(section, label, cost)::VARCHAR AS payload FROM costs
UNION ALL SELECT 'quota', to_json(q)::VARCHAR FROM quota q
UNION ALL SELECT 'freshness', to_json(f)::VARCHAR FROM freshness f
UNION ALL SELECT 'host_provider', to_json(h)::VARCHAR FROM host_provider h
UNION ALL SELECT 't3_source', to_json(t)::VARCHAR FROM t3_sources t
UNION ALL SELECT 'source_freshness', to_json(s)::VARCHAR FROM source_freshness s
/* spend breakdowns result */
