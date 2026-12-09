WITH explicit_hosts AS (
    SELECT json_extract_string(h, 'machine_key') AS machine_key, json_extract_string(h, 'host') AS host
    FROM unnest(json_extract(CAST($2 AS VARCHAR), '$[*]')) AS expanded(h)
), known_hosts AS (
    -- Resolve hostnames at machine grain before visiting the usage rows.
    SELECT coalesce(h.machine_key, m.machine_key) AS machine_key,
           lower(ltrim(rtrim(coalesce(h.host, m.display_name, m.machine_key)))) AS host
    FROM dim_machine m FULL JOIN explicit_hosts h ON h.machine_key = m.machine_key
), usage_hosts AS (
    SELECT u.*, epoch_ms(u.attributed_at) AS at_ms,
           coalesce(m.host, lower(ltrim(rtrim(u.machine_key)))) AS host
    FROM agg_task_usage u LEFT JOIN known_hosts m ON m.machine_key = u.machine_key
    WHERE u.dt IN (
        SELECT json_extract_string(d, '$')
        FROM unnest(json_extract(CAST($3 AS VARCHAR), '$[*]')) AS dates(d)
    )
), matched_usage AS MATERIALIZED (
    SELECT * FROM usage_hosts WHERE at_ms >= $1::BIGINT AND at_ms < $4::BIGINT
)
/* task pricing */
, usage_rows AS (
    SELECT p.* EXCLUDE (gateway, harness_key),
           CASE WHEN is_turn THEN thread_id ELSE native_session_id END AS link_id,
           CASE WHEN NOT is_turn THEN harness_key END AS harness_key,
           IF(is_turn, 0, prompt_size_tokens) AS prompt,
           input_tokens AS inputs, output_tokens AS outputs,
           cache_read_tokens AS reads, cache_write_5m_tokens AS writes_5m,
           cache_write_1h_tokens AS writes_1h
    FROM priced_usage p
), /* spend estimates */
, grouped AS (
    SELECT dt, host, is_turn, link_id, harness_key,
           coalesce(sum(tokens), 0) AS tokens,
           coalesce(sum(tokens) FILTER (WHERE usd IS NOT NULL), 0) AS priced_tokens,
           coalesce(sum(tokens) FILTER (WHERE cache_unknown), 0) AS cache_unknown_tokens,
           coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0) AS unpriced_tokens,
           coalesce(sum(exact), 0.0) AS metered_exact_usd,
           coalesce(sum(estimate) FILTER (WHERE NOT is_turn AND NOT cache_unknown AND exact IS NULL), 0.0) AS metered_proxy_usd,
           coalesce(sum(estimate) FILTER (WHERE is_turn AND NOT cache_unknown), 0.0) AS subscription_list_usd,
           count(*) FILTER (WHERE NOT is_turn) AS metered_usage_rows,
           count(*) FILTER (WHERE is_turn) AS subscription_usage_rows
    FROM estimates WHERE link_id IS NOT NULL GROUP BY dt, host, is_turn, link_id, harness_key
)
SELECT * FROM grouped
WHERE $5::BIGINT = 1 OR dt > $6::VARCHAR
   OR (dt = $6::VARCHAR AND (host > $7::VARCHAR
       OR (host = $7::VARCHAR AND (is_turn > $8::BOOLEAN
           OR (is_turn = $8::BOOLEAN AND (link_id > $9::VARCHAR
               OR (link_id = $9::VARCHAR AND (($10::VARCHAR IS NULL AND harness_key IS NOT NULL)
                   OR harness_key > $10::VARCHAR))))))))
ORDER BY dt, host, is_turn, link_id, harness_key NULLS FIRST LIMIT 4000
