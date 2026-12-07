, /* digest rates */,
historical_usage AS (
    SELECT dt, CAST(dt AS TIMESTAMP) AS ts, is_turn, exact_usd AS exact,
           coalesce(exact_usd, proxy_usd, turn_usd) AS usd, tokens, row_count, false AS has_event_time,
           cache_unknown, model_key, min_prompt_tokens AS min_prompt, max_prompt_tokens AS max_prompt,
           input_tokens, output_tokens
    FROM v_usage_daily_cost
    WHERE dt BETWEEN epoch_ms($5::BIGINT)::DATE::VARCHAR AND $4::VARCHAR
      AND dt NOT IN (SELECT unnest(exact_dates) FROM spend_settings)
    /* older exact usage */
), historical_models AS (
    SELECT *,
           CASE WHEN cache_unknown AND tokens > 0 THEN
                CASE WHEN starts_with(model_key, 'onsager/codex/gpt-') THEN substr(model_key, 15)
                     WHEN starts_with(model_key, 'onsager/codex/') THEN NULL
                     WHEN starts_with(model_key, 'onsager/auto/') THEN substr(model_key, 14)
                     WHEN starts_with(model_key, 'group/auto-') THEN substr(model_key, 12)
                     WHEN starts_with(model_key, 'codex/') THEN substr(model_key, 7)
                     ELSE model_key END
           END AS band_model
    FROM historical_usage
), historical_bands AS (
    -- Daily buckets can span a digest rate threshold. Use the lowest and
    -- highest observed prompt sizes to bound that bucket's cost.
    SELECT dt, ts, is_turn, exact, usd, tokens, row_count, has_event_time, cache_unknown,
           (input_tokens * lo.read_rate * IF(starts_with(band_model, 'gpt-') AND min_prompt > 272000, 2, 1)
                + output_tokens * lo.output_rate * IF(starts_with(band_model, 'gpt-') AND min_prompt > 272000, 1.5, 1)) / 1000000.0 AS cache_low,
           (input_tokens * hi.input_rate * IF(starts_with(band_model, 'gpt-') AND max_prompt > 272000, 2, 1)
                + output_tokens * hi.output_rate * IF(starts_with(band_model, 'gpt-') AND max_prompt > 272000, 1.5, 1)) / 1000000.0 AS cache_high
    FROM historical_models
    LEFT JOIN digest_rates lo ON lo.model =
        CASE WHEN band_model = 'claude-haiku-5-5' AND min_prompt > 100000 THEN band_model || '>100000'
             WHEN band_model = 'gemini-4-argon' AND dt <= '2026-11-30' THEN 'gemini-4-argon-promo'
             ELSE band_model END
    LEFT JOIN digest_rates hi ON hi.model =
        CASE WHEN band_model = 'claude-haiku-5-5' AND max_prompt > 100000 THEN band_model || '>100000'
             WHEN band_model = 'gemini-4-argon' AND dt <= '2026-11-30' THEN 'gemini-4-argon-promo'
             ELSE band_model END
)
