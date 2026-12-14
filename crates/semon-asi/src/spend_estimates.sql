/* digest rates */, model_keys AS (
    SELECT model_key,
           /* digest native model */ AS stripped
    FROM (SELECT DISTINCT model_key FROM usage_rows WHERE model_key IS DISTINCT FROM '<synthetic>')
), model_names AS (
    SELECT model_key, stripped,
           -- Match the digest's ASCII model grammar without a regex function.
           (length(stripped) > 0 AND NOT EXISTS (
               SELECT 1 FROM unnest(range(1, length(stripped) + 1)) AS chars(pos)
               WHERE NOT contains('ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.:-', substr(stripped, pos, 1))
                  OR (pos = 1 AND contains('.:-', substr(stripped, pos, 1)))
           )) AS valid
    FROM model_keys
), model_catalog AS (
    SELECT model_key,
           IF(valid, model_key, 'unknown') AS model,
           IF(valid, stripped, 'unknown') AS native_model,
           starts_with(model, 'onsager/codex/') AS gateway,
           /* digest OpenAI family */ AS is_openai_family
    FROM model_names
), spend_labels AS (
    /* spend labels */
), estimates AS (
    SELECT p.*, write5_rate, write1_rate,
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
             THEN coalesce(ascribed, fallback) ELSE ascribed END AS estimate
    FROM spend_labels p LEFT JOIN digest_rates r ON r.model =
        /* digest rate model */
)
