, spend_settings AS (
    SELECT $9::VARCHAR AS settings,
           json_extract_string($8::VARCHAR, '$.exact[*]') AS exact_dates
), calendar AS (
    SELECT b.period, b.label, epoch_ms(b.start) AS starts, epoch_ms(b."end") AS ends
    FROM spend_settings,
         unnest(json_extract(settings, '$.buckets')::STRUCT(period VARCHAR, label VARCHAR, start BIGINT, "end" BIGINT)[]) c(b)
), spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           ms, model, cache_unknown,
           estimate, spread, method, cause, scope
    FROM spend_usage_cost($3::VARCHAR, $4::VARCHAR, /* detail date list */, $2::VARCHAR, NULL)
), priced AS (
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count, true AS has_event_time
    FROM spend_facts
    /* exact detail usage */
    /* older exact usage */
    /* daily usage */
)
