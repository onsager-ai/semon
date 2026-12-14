, priced_facts AS (
    SELECT f.step_uid AS id, f.session_uid, f.dt, f.repo_key, NULL AS thread_id,
           epoch_ms(epoch_ms(f.ts)) AS ts, false AS is_turn, s.harness_key, f.model_key,
           f.exact_usd AS exact, coalesce(f.exact_usd, f.proxy_usd) AS usd,
           f.input_tokens + f.output_tokens + f.cache_read_tokens + f.cache_write_5m_tokens
               + f.cache_write_1h_tokens AS tokens, 1::BIGINT AS row_count,
           coalesce(f.cache_unknown, false) AS cache_unknown
    FROM v_step_cost f JOIN dim_session s ON s.session_uid = f.session_uid CROSS JOIN bounds
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
      AND f.dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
      AND epoch_ms(epoch_ms(f.ts)) BETWEEN window_start AND now_utc
    UNION ALL
    SELECT t.turn_uid, t.session_uid, t.dt, NULL, t.thread_id, epoch_ms(epoch_ms(t.started_at)), true,
           'antigravity', coalesce(t.executed_model, t.selected_model, 'unknown'), NULL, t.usd_est,
           greatest(0, t.input_tokens - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0))
               + coalesce(t.output_tokens, 0) + coalesce(t.cached_input_tokens, 0) + coalesce(t.cache_creation_tokens, 0),
           1::BIGINT, false
    FROM v_turn_cost t CROSS JOIN bounds
    WHERE t.dt BETWEEN CAST($3 AS VARCHAR) AND CAST($4 AS VARCHAR)
      AND epoch_ms(epoch_ms(t.started_at)) BETWEEN window_start AND now_utc
), priced_raw AS (
    SELECT * FROM priced_facts
), priced AS (
    SELECT * FROM priced_raw
)
