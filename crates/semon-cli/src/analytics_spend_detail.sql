, spend_settings AS (
    SELECT $8::VARCHAR AS settings,
           json_extract_string($7::VARCHAR, '$.exact[*]') AS exact_dates,
           json_extract_string(settings, '$.dates[*]') AS detail_dates
), calendar AS (
    SELECT json_extract_string(b, '$.period') AS period, json_extract_string(b, '$.label') AS label,
           epoch_ms(json_extract_string(b, '$.start')::BIGINT) AS starts,
           epoch_ms(json_extract_string(b, '$.end')::BIGINT) AS ends
    FROM spend_settings, unnest(json_extract(settings, '$.buckets[*]')) c(b)
), spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           ms, model, cache_unknown,
           estimate, method, cause, scope, cache_estimated_usd AS point,
           IF(NOT cache_unknown AND NOT is_turn AND exact IS NULL, estimate, NULL) AS metered_proxy,
           IF(NOT cache_unknown AND is_turn, estimate, NULL) AS subscription_list,
           IF(cache_unknown, low, NULL) AS cache_low,
           IF(cache_unknown, high, NULL) AS cache_high
    FROM spend_usage_cost($3::VARCHAR, $4::VARCHAR, /* detail date list */, $2::VARCHAR, NULL)
)
/* historical pricing */
, priced AS (
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count,
           cache_unknown, cache_low, cache_high, point
    FROM spend_facts
    /* exact detail usage */
    /* historical usage */
)
