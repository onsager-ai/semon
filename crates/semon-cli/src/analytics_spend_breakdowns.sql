, compact_facts AS (
    SELECT epoch_ms(p.ms - (((p.ms - $11) % $12 + $12) % $12)) AS ts,
           CASE WHEN p.ts >= today THEN 'today' WHEN p.ts >= today - INTERVAL '7 days' THEN 'week' END AS legacy,
           CASE WHEN legacy IS NOT NULL AND p.cache_unknown THEN p.dt END AS kiro_dt,
           p.lane, p.native_workspace, p.harness_key, p.model, p.cache_unknown,
           CASE WHEN legacy IS NOT NULL THEN p.method END AS method,
           CASE WHEN legacy IS NOT NULL AND p.method = 'unpriced' THEN p.cause ELSE '' END AS cause,
           struct_pack(
               exact_usd := sum(exact), metered := sum(usd) FILTER (WHERE NOT is_turn),
               listed := sum(usd) FILTER (WHERE is_turn), combined := sum(usd),
               tokens := sum(tokens), unpriced := sum(tokens) FILTER (WHERE usd IS NULL),
               priced_steps := count(*) FILTER (WHERE NOT is_turn AND usd IS NOT NULL),
               unpriced_steps := count(*) FILTER (WHERE NOT is_turn AND usd IS NULL),
               usd_est := sum(estimate), spread := sum(spread), calls := count(*),
               ranges := count(*) FILTER (WHERE p.method = 'range'), latest_ms := max(p.ms)
           ) AS cost
    FROM spend_facts p CROSS JOIN bounds
    WHERE p.ts <= now_utc
    GROUP BY ALL
), detail_periods AS MATERIALIZED (
    SELECT p.*, concat('w_', c.period) AS period, c.label AS bucket
    FROM compact_facts p JOIN calendar c ON p.ts >= c.starts AND p.ts < c.ends
    UNION ALL
    SELECT p.*, legacy, p.kiro_dt FROM compact_facts p WHERE legacy IS NOT NULL
), detail_costs AS (
    SELECT period, k.*,
           sum(cost.exact_usd) AS exact_usd, sum(cost.metered) AS metered,
           sum(cost.listed) AS listed, sum(cost.combined) AS combined,
           coalesce(sum(cost.tokens), 0) AS tokens, coalesce(sum(cost.unpriced), 0) AS unpriced,
           sum(cost.priced_steps) AS priced_steps, sum(cost.unpriced_steps) AS unpriced_steps,
           sum(cost.usd_est) AS usd_est, sum(cost.spread) AS spread, sum(cost.calls) AS calls,
           sum(cost.ranges) AS ranges, max(cost.latest_ms) AS latest_ms
    FROM detail_periods p, LATERAL (
        SELECT 'total', '', '', false, '', '', NULL
        UNION ALL SELECT 'lane', lane, '', false, '', '', native_workspace
        UNION ALL SELECT 'model', harness_key, model, cache_unknown, '', '', NULL
        UNION ALL SELECT 'bucket', bucket, '', false, '', '', NULL WHERE period = 'w_current'
        UNION ALL SELECT 'driver', lane, concat(harness_key, '/', model), false, '', '', native_workspace WHERE period = 'today'
        UNION ALL SELECT 'method', harness_key, model, cache_unknown, method, cause, NULL WHERE period = legacy
        UNION ALL SELECT 'kiro', bucket, '', true, '', '', NULL WHERE period = legacy AND cache_unknown
    ) k(kind, label, model, cache_unknown, method, cause, native_workspace)
    GROUP BY ALL
), route_steps AS (
    SELECT json_array(response_id, native_session_id, harness_key,
                      method, estimate, spread, tokens) AS row
    FROM spend_facts CROSS JOIN bounds
    WHERE dt = $8::VARCHAR AND ts BETWEEN today AND now_utc
      AND NOT is_turn AND harness_key IN ('codex', 'claude')
    LIMIT 16001
), route_payload AS (
    SELECT IF(count(*) <= 16000 AND coalesce(sum(length(CAST(row AS VARCHAR))), 0) <= 2000000,
              to_json(list(row) FILTER (WHERE row IS NOT NULL)), NULL) AS steps,
           count(*) AS step_count FROM route_steps
)
