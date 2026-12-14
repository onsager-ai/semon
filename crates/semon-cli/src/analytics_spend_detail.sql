, spend_settings AS (
    SELECT $8::VARCHAR AS settings,
           json_extract_string($7::VARCHAR, '$.exact[*]') AS exact_dates,
           json_extract_string(settings, '$.dates[*]') AS detail_dates
), calendar AS (
    SELECT json_extract_string(b, '$.period') AS period, json_extract_string(b, '$.label') AS label,
           epoch_ms(json_extract_string(b, '$.start')::BIGINT) AS starts,
           epoch_ms(json_extract_string(b, '$.end')::BIGINT) AS ends
    FROM spend_settings, unnest(json_extract(settings, '$.buckets[*]')) c(b)
)
/* spend facts */
/* historical pricing */
, priced AS (
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count,
           cache_unknown, cache_low, cache_high, point
    FROM spend_facts
    /* exact detail usage */
    /* historical usage */
)
