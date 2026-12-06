, compact_facts AS (
    SELECT epoch_ms(p.ms - (((p.ms - $11) % $12 + $12) % $12)) AS ts,
           CASE WHEN p.ts >= today THEN 'today' WHEN p.ts >= today - INTERVAL '7 days' THEN 'week' END AS legacy,
           CASE WHEN legacy IS NOT NULL AND p.cache_unknown THEN p.dt END AS kiro_dt,
           p.lane, p.native_workspace, p.harness_key, p.model, p.cache_unknown,
           CASE WHEN legacy IS NOT NULL THEN p.method END AS method,
           CASE WHEN legacy IS NOT NULL AND p.method = 'unpriced' THEN p.cause ELSE '' END AS cause,
           struct_pack(
               exact := sum(exact), metered := sum(usd) FILTER (WHERE NOT is_turn),
               listed := sum(usd) FILTER (WHERE is_turn), combined := sum(usd),
               tokens := sum(tokens), unpriced := sum(tokens) FILTER (WHERE usd IS NULL),
               priced := count(*) FILTER (WHERE NOT is_turn AND usd IS NOT NULL),
               missing := count(*) FILTER (WHERE NOT is_turn AND usd IS NULL),
               estimate := sum(estimate), spread := sum(spread), calls := count(*),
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
), detail_groups AS (
    SELECT period, 'total' AS kind, '' AS label, '' AS model, false AS cache_unknown,
           '' AS method, '' AS cause, NULL AS native_workspace, cost FROM detail_periods
    UNION ALL SELECT period, 'lane', lane, '', false, '', '', native_workspace, cost FROM detail_periods
    UNION ALL SELECT period, 'model', harness_key, model, cache_unknown, '', '', NULL, cost FROM detail_periods
    UNION ALL SELECT period, 'bucket', bucket, '', false, '', '', NULL, cost
        FROM detail_periods WHERE period = 'w_current'
    UNION ALL SELECT period, 'driver', lane, concat(harness_key, '/', model), false, '', '', native_workspace, cost
        FROM detail_periods WHERE period = 'today'
    UNION ALL SELECT period, 'method', harness_key, model, cache_unknown, method, cause, NULL, cost
        FROM detail_periods WHERE period = legacy
    UNION ALL SELECT period, 'kiro', bucket, '', true, '', '', NULL, cost
        FROM detail_periods WHERE period = legacy AND cache_unknown
), detail_costs AS (
    SELECT * EXCLUDE (cost), json_array(
        sum(cost.exact), sum(cost.metered), sum(cost.listed), sum(cost.combined),
        coalesce(sum(cost.tokens), 0), coalesce(sum(cost.unpriced), 0),
        sum(cost.priced), sum(cost.missing), sum(cost.estimate), sum(cost.spread),
        sum(cost.calls), sum(cost.ranges), max(cost.latest_ms)
    ) AS amounts
    FROM detail_groups GROUP BY ALL
), detail_payloads AS (
    -- SpendResult decodes positional records to keep workspace rows within the query byte budget.
    SELECT to_json(list(json_array(period, kind, label, model, cache_unknown, method, cause,
        native_workspace, amounts)))::VARCHAR AS payload
    FROM detail_costs GROUP BY period, kind
), route_steps AS (
    SELECT native_session_id, harness_key,
           json_array(response_id, method, estimate, spread, tokens) AS row
    FROM spend_facts CROSS JOIN bounds
    WHERE dt = $8::VARCHAR AND ts BETWEEN today AND now_utc
      AND NOT is_turn AND harness_key IN ('codex', 'claude')
    LIMIT 16001
), route_sessions AS (
    SELECT json_array(native_session_id, harness_key, list(row)) AS route, count(*) AS n
    FROM route_steps GROUP BY native_session_id, harness_key
), route_payload AS (
    SELECT IF(sum(n) <= 16000 AND sum(length(route::VARCHAR)) <= 2000000,
              to_json(list(route)), NULL) AS sessions,
           coalesce(sum(n), 0) AS step_count FROM route_sessions
)
