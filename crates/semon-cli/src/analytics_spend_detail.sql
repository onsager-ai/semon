, spend_settings AS (
    SELECT $10::VARCHAR AS settings,
           json_extract_string($9::VARCHAR, '$.exact[*]') AS exact_dates
), calendar AS (
    SELECT b.period, b.label, epoch_ms(b.start) AS starts, epoch_ms(b."end") AS ends
    FROM spend_settings,
         unnest(json_extract(settings, '$.buckets')::STRUCT(period VARCHAR, label VARCHAR, start BIGINT, "end" BIGINT)[]) c(b)
), spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           lane, native_workspace IS NOT NULL AS native_lane, ms, model, cache_unknown,
           estimate, method, cause, scope,
           CASE WHEN method = 'range' THEN low END AS cache_low,
           CASE WHEN method = 'range' THEN high END AS cache_high
    FROM spend_usage_cost($3::VARCHAR, $4::VARCHAR, /* detail date list */, $2::VARCHAR, $6::VARCHAR, NULL)
)
/* historical pricing */
, priced AS (
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count, true AS has_event_time,
           cache_unknown, cache_low, cache_high
    FROM spend_facts
    /* exact detail usage */
    /* historical usage */
)
