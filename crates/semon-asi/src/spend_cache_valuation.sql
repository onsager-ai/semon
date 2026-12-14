, cache_model_keys AS (
    SELECT DISTINCT model_key, cache_model, split_part(cache_model, '-', 2) AS family
    FROM cache_pricing_input WHERE cache_unknown
), cache_donors AS (
    SELECT model_key, CASE
        WHEN starts_with(cache_model, 'claude-') AND family IN ('opus', 'sonnet', 'haiku')
             AND substr(split_part(cache_model, '-', 3), 1, 1) BETWEEN '0' AND '9'
             THEN concat('claude-', family, '-5-5')
        WHEN cache_model = 'gpt-6.1-terra' THEN 'gpt-6.1-sol'
        ELSE cache_model END AS donor,
        -- Escape the model key as a single JSON Pointer component.
        json_extract(profiles, concat('/', replace(replace(donor, '~', '~0'), '/', '~1'))) AS profile
    FROM cache_model_keys CROSS JOIN cache_profile_source
), cache_profiles AS (
    SELECT model_key, donor,
        json_extract(profile, '$.shares.fresh')::DOUBLE AS fresh,
        json_extract(profile, '$.shares.read')::DOUBLE AS read,
        json_extract(profile, '$.shares.write_5m')::DOUBLE AS write_5m,
        json_extract(profile, '$.shares.write_1h')::DOUBLE AS write_1h
    FROM cache_donors WHERE profile IS NOT NULL
), cache_valued AS (
    SELECT u.*,
        -- The parser stores the unsplit quantity in the 5m column.
        IF(split_unknown, cache_write_5m_tokens, 0) AS unsplit_write_tokens,
        cache_observed_usd[1] + cache_observed_usd[2]
            + IF(split_unknown, 0.0, cache_observed_usd[3])
            + cache_observed_usd[4] + cache_observed_usd[5] AS cache_fixed_usd,
        CASE WHEN unsplit_write_tokens = 0 THEN [0.0, 0.0]
             WHEN cache_rates[3] IS NOT NULL AND cache_rates[4] IS NOT NULL THEN [
                 unsplit_write_tokens / 1000000.0 * least(cache_rates[3], cache_rates[4]),
                 unsplit_write_tokens / 1000000.0 * greatest(cache_rates[3], cache_rates[4])
             ] END AS catalog_unsplit_write_range,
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
        CASE WHEN cache_unknown AND (tokens > 0 OR web_search_requests > 0)
                  AND (input_tokens = 0 OR (cache_rates[1] IS NOT NULL AND cache_rates[2] IS NOT NULL))
             THEN cache_fixed_usd + catalog_unsplit_write_range[1]
                  + IF(input_tokens = 0, 0.0, input_tokens / 1000000.0 *
                  least(cache_rates[1], cache_rates[2], cache_rates[3], cache_rates[4])) END AS catalog_cache_low,
        CASE WHEN cache_unknown AND (tokens > 0 OR web_search_requests > 0)
                  AND (input_tokens = 0 OR (cache_rates[1] IS NOT NULL AND cache_rates[2] IS NOT NULL))
             THEN cache_fixed_usd + catalog_unsplit_write_range[2]
                  + IF(input_tokens = 0, 0.0, input_tokens / 1000000.0 *
                  greatest(cache_rates[1], cache_rates[2], cache_rates[3], cache_rates[4])) END AS catalog_cache_high
    FROM cache_pricing_input u
    LEFT JOIN cache_profiles p ON u.cache_unknown AND u.model_key = p.model_key
)
