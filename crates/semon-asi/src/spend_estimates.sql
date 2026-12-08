/* digest rates */, model_names AS (
    SELECT model_key,
           /* digest native model */ AS stripped,
           regexp_full_match(stripped, '[A-Za-z0-9_][A-Za-z0-9_.:-]*') OR model_key = '<synthetic>' AS valid,
           IF(valid, model_key, 'unknown') AS model,
           IF(valid, stripped, 'unknown') AS native_model
    FROM (SELECT DISTINCT model_key FROM usage_rows)
), model_catalog AS (
    SELECT model_key, model, native_model, starts_with(model, 'onsager/codex/') AS gateway,
           /* digest OpenAI family */ AS is_openai_family,
           starts_with(model, 'group/auto-') OR starts_with(model, 'onsager/auto/') AS is_alias,
           starts_with(model, 'onsager/') AS is_onsager,
           starts_with(model, 'gpt-') AS is_bare_gpt
    FROM model_names
), spend_labels AS (
    /* spend labels */
), estimates AS (
    SELECT p.*,
        IF(/* digest long GPT */, 2, 1) AS input_factor,
        IF(input_factor = 2, 1.5, 1) AS output_factor,
        outputs * output_rate * output_factor / 1000000.0 AS output_cost,
        inputs * input_rate * input_factor / 1000000.0 + output_cost AS high,
        inputs * read_rate * input_factor / 1000000.0 + output_cost AS low,
        CASE WHEN NOT cache_unknown THEN usd END AS ascribed,
        CASE WHEN NOT cache_unknown THEN high + (reads * read_rate * input_factor
                + writes_5m * write5_rate + writes_1h * write1_rate) / 1000000.0
        END AS fallback,
        CASE WHEN tokens > 0 AND (NOT gateway OR is_openai_family)
             THEN coalesce(ascribed, fallback) ELSE ascribed END AS estimate,
        CASE WHEN cache_unknown AND tokens > 0 AND (NOT gateway OR is_openai_family)
                  AND low IS NOT NULL AND high IS NOT NULL THEN 'range'
             WHEN estimate IS NULL THEN 'unpriced'
             WHEN ascribed IS NULL OR gateway OR is_alias OR (is_turn AND NOT executed) THEN 'proxy:' || native_model
             ELSE 'exact' END AS method,
        CASE WHEN is_turn THEN 'antigravity_unpriced'
             WHEN cache_unknown THEN 'cache_unknown'
             WHEN native_model = 'claude-haiku-5-5' AND prompt > 100000 THEN 'haiku_long_context'
             WHEN is_alias THEN 'alias'
             WHEN is_onsager OR (harness_key = 'claude' AND is_bare_gpt)
                  THEN 'unmatched_gateway_id' ELSE 'missing_rate' END AS cause
    FROM spend_labels p LEFT JOIN digest_rates r ON r.model =
        /* digest rate model */
)
