, spend_settings AS (
    SELECT CAST($10 AS VARCHAR) AS settings
), calendar_values AS (
    SELECT unnest(json_extract_string(settings, '$.buckets[*].period')) AS period,
           unnest(json_extract_string(settings, '$.buckets[*].label')) AS label,
           unnest(json_extract_string(settings, '$.buckets[*].start')) AS start_ms,
           unnest(json_extract_string(settings, '$.buckets[*].end')) AS end_ms
    FROM spend_settings
), calendar AS (
    SELECT period, label, epoch_ms(CAST(start_ms AS BIGINT)) AS starts,
           epoch_ms(CAST(end_ms AS BIGINT)) AS ends FROM calendar_values
), spend_facts AS MATERIALIZED (
    SELECT * FROM spend_usage_cost(CAST($3 AS VARCHAR), CAST($4 AS VARCHAR),
        /* detail date list */, CAST($2 AS VARCHAR), CAST($6 AS VARCHAR))
), priced_raw AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, model_key, exact, usd, tokens, row_count
    FROM spend_facts
    /* older exact usage */
), priced AS (
    SELECT * FROM priced_raw WHERE ts <= epoch_ms(CAST($1 AS BIGINT))
    /* daily usage */
)
