-- Aggregate usage in DuckDB before returning a bounded page of thread rows.
WITH args AS (
    SELECT CAST($1 AS BIGINT) AS since_ms,
           CAST($2 AS STRUCT(machine_key VARCHAR, host VARCHAR)[]) AS hosts,
           CAST($5 AS BIGINT) AS now_ms
), families AS (
    SELECT lower(ltrim(rtrim(th.machine_key))) AS host, th.thread_id,
           coalesce(th.root_thread_id, th.thread_id) AS family, th.machine_key, th.workspace_root, th.repo_key, th.parent_thread_id,
           IF(th.thread_role = 'subagent', 'delegated_child', 'root') AS thread_role
    FROM dim_t3_thread th
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(th.machine_key))), th.thread_id ORDER BY th.updated_at DESC, th.machine_key
    ) = 1
), native_links AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host,
           IF(r.provider = 'claudeAgent', 'claude', r.provider) AS provider,
           r.native_session_id, r.thread_id
    FROM fact_t3_run r
    WHERE r.native_session_id IS NOT NULL
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(r.machine_key))),
                     IF(r.provider = 'claudeAgent', 'claude', r.provider), r.native_session_id
        ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), task_links AS (
    SELECT r.host, r.provider, r.native_session_id AS link_id, th.family, th.thread_id, false AS is_turn
    FROM native_links r JOIN families th ON th.host = r.host AND th.thread_id = r.thread_id
    UNION ALL
    SELECT th.host, NULL, th.thread_id, th.family, th.thread_id, true FROM families th
), explicit_hosts AS (
    SELECT h.machine_key, h.host FROM (SELECT unnest(hosts) AS h FROM args)
), known_hosts AS (
    -- Resolve hostnames at machine grain before visiting the usage rows.
    SELECT coalesce(h.machine_key, m.machine_key) AS machine_key,
           lower(ltrim(rtrim(coalesce(h.host, m.display_name, m.machine_key)))) AS host
    FROM dim_machine m FULL JOIN explicit_hosts h ON h.machine_key = m.machine_key
), usage_hosts AS (
    SELECT u.*, epoch_ms(u.attributed_at) AS attributed_ms,
           coalesce(m.host, lower(ltrim(rtrim(u.machine_key)))) AS host
    FROM agg_task_usage u LEFT JOIN known_hosts m ON m.machine_key = u.machine_key
    WHERE u.dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
), linked_usage AS (
    SELECT u.attributed_ms, u.as_of, u.host, l.family, l.thread_id, u.is_turn, u.eligible_google_id,
           u.dt, u.harness_key, u.model_key, u.model_alias, u.provider, u.speed, u.service_tier, u.split_unknown,
           u.cache_unknown, u.prompt_size_tokens, u.input_tokens, u.output_tokens,
           u.cache_read_tokens, u.cache_write_5m_tokens, u.cache_write_1h_tokens,
           u.web_search_requests, u.tokens, u.override_usd
    FROM usage_hosts u JOIN task_links l ON l.host = u.host AND l.is_turn = u.is_turn
         AND l.link_id = CASE WHEN u.is_turn THEN u.thread_id ELSE u.native_session_id END
         AND l.provider IS NOT DISTINCT FROM CASE WHEN NOT u.is_turn THEN u.harness_key END
), active_runs AS (
    SELECT DISTINCT lower(ltrim(rtrim(r.machine_key))) AS host, r.thread_id
    FROM fact_t3_run r CROSS JOIN args
    WHERE epoch_ms(r.requested_at) < now_ms
      AND (epoch_ms(coalesce(r.completed_at, r.started_at, r.requested_at)) >= since_ms
           OR r.status IN ('running', 'waiting', 'queued', 'preparing', 'starting'))
), page_threads AS MATERIALIZED (
    SELECT f.* FROM families f CROSS JOIN args
    WHERE (EXISTS (SELECT 1 FROM active_runs r WHERE r.host = f.host AND r.thread_id = f.thread_id)
       OR EXISTS (SELECT 1 FROM linked_usage u WHERE u.host = f.host AND u.thread_id = f.thread_id
                   AND u.attributed_ms >= since_ms AND u.attributed_ms < now_ms))
      AND (f.host, f.thread_id) > (CAST($6 AS VARCHAR), CAST($7 AS VARCHAR))
    ORDER BY f.host, f.thread_id LIMIT 500
), matched_usage AS MATERIALIZED (
    SELECT u.* FROM linked_usage u CROSS JOIN args
    SEMI JOIN page_threads p ON p.host = u.host AND p.thread_id = u.thread_id
    WHERE u.attributed_ms >= since_ms AND u.attributed_ms < now_ms
)
/* task pricing */
, usage_rows AS (
    SELECT p.* EXCLUDE (gateway), epoch_ms(attributed_ms) AS ts,
           CASE WHEN is_turn THEN 0 ELSE prompt_size_tokens END AS prompt,
           input_tokens AS inputs, output_tokens AS outputs,
           cache_read_tokens AS reads, cache_write_5m_tokens AS writes_5m,
           cache_write_1h_tokens AS writes_1h, true AS executed
    FROM priced_usage p
), /* spend estimates */
, thread_spend AS (
    SELECT host, thread_id, sum(tokens) AS tokens,
           sum(tokens) FILTER (WHERE usd IS NOT NULL) AS priced_tokens,
           sum(tokens) FILTER (WHERE cache_unknown) AS cache_unknown_tokens,
           sum(tokens) FILTER (WHERE usd IS NULL) AS unpriced_tokens,
           sum(exact) AS metered_exact_usd,
           sum(estimate) FILTER (WHERE NOT is_turn AND NOT cache_unknown AND exact IS NULL) AS metered_proxy_usd,
           sum(estimate) FILTER (WHERE is_turn AND NOT cache_unknown) AS subscription_list_usd,
           count(*) FILTER (WHERE NOT is_turn) AS metered_usage_rows,
           count(*) FILTER (WHERE is_turn) AS subscription_usage_rows
    FROM estimates GROUP BY host, thread_id
)
SELECT f.host, f.thread_id, f.family, f.parent_thread_id, f.thread_role,
       EXISTS (SELECT 1 FROM native_links n WHERE n.host = f.host AND n.thread_id = f.thread_id) AS native_linked,
       coalesce(s.tokens, 0), coalesce(s.priced_tokens, 0), coalesce(s.cache_unknown_tokens, 0),
       coalesce(s.unpriced_tokens, 0), coalesce(s.metered_exact_usd, 0.0),
       coalesce(s.metered_proxy_usd, 0.0), coalesce(s.subscription_list_usd, 0.0),
       coalesce(s.metered_usage_rows, 0), coalesce(s.subscription_usage_rows, 0),
       coalesce(root.workspace_root, f.workspace_root),
       coalesce(CASE WHEN f.repo_key <> 'unknown' THEN f.repo_key END, root.repo_key)
FROM page_threads f LEFT JOIN families root ON root.host = f.host AND root.thread_id = f.family
LEFT JOIN thread_spend s ON s.host = f.host AND s.thread_id = f.thread_id
ORDER BY f.host, f.thread_id
