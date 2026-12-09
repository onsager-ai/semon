WITH measured AS (
    SELECT s.harness_key, f.model_key, epoch_ms(f.ts) AS execution_ms,
           CAST(f.input_tokens AS HUGEINT) + f.output_tokens + f.cache_read_tokens
               + f.cache_write_5m_tokens + f.cache_write_1h_tokens AS tokens,
           f.input_tokens, f.output_tokens, f.cache_read_tokens, f.cache_write_5m_tokens,
           f.cache_write_1h_tokens, f.web_search_requests, f.prompt_size_tokens,
           f.split_unknown, f.cache_unknown, f.speed, f.service_tier, f.usd_est, f.price_version
    FROM v_step_cost f JOIN dim_session s USING (session_uid)
    WHERE f.usage_owner = 'exclusive' AND s.harness_key IN ('claude', 'codex')
      AND f.ts >= CAST('2026-12-01T01:25:00Z' AS TIMESTAMPTZ)
      AND f.ts >= CAST(? AS TIMESTAMPTZ) AND f.ts < CAST(? AS TIMESTAMPTZ)
)
SELECT CAST(to_json(m) AS VARCHAR) AS payload FROM measured m WHERE m.tokens > 0
