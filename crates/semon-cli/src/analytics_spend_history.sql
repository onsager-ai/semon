, historical_usage AS (
    SELECT dt, CAST(dt AS TIMESTAMP) AS ts, is_turn, exact_usd AS exact,
           coalesce(exact_usd, proxy_usd, turn_usd) AS usd, tokens, row_count, false AS has_event_time,
           cache_unknown, cache_low, cache_high
    FROM v_usage_daily_cost
    WHERE dt BETWEEN epoch_ms($5::BIGINT)::DATE::VARCHAR AND $4::VARCHAR
      AND dt NOT IN (SELECT unnest(exact_dates) FROM spend_settings)
    /* older exact usage */
)
