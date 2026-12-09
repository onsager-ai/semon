-- The host mapping is the same as analytics_report_common.sql. T3 thread families are
-- host-scoped; sessions reach them through native run links or T3 turn IDs.
WITH args AS (
    SELECT CAST($1 AS STRUCT(task_index BIGINT, host VARCHAR, family VARCHAR,
                            opened BIGINT, ended BIGINT)[]) AS windows, $2 AS hosts
), windows AS (
    SELECT w.task_index, w.host, w.family, w.opened, w.ended
    FROM (SELECT unnest(windows) AS w FROM args) AS expanded
), families AS (
    SELECT lower(ltrim(rtrim(th.machine_key))) AS host, th.thread_id,
           coalesce(th.root_thread_id, th.thread_id) AS family, th.machine_key
    FROM dim_t3_thread th
    JOIN (SELECT DISTINCT host, family FROM windows) w
      ON w.host = lower(ltrim(rtrim(th.machine_key)))
     AND w.family = coalesce(th.root_thread_id, th.thread_id)
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(th.machine_key))), th.thread_id ORDER BY th.updated_at DESC, th.machine_key
    ) = 1
), sessions AS (
    SELECT s.session_uid, s.native_session_id, s.harness_key, lower(ltrim(rtrim(coalesce(
        json_extract_string(CAST(hosts AS VARCHAR), concat('/', s.machine_key)),
        m.display_name, s.machine_key
    )))) AS host
    FROM dim_session s LEFT JOIN dim_machine m ON m.machine_key = s.machine_key CROSS JOIN args
), native_links AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host,
           IF(r.provider = 'claudeAgent', 'claude', r.provider) AS provider,
           r.native_session_id, r.thread_id
    FROM fact_t3_run r
    WHERE r.native_session_id IS NOT NULL AND EXISTS (
        SELECT 1 FROM windows w WHERE w.host = lower(ltrim(rtrim(r.machine_key)))
    )
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(r.machine_key))),
                     IF(r.provider = 'claudeAgent', 'claude', r.provider), r.native_session_id
        ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), raw_usage AS (
    SELECT f.step_uid AS id, epoch_ms(f.ts) AS ts, th.host, th.family,
           f.exact_usd AS exact, coalesce(f.exact_usd, f.proxy_usd) AS usd, false AS is_turn, f.cache_unknown,
           f.input_tokens + f.output_tokens + f.cache_read_tokens + f.cache_write_5m_tokens
               + f.cache_write_1h_tokens AS tokens
    FROM v_step_cost f JOIN sessions s ON s.session_uid = f.session_uid
    JOIN native_links r ON r.host = s.host AND r.native_session_id = s.native_session_id
                      AND r.provider = s.harness_key
    JOIN families th ON th.host = r.host AND th.thread_id = r.thread_id
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
      AND f.dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
    UNION ALL
    SELECT t.turn_uid, epoch_ms(t.started_at), th.host, th.family, NULL, t.usd_est, true, false,
           greatest(0, t.input_tokens - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0))
               + coalesce(t.output_tokens, 0) + coalesce(t.cached_input_tokens, 0) + coalesce(t.cache_creation_tokens, 0)
    FROM v_turn_cost t JOIN sessions s ON s.session_uid = t.session_uid
    JOIN families th ON th.host = s.host AND th.thread_id = t.thread_id
    WHERE t.dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
)
SELECT w.task_index, coalesce(sum(p.tokens), 0) AS tokens,
       coalesce(sum(p.exact), 0.0) AS exact_usd, coalesce(sum(p.usd) FILTER (WHERE NOT p.is_turn AND NOT p.cache_unknown AND p.exact IS NULL), 0.0) AS metered_proxy_usd,
       coalesce(sum(p.tokens) FILTER (WHERE p.usd IS NOT NULL), 0) AS priced_tokens,
       count(p.id) AS attributed_usage_rows,
       coalesce(sum(p.usd) FILTER (WHERE p.is_turn), 0.0) AS subscription_list_usd,
       coalesce(sum(p.tokens) FILTER (WHERE p.cache_unknown), 0) AS cache_unknown_tokens,
       coalesce(sum(p.tokens) FILTER (WHERE p.usd IS NULL), 0) AS unpriced_tokens,
       count(p.id) FILTER (WHERE NOT p.is_turn) AS metered_usage_rows,
       count(p.id) FILTER (WHERE p.is_turn) AS subscription_usage_rows
FROM windows w LEFT JOIN raw_usage p ON p.host = w.host AND p.family = w.family
                                 AND p.ts BETWEEN w.opened AND w.ended
GROUP BY w.task_index ORDER BY w.task_index
