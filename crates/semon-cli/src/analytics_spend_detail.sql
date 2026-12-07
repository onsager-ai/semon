, spend_settings AS (
    SELECT $10::VARCHAR AS settings,
           json_extract_string($9::VARCHAR, '$.exact[*]') AS exact_dates,
           json_extract_string(settings, '$.dates[*]') AS detail_dates
), calendar AS (
    SELECT json_extract_string(b, '$.period') AS period, json_extract_string(b, '$.label') AS label,
           epoch_ms(json_extract_string(b, '$.start')::BIGINT) AS starts,
           epoch_ms(json_extract_string(b, '$.end')::BIGINT) AS ends
    FROM spend_settings, unnest(json_extract(settings, '$.buckets[*]')) c(b)
), spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           lane, native_workspace IS NOT NULL AS native_lane, ms, model, cache_unknown,
           estimate, method, cause, scope,
           IF(NOT cache_unknown AND NOT is_turn AND exact IS NULL, estimate, NULL) AS metered_proxy,
           IF(NOT cache_unknown AND is_turn, estimate, NULL) AS subscription_list,
           CASE WHEN method = 'range' THEN low END AS cache_low,
           CASE WHEN method = 'range' THEN high END AS cache_high
    FROM spend_usage_cost($3::VARCHAR, $4::VARCHAR, /* detail date list */, $2::VARCHAR, $6::VARCHAR, NULL)
)
/* historical pricing */
, priced AS (
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count,
           cache_unknown, cache_low, cache_high
    FROM spend_facts
    /* exact detail usage */
    /* historical usage */
)
