, spend_facts AS MATERIALIZED (
    SELECT dt, ts, is_turn, harness_key, exact, usd, tokens, row_count,
           ms, model, cache_unknown,
           estimate, method, cause, scope, cache_estimated_usd AS point,
           IF(NOT cache_unknown AND NOT is_turn AND exact IS NULL, estimate, NULL) AS metered_proxy,
           IF(NOT cache_unknown AND is_turn, estimate, NULL) AS subscription_list,
           IF(cache_unknown, low, NULL) AS cache_low,
           IF(cache_unknown, high, NULL) AS cache_high
    FROM /* spend cost source */
)
