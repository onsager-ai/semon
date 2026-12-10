, cache_model_keys AS (
    SELECT DISTINCT model_key, cache_model
    FROM cache_pricing_input WHERE cache_unknown
), cache_donors AS (
    SELECT model_key, CASE
        WHEN regexp_matches(cache_model, '^claude-opus-[0-9]') THEN 'claude-opus-5-5'
        WHEN regexp_matches(cache_model, '^claude-sonnet-[0-9]') THEN 'claude-sonnet-5-5'
        WHEN regexp_matches(cache_model, '^claude-haiku-[0-9]') THEN 'claude-haiku-5-5'
        WHEN cache_model = 'gpt-6.1-terra' THEN 'gpt-6.1-sol'
        ELSE cache_model END AS donor
    FROM cache_model_keys
), cache_valued AS (
    SELECT u.*,
        CASE WHEN cache_unknown AND NOT split_unknown
                  AND tokens > 0
             THEN cache_fixed_usd + CASE WHEN input_tokens = 0 THEN 0.0 ELSE input_tokens / 1000000.0 * (
                 p.fresh * cache_rates[1] + p.read * cache_rates[2]
                 + CASE WHEN p.write_5m = 0 THEN 0.0 ELSE p.write_5m * cache_rates[3] END
                 + CASE WHEN p.write_1h = 0 THEN 0.0 ELSE p.write_1h * cache_rates[4] END
             ) END
        END AS cache_estimate_raw,
        CASE WHEN isfinite(cache_estimate_raw) AND cache_estimate_raw >= 0 AND p.donor IS NOT NULL
             THEN cache_estimate_raw END AS cache_estimated_usd,
        CASE WHEN cache_estimated_usd IS NOT NULL THEN p.donor END AS cache_estimate_donor,
        CASE WHEN cache_unknown AND NOT split_unknown AND tokens > 0
                  AND (input_tokens = 0 OR list_count(cache_rates[1:2]) = 2)
             THEN cache_fixed_usd + IF(input_tokens = 0, 0.0, input_tokens / 1000000.0 * list_min(cache_rates)) END AS catalog_cache_low,
        CASE WHEN cache_unknown AND NOT split_unknown AND tokens > 0
                  AND (input_tokens = 0 OR list_count(cache_rates[1:2]) = 2)
             THEN cache_fixed_usd + IF(input_tokens = 0, 0.0, input_tokens / 1000000.0 * list_max(cache_rates)) END AS catalog_cache_high
    FROM cache_pricing_input u
    LEFT JOIN cache_donors d ON u.cache_unknown AND u.model_key = d.model_key
    LEFT JOIN cache_profiles p USING (donor)
)
