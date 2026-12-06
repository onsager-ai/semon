, detail_keys AS (
    SELECT p.*, concat('w_', c.period) AS period, c.label AS bucket
    FROM spend_facts p JOIN calendar c ON p.ts >= c.starts AND p.ts < c.ends
    CROSS JOIN bounds WHERE p.ts <= now_utc
    UNION ALL
    SELECT p.*, IF(p.ts >= today, 'today', 'week'), p.dt
    FROM spend_facts p CROSS JOIN bounds WHERE p.ts BETWEEN today - INTERVAL '7 days' AND now_utc
), detail_costs AS (
    SELECT period, k.kind, k.label, k.model, k.cache_unknown, k.method, k.cause,
           CASE WHEN k.kind IN ('lane', 'driver') THEN native_workspace END AS native_workspace,
           sum(exact) AS exact_usd, sum(usd) FILTER (WHERE NOT is_turn) AS metered,
           sum(usd) FILTER (WHERE is_turn) AS listed, sum(usd) AS combined,
           coalesce(sum(tokens), 0) AS tokens, coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0) AS unpriced,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NOT NULL) AS priced_steps,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NULL) AS unpriced_steps,
           sum(estimate) AS usd_est, sum(spread) AS spread, count(*) AS calls,
           count(*) FILTER (WHERE method = 'range') AS ranges, max(ms) AS latest_ms
    FROM detail_keys,
    unnest([
        struct_pack(kind:='total', label:='', model:='', cache_unknown:=false, method:='', cause:=''),
        struct_pack(kind:='lane', label:=lane, model:='', cache_unknown:=false, method:='', cause:=''),
        struct_pack(kind:='model', label:=harness_key, model:=model, cache_unknown:=cache_unknown, method:='', cause:=''),
        IF(period = 'w_current', struct_pack(kind:='bucket', label:=bucket, model:='', cache_unknown:=false, method:='', cause:=''), NULL),
        IF(period = 'today', struct_pack(kind:='driver', label:=lane, model:=concat(harness_key, '/', model), cache_unknown:=false, method:='', cause:=''), NULL),
        IF(period IN ('today','week'), struct_pack(kind:='method', label:=harness_key, model:=model, cache_unknown:=cache_unknown, method:=method, cause:=IF(method = 'unpriced', cause, '')), NULL),
        IF(period IN ('today','week') AND cache_unknown, struct_pack(kind:='kiro', label:=bucket, model:='', cache_unknown:=true, method:='', cause:=''), NULL)
    ]) keys(k)
    WHERE k IS NOT NULL
    GROUP BY ALL
), route_steps AS (
    SELECT to_json(list_value(to_json(response_id), to_json(native_session_id), to_json(harness_key),
             to_json(method), to_json(estimate), to_json(spread), to_json(tokens))) AS row
    FROM spend_facts CROSS JOIN bounds
    WHERE ts BETWEEN today AND now_utc AND NOT is_turn AND harness_key IN ('codex', 'claude')
    LIMIT 16001
), route_payload AS (
    SELECT IF(count(*) <= 16000 AND coalesce(sum(length(CAST(row AS VARCHAR))), 0) <= 2000000,
              to_json(list(row) FILTER (WHERE row IS NOT NULL)), NULL) AS steps,
           count(*) AS step_count FROM route_steps
)
