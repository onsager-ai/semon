matched_usage AS MATERIALIZED (
    SELECT u.dt, u.session_uid, u.repo_key, u.attributed_at, u.as_of, u.model_key, u.model_alias,
           u.provider, u.speed, u.service_tier, u.split_unknown, u.cache_unknown, u.prompt_size_tokens,
           u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_5m_tokens,
           u.cache_write_1h_tokens, u.web_search_requests, u.tokens, u.override_usd,
           false AS is_turn, NULL::VARCHAR AS eligible_google_id, NULL::VARCHAR AS response_id
    FROM projected_usage u
    WHERE NOT u.is_turn AND u.model_key IS DISTINCT FROM '<synthetic>'
      AND NOT coalesce(u.dt = route_dt AND u.harness_key IN ('codex', 'claude'), false)
    UNION ALL
    SELECT f.dt, f.session_uid, f.repo_key, f.ts, f.ts, f.model_key, f.model_alias,
           f.provider, f.speed, f.service_tier, coalesce(f.split_unknown, false), coalesce(f.cache_unknown, false),
           f.prompt_size_tokens, f.input_tokens, f.output_tokens, f.cache_read_tokens, f.cache_write_5m_tokens,
           f.cache_write_1h_tokens, f.web_search_requests,
           f.input_tokens + f.output_tokens + f.cache_read_tokens + f.cache_write_5m_tokens + f.cache_write_1h_tokens,
           o.usd_est, false, NULL, split_part(f.step_uid, '/', -1)
    FROM fact_step f JOIN spend_sessions s USING (session_uid)
    LEFT JOIN dim_price_override o
        ON o.step_uid = CASE WHEN NOT f.cache_unknown THEN f.step_uid END
       AND o.evidence_sha256 = f.evidence_sha256
    WHERE f.dt = route_dt AND f.dt BETWEEN from_dt AND to_dt AND list_contains(dates, f.dt)
      AND f.model_key IS DISTINCT FROM '<synthetic>'
      AND f.usage_owner = 'exclusive' AND s.harness_key IN ('codex', 'claude')
)
/* task pricing */
