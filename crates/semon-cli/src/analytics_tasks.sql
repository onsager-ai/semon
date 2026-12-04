-- The host mapping is the same as analytics_spend.sql. T3 thread families are
-- host-scoped; sessions reach them through native run links or T3 turn IDs.
WITH args AS (
    SELECT CAST(? AS STRUCT(task_index BIGINT, host VARCHAR, family VARCHAR,
                            opened BIGINT, ended BIGINT)[]) AS windows, ? AS hosts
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
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host, r.provider, r.native_session_id, r.thread_id
    FROM fact_t3_run r
    WHERE r.native_session_id IS NOT NULL AND EXISTS (
        SELECT 1 FROM windows w WHERE w.host = lower(ltrim(rtrim(r.machine_key)))
    )
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(r.machine_key))), r.provider, r.native_session_id
        ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), raw_usage AS (
    SELECT f.step_uid AS id, false AS is_turn, epoch_ms(epoch_ms(f.ts)) AS ts,
           th.host, th.family, f.model_key, f.usd_est, f.price_version, f.cache_unknown,
           f.prompt_size_tokens, f.speed, f.service_tier, f.input_tokens, f.output_tokens,
           f.cache_read_tokens, f.cache_write_5m_tokens, f.cache_write_1h_tokens, f.web_search_requests
    FROM fact_step f JOIN sessions s ON s.session_uid = f.session_uid
    JOIN native_links r ON r.host = s.host AND r.native_session_id = s.native_session_id
                      AND r.provider = s.harness_key
    JOIN families th ON th.host = r.host AND th.thread_id = r.thread_id
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
    UNION ALL
    SELECT t.turn_uid, true, epoch_ms(epoch_ms(t.started_at)), th.host, th.family,
           coalesce(t.executed_model, t.selected_model, 'unknown'),
           t.usd_est, NULL, false, coalesce(t.input_tokens, 0), NULL, NULL,
           greatest(0, t.input_tokens - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0)),
           t.output_tokens, coalesce(t.cached_input_tokens, 0), coalesce(t.cache_creation_tokens, 0), 0, 0
    FROM fact_turn t JOIN sessions s ON s.session_uid = t.session_uid
    JOIN families th ON th.host = s.host AND th.thread_id = t.thread_id
    WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
), period_usage AS (
    SELECT u.*, coalesce(input_tokens, 0) + coalesce(output_tokens, 0) + cache_read_tokens
               + cache_write_5m_tokens + cache_write_1h_tokens AS tokens,
           CASE WHEN starts_with(model_key, 'onsager/codex/') THEN substr(model_key, 15)
                WHEN starts_with(model_key, 'onsager/auto/') THEN substr(model_key, 14)
                WHEN starts_with(model_key, 'group/auto-') THEN substr(model_key, 12)
                WHEN starts_with(model_key, 'codex/') THEN substr(model_key, 7)
                ELSE model_key END AS base_model
    FROM raw_usage u
    WHERE EXISTS (SELECT 1 FROM windows w WHERE w.host = u.host AND w.family = u.family
                  AND epoch_ms(u.ts) BETWEEN w.opened AND w.ended)
), kinds AS (
    SELECT kind FROM (VALUES ('input'), ('output'), ('cache_read'), ('cache_write_5m'),
                             ('cache_write_1h'), ('web_search_request')) AS k(kind)
), quantities AS (
    SELECT u.*, k.kind,
           CASE k.kind WHEN 'input' THEN CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE input_tokens END
                       WHEN 'output' THEN output_tokens
                       WHEN 'cache_read' THEN cache_read_tokens + CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE 0 END
                       WHEN 'cache_write_5m' THEN cache_write_5m_tokens
                       WHEN 'cache_write_1h' THEN cache_write_1h_tokens
                       WHEN 'web_search_request' THEN web_search_requests END AS quantity
    FROM period_usage u CROSS JOIN kinds k
    WHERE u.usd_est IS NULL AND u.input_tokens IS NOT NULL AND u.output_tokens IS NOT NULL
), rate_models AS (
    SELECT q.*, CASE WHEN m.exact_model THEN q.model_key ELSE q.base_model END AS rate_model
    FROM quantities q CROSS JOIN (VALUES (true), (false)) AS m(exact_model)
    WHERE q.quantity > 0 AND (m.exact_model OR q.model_key <> q.base_model)
), rate_components AS (
    SELECT q.id, q.is_turn, q.quantity *
        CASE WHEN p.unit = 'mtok' THEN p.usd_per_unit / 1000000.0 ELSE p.usd_per_unit END AS usd
    FROM rate_models q
    LEFT JOIN dim_price p ON p.model = q.rate_model
        AND p.rate_kind = q.kind
        AND p.unit = CASE WHEN q.kind = 'web_search_request' THEN 'request' ELSE 'mtok' END
        AND (p.speed IS NULL OR p.speed = q.speed)
        AND (p.service_tier IS NULL OR p.service_tier = q.service_tier)
        AND (p.threshold_tokens IS NULL OR q.prompt_size_tokens > p.threshold_tokens)
        AND epoch_ms(p.valid_from) <= epoch_ms(q.ts)
        AND (p.valid_to IS NULL OR epoch_ms(p.valid_to) > epoch_ms(q.ts))
    QUALIFY row_number() OVER (
        PARTITION BY q.is_turn, q.id, q.kind
        ORDER BY (p.model = q.model_key) DESC NULLS LAST,
                 (p.price_version = q.price_version) DESC NULLS LAST,
                 (p.speed IS NOT NULL) DESC, (p.service_tier IS NOT NULL) DESC,
                 p.threshold_tokens DESC NULLS LAST, p.valid_from DESC, p.learned_at DESC,
                 p.provider, p.price_version
    ) = 1
), fallback_cost AS (
    SELECT id, is_turn, CASE WHEN count(usd) = count(*) THEN sum(usd) END AS usd
    FROM rate_components GROUP BY id, is_turn
), priced AS (
    SELECT u.*, coalesce(u.usd_est, f.usd) AS usd,
           CASE WHEN NOT u.is_turn AND NOT u.cache_unknown AND u.model_key NOT LIKE 'onsager/codex/%'
                THEN u.usd_est END AS exact
    FROM period_usage u LEFT JOIN fallback_cost f ON f.id = u.id AND f.is_turn = u.is_turn
)
SELECT w.task_index, coalesce(sum(p.tokens), 0) AS tokens,
       coalesce(sum(p.exact), 0.0) AS exact_usd, coalesce(sum(p.usd), 0.0) AS exact_plus_proxy_usd,
       coalesce(sum(p.tokens) FILTER (WHERE p.usd IS NOT NULL), 0) AS priced_tokens,
       count(p.id) AS attributed_usage_rows
FROM windows w LEFT JOIN priced p ON p.host = w.host AND p.family = w.family
                                 AND epoch_ms(p.ts) BETWEEN w.opened AND w.ended
GROUP BY w.task_index ORDER BY w.task_index
