, spend_settings AS (
    SELECT $10::VARCHAR AS settings,
           json_extract_string($9::VARCHAR, '$.exact[*]') AS exact_dates
), calendar AS (
    SELECT unnest(json_extract_string(settings, '$.buckets[*].period')) AS period,
           unnest(json_extract_string(settings, '$.buckets[*].label')) AS label,
           epoch_ms(unnest(json_extract_string(settings, '$.buckets[*].start'))::BIGINT) AS starts,
           epoch_ms(unnest(json_extract_string(settings, '$.buckets[*].end'))::BIGINT) AS ends
    FROM spend_settings
), spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           response_id, native_session_id, lane, native_workspace, ms, model, cache_unknown,
           estimate, spread, method, cause
    FROM spend_usage_cost($3::VARCHAR, $4::VARCHAR, /* detail date list */, $2::VARCHAR, $6::VARCHAR, $8::VARCHAR)
), priced AS (
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count, true AS has_event_time
    FROM spend_facts
    /* exact detail usage */
    /* older exact usage */
    /* daily usage */
)
