, priced_raw AS MATERIALIZED (
    SELECT dt, epoch_ms(epoch_ms(attributed_at)) AS ts, is_turn, CASE WHEN is_turn THEN 'antigravity' ELSE harness_key END AS harness_key,
           model_key, exact, usd, tokens, 1::BIGINT AS row_count, cache_unknown
           /* pricing lane key */
    FROM task_usage_cost(CAST($3 AS VARCHAR), CAST($4 AS VARCHAR), $5, /* pricing upper bound */,
         /* exact pricing dates */) CROSS JOIN bounds
), priced AS (
    SELECT * FROM priced_raw /* exact rows */
    /* daily usage */
)
