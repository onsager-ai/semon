WITH route_steps AS (
    SELECT native_session_id, harness_key,
           json_array(response_id, method, estimate, tokens,
                      CASE WHEN method = 'range' OR cache_estimated_usd IS NOT NULL THEN json_array(low, high)
                           WHEN cache_unknown THEN json_array(NULL, NULL) END,
                      cache_estimated_usd) AS row
    FROM spend_usage_cost($2::VARCHAR, $2::VARCHAR, [$2::VARCHAR], $3::VARCHAR, $2::VARCHAR)
    WHERE ts >= CAST($2::VARCHAR AS TIMESTAMP) AND ts < epoch_ms($1::BIGINT)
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
SELECT 'route_steps' AS section, to_json(r)::VARCHAR AS payload FROM route_payload r
