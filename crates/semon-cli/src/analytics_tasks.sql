-- The host mapping is the same as analytics_report_common.sql. T3 thread families are
-- host-scoped; sessions reach them through native run links or T3 turn IDs.
WITH args AS (
    SELECT CAST($1 AS STRUCT(task_index BIGINT, host VARCHAR, family VARCHAR,
                            opened BIGINT, ended BIGINT, moving BOOLEAN)[]) AS windows,
           CAST($2 AS STRUCT(machine_key VARCHAR, host VARCHAR)[]) AS hosts
), windows AS (
    SELECT w.task_index, w.host, w.family, w.opened, w.ended, w.moving
    FROM (SELECT unnest(windows) AS w FROM args) AS expanded
), families AS (
    SELECT lower(ltrim(rtrim(th.machine_key))) AS host, th.thread_id,
           coalesce(th.root_thread_id, th.thread_id) AS family, th.machine_key, th.parent_thread_id, th.updated_at,
           IF(th.thread_role = 'subagent', 'delegated_child', 'root') AS thread_role
    FROM dim_t3_thread th
    JOIN (SELECT DISTINCT host, family FROM windows) w
      ON w.host = lower(ltrim(rtrim(th.machine_key)))
     AND w.family = coalesce(th.root_thread_id, th.thread_id)
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(th.machine_key))), th.thread_id ORDER BY th.updated_at DESC, th.machine_key
    ) = 1
), ranked_refs AS (
    SELECT *, row_number() OVER (
        PARTITION BY host, family
        ORDER BY thread_id = family DESC, updated_at DESC, thread_id
    ) AS ref_rank
    FROM families
), bounded_refs AS (
    SELECT host, family,
           to_json(list(struct_pack(host := host, threadId := thread_id,
               parentThreadId := parent_thread_id, threadRole := thread_role)
               ORDER BY ref_rank)) AS refs
    FROM ranked_refs WHERE ref_rank <= 128 GROUP BY host, family
), family_counts AS (
    SELECT host, family, count(*) AS ref_count FROM families GROUP BY host, family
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
), task_links AS (
    SELECT r.host, r.provider, r.native_session_id AS link_id, th.family, false AS is_turn
    FROM native_links r JOIN families th ON th.host = r.host AND th.thread_id = r.thread_id
    UNION ALL
    SELECT th.host, NULL, th.thread_id, th.family, true FROM families th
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
    SELECT u.attributed_ms, u.as_of, u.host, l.family, u.is_turn, u.eligible_google_id,
           u.dt, u.harness_key, u.model_key, u.model_alias, u.provider, u.speed, u.service_tier, u.split_unknown,
           u.cache_unknown, u.prompt_size_tokens, u.input_tokens, u.output_tokens,
           u.cache_read_tokens, u.cache_write_5m_tokens, u.cache_write_1h_tokens,
           u.web_search_requests, u.tokens, u.override_usd
    FROM usage_hosts u JOIN task_links l ON l.host = u.host AND l.is_turn = u.is_turn
         AND l.link_id = CASE WHEN u.is_turn THEN u.thread_id ELSE u.native_session_id END
         AND l.provider IS NOT DISTINCT FROM CASE WHEN NOT u.is_turn THEN u.harness_key END
), matched_usage AS MATERIALIZED (
    -- Price each fact once even when several task windows share it.
    SELECT u.* FROM linked_usage u SEMI JOIN windows w
      ON w.host = u.host AND w.family = u.family AND u.attributed_ms BETWEEN w.opened AND w.ended
), watermarks AS (
    SELECT w.task_index, min(u.attributed_ms) AS next_eligible_ms
    FROM windows w JOIN linked_usage u ON w.host = u.host AND w.family = u.family
      AND u.attributed_ms > w.ended AND u.attributed_ms >= w.opened
    WHERE w.moving
    GROUP BY w.task_index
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
SELECT w.task_index, coalesce(sum(p.tokens), 0) AS tokens,
       coalesce(sum(p.exact), 0.0) AS metered_exact_usd, coalesce(sum(p.estimate) FILTER (WHERE NOT p.is_turn AND NOT p.cache_unknown AND p.exact IS NULL), 0.0) AS metered_proxy_usd,
       coalesce(sum(p.tokens) FILTER (WHERE p.usd IS NOT NULL), 0) AS priced_tokens,
       count(p.attributed_ms) AS attributed_usage_rows,
       max(m.next_eligible_ms) AS next_eligible_ms,
       coalesce(sum(p.estimate) FILTER (WHERE p.is_turn AND NOT p.cache_unknown), 0.0) AS subscription_list_usd,
       coalesce(sum(p.tokens) FILTER (WHERE p.cache_unknown), 0) AS cache_unknown_tokens,
       coalesce(sum(p.tokens) FILTER (WHERE p.usd IS NULL), 0) AS unpriced_tokens,
       count(p.attributed_ms) FILTER (WHERE NOT p.is_turn) AS metered_usage_rows,
       count(p.attributed_ms) FILTER (WHERE p.is_turn) AS subscription_usage_rows,
       CASE WHEN w.task_index = (SELECT min(other.task_index) FROM windows other
           WHERE other.host = w.host AND other.family = w.family)
       THEN coalesce((SELECT refs FROM bounded_refs f
           WHERE f.host = w.host AND f.family = w.family), '[]') ELSE '[]' END AS thread_refs,
       EXISTS (SELECT 1 FROM families f JOIN native_links n ON n.host = f.host AND n.thread_id = f.thread_id
               WHERE f.host = w.host AND f.family = w.family) AS native_linked,
       coalesce((SELECT ref_count FROM family_counts f WHERE f.host = w.host AND f.family = w.family), 0) AS thread_ref_count
FROM windows w LEFT JOIN estimates p ON p.host = w.host AND p.family = w.family
                                       AND p.attributed_ms BETWEEN w.opened AND w.ended
LEFT JOIN watermarks m USING (task_index)
GROUP BY w.task_index, w.host, w.family ORDER BY w.task_index
