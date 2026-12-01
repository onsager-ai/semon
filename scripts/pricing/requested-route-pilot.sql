WITH eligible AS (
    SELECT f.*, s.harness_key,
           CAST(f.input_tokens AS HUGEINT) + f.cache_read_tokens + f.cache_write_5m_tokens
               + f.cache_write_1h_tokens + f.output_tokens AS tokens,
           f.price_status = 'priced' AND f.usd_est IS NOT NULL
               AND NOT contains(f.model_key, '/')
               AND (NOT f.split_unknown OR f.cache_write_5m_tokens + f.cache_write_1h_tokens = 0)
               AND (f.speed IS NULL OR f.speed IN ('standard', 'fast'))
               AND (f.service_tier IS NULL OR f.service_tier = 'standard')
               AND f.price_version IN (SELECT price_version FROM dim_price) AS verified
    FROM fact_step f JOIN dim_session s USING (session_uid)
    WHERE f.usage_owner = 'exclusive' AND s.harness_key IN ('claude', 'codex')
      AND f.ts >= CAST('2026-12-01T01:25:00Z' AS TIMESTAMPTZ)
      AND f.ts >= CAST(? AS TIMESTAMPTZ) AND f.ts < CAST(? AS TIMESTAMPTZ)
), summary AS (
    SELECT count(*) AS eligible_steps, coalesce(sum(tokens), 0) AS eligible_tokens,
           coalesce(sum(tokens) FILTER (WHERE verified), 0) AS verified_tokens,
           sum(usd_est) FILTER (WHERE verified) AS verified_native_list_usd
    FROM eligible
    WHERE tokens > 0
), candidates AS (
    SELECT model_key, epoch_ms(ts) AS execution_ms, tokens, input_tokens,
           output_tokens, cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
           web_search_requests, prompt_size_tokens, split_unknown, speed, service_tier
    FROM eligible
    WHERE tokens > 0 AND NOT verified
      AND ((harness_key = 'codex' AND starts_with(model_key, 'onsager/codex/'))
        OR (harness_key = 'claude' AND starts_with(model_key, 'group/auto-claude-')))
)
SELECT 'summary' AS kind, CAST(to_json(s) AS VARCHAR) AS payload FROM summary s
UNION ALL
SELECT 'candidate', CAST(to_json(c) AS VARCHAR) FROM candidates c
