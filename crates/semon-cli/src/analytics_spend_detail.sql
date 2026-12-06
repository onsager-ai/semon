, spend_settings AS (
    SELECT $10::VARCHAR AS settings,
           json_extract_string(settings, '$.dates[*]') AS detail_dates,
           json_extract_string($9::VARCHAR, '$[*]') AS exact_dates
), calendar AS (
    SELECT unnest(json_extract_string(settings, '$.buckets[*].period')) AS period,
           unnest(json_extract_string(settings, '$.buckets[*].label')) AS label,
           epoch_ms(unnest(json_extract_string(settings, '$.buckets[*].start'))::BIGINT) AS starts,
           epoch_ms(unnest(json_extract_string(settings, '$.buckets[*].end'))::BIGINT) AS ends
    FROM spend_settings
), spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           id, native_session_id, lane, native_workspace, ms, model, cache_unknown,
           estimate, spread, method, cause
    FROM spend_usage_cost($3::VARCHAR, $4::VARCHAR, /* detail date list */, $2::VARCHAR, $6::VARCHAR)
), priced_raw AS MATERIALIZED (
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count
    FROM spend_facts
    /* older exact usage */
), priced AS (
    SELECT * FROM priced_raw WHERE ts <= epoch_ms($1::BIGINT)
    /* daily usage */
)
