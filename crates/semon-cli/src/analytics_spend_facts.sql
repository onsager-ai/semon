, spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           ms, model, cache_unknown,
           estimate, method, cause, scope,
           IF(NOT cache_unknown AND NOT is_turn AND exact IS NULL, estimate, NULL) AS metered_proxy,
           IF(NOT cache_unknown AND is_turn, estimate, NULL) AS subscription_list,
           CASE WHEN method = 'range' THEN low END AS cache_low,
           CASE WHEN method = 'range' THEN high END AS cache_high
    FROM /* spend cost source */
)
