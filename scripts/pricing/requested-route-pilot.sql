WITH eligible AS (
    SELECT f.*, s.harness_key,
           CAST(f.input_tokens AS HUGEINT) + f.cache_read_tokens + f.cache_write_5m_tokens
               + f.cache_write_1h_tokens + f.output_tokens AS tokens
    FROM fact_step f JOIN dim_session s USING (session_uid)
    WHERE f.usage_owner = 'exclusive' AND s.harness_key IN ('claude', 'codex')
      AND f.ts >= CAST('2026-12-01T01:25:00Z' AS TIMESTAMPTZ)
      AND f.ts >= CAST(? AS TIMESTAMPTZ) AND f.ts < CAST(? AS TIMESTAMPTZ)
), observed_rates AS (
    -- dim_price is the monetary projection of the writer's validated models.dev history.
    SELECT f.*, p.rate_kind, p.speed AS rate_speed, p.threshold_tokens, p.unit, p.usd_per_unit,
           max(p.threshold_tokens) FILTER (WHERE p.speed IS NULL) OVER step AS standard_context,
           max(p.threshold_tokens) FILTER (WHERE p.speed = 'fast') OVER step AS fast_context,
           count(*) FILTER (WHERE p.speed = 'fast') OVER step AS fast_rates,
           CASE p.rate_kind
               WHEN 'input' THEN f.input_tokens
               WHEN 'output' THEN f.output_tokens
               WHEN 'cache_read' THEN f.cache_read_tokens
               WHEN 'cache_write_5m' THEN f.cache_write_5m_tokens
               WHEN 'cache_write_1h' THEN f.cache_write_1h_tokens
               WHEN 'web_search_request' THEN f.web_search_requests
           END AS usage_count
    FROM eligible f
    JOIN dim_price p ON p.price_version = f.price_version AND p.provider = 'anthropic'
      AND p.model = f.model_key AND p.valid_from <= f.ts AND p.learned_at <= f.ts
      AND (p.valid_to IS NULL OR f.ts < p.valid_to)
      AND (p.service_tier IS NULL OR p.service_tier = f.service_tier)
    WHERE f.harness_key = 'claude' AND starts_with(f.model_key, 'claude-')
      AND NOT contains(f.model_key, '/') AND f.tokens > 0
      AND f.price_status = 'priced' AND f.usd_est IS NOT NULL
      AND (NOT f.split_unknown OR f.cache_write_5m_tokens + f.cache_write_1h_tokens = 0)
      AND (f.speed IS NULL OR f.speed IN ('standard', 'fast'))
      AND (f.service_tier IS NULL OR f.service_tier = 'standard')
      AND ((p.threshold_tokens IS NULL AND p.tier IS NULL)
        OR (p.threshold_tokens > 0 AND p.tier = 'long_context'))
    WINDOW step AS (PARTITION BY f.session_uid, f.step_uid)
), selected_rates AS (
    SELECT *, CASE WHEN speed = 'fast' THEN coalesce(fast_context, standard_context)
                   ELSE standard_context END AS context_threshold
    FROM observed_rates
    WHERE usage_count > 0 AND (speed IS NOT NULL OR fast_rates = 0)
), verified AS (
    SELECT session_uid, step_uid, tokens, usd_est
    FROM selected_rates
    WHERE (rate_kind = 'web_search_request' AND unit = 'request'
           AND rate_speed IS NULL AND threshold_tokens IS NULL)
       OR (rate_kind <> 'web_search_request' AND unit = 'mtok'
           AND (CASE WHEN speed = 'fast' THEN rate_speed = 'fast' ELSE rate_speed IS NULL END)
           AND threshold_tokens IS NOT DISTINCT FROM
               (CASE WHEN prompt_size_tokens > context_threshold THEN context_threshold END))
    GROUP BY session_uid, step_uid, tokens, usd_est, input_tokens, output_tokens, cache_read_tokens,
             cache_write_5m_tokens, cache_write_1h_tokens, web_search_requests
    HAVING count(*) = count(DISTINCT rate_kind)
       AND count(*) = CAST(input_tokens > 0 AS INTEGER) + CAST(output_tokens > 0 AS INTEGER)
           + CAST(cache_read_tokens > 0 AS INTEGER) + CAST(cache_write_5m_tokens > 0 AS INTEGER)
           + CAST(cache_write_1h_tokens > 0 AS INTEGER) + CAST(web_search_requests > 0 AS INTEGER)
       AND abs(sum(usage_count * usd_per_unit / (CASE WHEN unit = 'mtok' THEN 1000000 ELSE 1 END))
               - usd_est) <= greatest(abs(usd_est) * 1e-12, 1e-12)
), summary AS (
    SELECT count(*) AS eligible_steps, coalesce(sum(f.tokens), 0) AS eligible_tokens,
           coalesce(sum(v.tokens), 0) AS verified_tokens, sum(v.usd_est) AS verified_native_list_usd
    FROM eligible f LEFT JOIN verified v USING (session_uid, step_uid)
    WHERE f.tokens > 0
), candidates AS (
    SELECT session_uid, step_uid, harness_key, model_key, epoch_ms(ts) AS execution_ms, tokens, input_tokens,
           output_tokens, cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
           web_search_requests, prompt_size_tokens, split_unknown, speed, service_tier
    FROM eligible
    WHERE tokens > 0
      AND (starts_with(model_key, 'onsager/codex/') OR starts_with(model_key, 'group/auto-claude-'))
)
SELECT 'summary' AS kind, CAST(to_json(s) AS VARCHAR) AS payload FROM summary s
UNION ALL
SELECT 'candidate', CAST(to_json(c) AS VARCHAR) FROM candidates c
