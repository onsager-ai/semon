, pricing_24h AS (
    SELECT coalesce(sum(tokens), 0) AS total_tokens,
           coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0) AS unpriced_tokens,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NOT NULL) AS priced_steps,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NULL) AS unpriced_steps
    FROM priced_raw
)
SELECT 'pricing_24h' AS section, CAST(to_json(p) AS VARCHAR) AS payload FROM pricing_24h p
UNION ALL SELECT 'freshness', CAST(to_json(f) AS VARCHAR)
FROM (SELECT strftime(now_utc, '%Y-%m-%dT%H:%M:%S.%gZ') AS generated_at_utc FROM bounds) f
UNION ALL SELECT 'host_provider', CAST(to_json(h) AS VARCHAR) FROM host_provider h
UNION ALL SELECT 't3_source', CAST(to_json(t) AS VARCHAR) FROM t3_sources t
UNION ALL SELECT 'source_freshness', CAST(to_json(s) AS VARCHAR) FROM source_freshness s
