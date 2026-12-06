-- Spend attribution and the digest rate snapshot from scripts/pricing/digest_cost_readout.py.
CREATE MACRO spend_usage_cost(from_dt, to_dt, dates, hosts, route_dt) AS TABLE (
WITH /* projected usage */ reported_hosts AS (
    SELECT machine_key, lower(json_extract_string(hosts, concat('/', machine_key))) AS hostname,
           count(*) OVER (PARTITION BY hostname) AS hostname_count
    FROM dim_machine
), spend_sessions AS (
    SELECT s.session_uid, s.native_session_id, s.harness_key, s.repo_key, s.machine_key, hostname,
           CASE WHEN hostname_count = 1 THEN hostname END AS unique_hostname
    FROM dim_session s LEFT JOIN reported_hosts m USING (machine_key)
), /* projected pricing */ usage_rows AS MATERIALIZED (
    /* step usage begin */
    SELECT f.dt, epoch_ms(epoch_ms(f.ts)) AS ts, false AS is_turn, s.harness_key, f.model_key,
           f.exact_usd AS exact, coalesce(f.exact_usd, f.proxy_usd) AS usd,
           f.input_tokens + f.output_tokens + f.cache_read_tokens + f.cache_write_5m_tokens
               + f.cache_write_1h_tokens AS tokens, 1::BIGINT AS row_count,
           CASE WHEN f.dt = route_dt AND s.harness_key IN ('codex', 'claude')
                THEN split_part(f.step_uid, '/', -1) END AS response_id,
           s.session_uid, f.repo_key,
           NULL::VARCHAR AS thread_id, coalesce(f.cache_unknown, false) AS cache_unknown,
           true AS executed, f.prompt_size_tokens AS prompt,
           f.input_tokens AS inputs, f.output_tokens AS outputs, f.cache_read_tokens AS reads,
           f.cache_write_5m_tokens AS writes_5m, f.cache_write_1h_tokens AS writes_1h
    FROM v_step_cost f JOIN spend_sessions s USING (session_uid)
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
      AND (route_dt IS NULL OR s.harness_key IN ('codex', 'claude'))
      AND f.dt BETWEEN from_dt AND to_dt AND (dates IS NULL OR list_contains(dates, f.dt))
    /* step usage end */
    UNION ALL
    SELECT t.dt, epoch_ms(epoch_ms(t.started_at)), true, 'antigravity',
           coalesce(t.executed_model, t.selected_model, 'unknown'), NULL, t.usd_est,
           greatest(0, coalesce(t.input_tokens, 0) - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0))
               + coalesce(t.output_tokens, 0) + coalesce(t.cached_input_tokens, 0) + coalesce(t.cache_creation_tokens, 0), 1,
           NULL, s.session_uid, s.repo_key,
           t.thread_id, false, t.executed_model IS NOT NULL, 0,
           greatest(0, coalesce(t.input_tokens, 0) - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0)) AS inputs,
           coalesce(t.output_tokens, 0) AS outputs, coalesce(t.cached_input_tokens, 0) AS reads, 0, 0
    FROM v_turn_cost t JOIN spend_sessions s USING (session_uid)
    WHERE route_dt IS NULL AND s.harness_key = 'antigravity'
      AND t.dt BETWEEN from_dt AND to_dt AND (dates IS NULL OR list_contains(dates, t.dt))
), scope_keys AS (
    -- Join identity dimensions after deduplicating usage keys.
    SELECT k.*, s.machine_key, s.unique_hostname, s.hostname, s.harness_key, s.native_session_id
    FROM (SELECT DISTINCT session_uid, repo_key, thread_id FROM usage_rows WHERE route_dt IS NULL) k
    JOIN spend_sessions s USING (session_uid)
), threads AS (
    SELECT th.machine_key, th.thread_id, th.updated_at,
           coalesce(th.root_thread_id, th.thread_id) AS scope_thread_id,
           coalesce(nullif(root.workspace_root, ''), nullif(th.workspace_root, '')) AS root_workspace,
           coalesce(CASE WHEN th.repo_key <> 'unknown' THEN th.repo_key END, root.repo_key) AS repo_key
    FROM dim_t3_thread th
    LEFT JOIN dim_t3_thread root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
    WHERE route_dt IS NULL
), step_link_keys AS (
    SELECT DISTINCT unique_hostname AS host, native_session_id FROM scope_keys
    WHERE unique_hostname IS NOT NULL AND thread_id IS NULL AND harness_key IN ('codex', 'claude')
), scope_threads AS (
    SELECT k.host, r.native_session_id, r.provider, th.scope_thread_id, th.root_workspace, th.repo_key
    FROM fact_t3_run r JOIN threads th ON th.machine_key = r.machine_key AND th.thread_id = r.thread_id
    JOIN step_link_keys k ON k.host = lower(r.machine_key) AND k.native_session_id = r.native_session_id
    WHERE r.provider IN ('codex', 'claude')
    QUALIFY row_number() OVER (
        PARTITION BY k.host, r.provider, r.native_session_id
        ORDER BY r.completed_at DESC NULLS LAST, r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), turn_threads AS (
    SELECT lower(th.machine_key) AS host, th.thread_id, th.repo_key,
           th.root_workspace, th.scope_thread_id
    FROM threads th
    SEMI JOIN scope_keys k ON k.unique_hostname = lower(th.machine_key)
        AND k.thread_id = th.thread_id
    QUALIFY row_number() OVER (
        PARTITION BY lower(th.machine_key), th.thread_id ORDER BY th.updated_at DESC, th.machine_key
    ) = 1
), scopes AS (
    SELECT k.session_uid, k.repo_key, k.thread_id,
        coalesce(tt.root_workspace, sn.root_workspace) AS scope_workspace,
        struct_pack(host := k.hostname, workspace := scope_workspace,
            repo := coalesce(nullif(nullif(lower(trim(k.repo_key)), 'unknown'), ''),
                             nullif(nullif(lower(trim(tt.repo_key)), 'unknown'), ''),
                             nullif(nullif(lower(trim(sn.repo_key)), 'unknown'), '')),
            thread_id := coalesce(tt.scope_thread_id, sn.scope_thread_id),
            native := CASE WHEN scope_workspace IS NULL AND nullif(k.native_session_id, '') IS NOT NULL
                           THEN [k.machine_key, k.harness_key, k.native_session_id] END
        ) AS scope
    FROM scope_keys k
    LEFT JOIN turn_threads tt ON tt.host = k.unique_hostname AND tt.thread_id = k.thread_id
    LEFT JOIN scope_threads sn ON sn.host = k.unique_hostname AND sn.provider = k.harness_key
        AND sn.native_session_id = CASE WHEN k.thread_id IS NULL THEN k.native_session_id END
), digest_rates(model, input_rate, read_rate, write5_rate, write1_rate, output_rate) AS (
    VALUES ('claude-haiku-5-5', .10, .01, .125, .20, .50),
           ('claude-haiku-5-5>100000', .50, .05, .625, 1, 2.50),
           ('claude-opus-5-5', 4, .20, 5, 8, 20), ('claude-sonnet-5-5', 2, .10, 2.50, 4, 10),
           ('gpt-5.6-terra', 2, .20, 0, 0, 12), ('gpt-6-luna', .10, .01, 0, 0, .50),
           ('gpt-6.1-sol', 2, .10, 0, 0, 10), ('gpt-6.1-terra', 1, .05, 0, 0, 5),
           ('gpt-6.2-sol', 2, .10, 0, 0, 10), ('gpt-6.2-astra', 8, .40, 0, 0, 40),
           ('gemini-4-neon', 3, .15, 0, 0, 15), ('gemini-4-hydrogen', 1.50, .075, 0, 0, 7.50),
           ('gemini-4-argon-promo', 2, .10, 0, 0, 10), ('gemini-4-argon', 4, .20, 0, 0, 20)
), model_names AS (
    SELECT model_key,
           regexp_replace(model_key, '^(onsager/codex/|onsager/auto/|group/auto-|codex/)', '') AS stripped,
           regexp_full_match(stripped, '[A-Za-z0-9_][A-Za-z0-9_.:-]*') OR model_key = '<synthetic>' AS valid,
           IF(valid, model_key, 'unknown') AS model,
           IF(valid, stripped, 'unknown') AS native_model
    FROM (SELECT DISTINCT model_key FROM usage_rows)
), model_catalog AS (
    SELECT model_key, model, native_model, starts_with(model, 'onsager/codex/') AS gateway,
           regexp_matches(native_model, '^(gpt-|o1|o3|o4)') AS is_openai_family,
           starts_with(native_model, 'gpt-') AS is_gpt,
           starts_with(model, 'group/auto-') OR starts_with(model, 'onsager/auto/') AS is_alias,
           starts_with(model, 'onsager/') AS is_onsager,
           starts_with(model, 'gpt-') AS is_bare_gpt
    FROM model_names
), spend_labels AS (
    SELECT p.*, s.native_session_id, l.scope, epoch_ms(ts) AS ms, mc.* EXCLUDE (model_key)
    FROM usage_rows p JOIN spend_sessions s USING (session_uid)
    LEFT JOIN scopes l
      ON p.session_uid = l.session_uid AND p.repo_key IS NOT DISTINCT FROM l.repo_key
      AND p.thread_id IS NOT DISTINCT FROM l.thread_id
    LEFT JOIN model_catalog mc ON p.model_key IS NOT DISTINCT FROM mc.model_key
), estimates AS (
    SELECT p.*,
        IF(prompt > 272000 AND is_gpt, 2, 1) AS input_factor,
        IF(input_factor = 2, 1.5, 1) AS output_factor,
        outputs * output_rate * output_factor / 1000000.0 AS output_cost,
        inputs * input_rate * input_factor / 1000000.0 + output_cost AS high,
        inputs * read_rate * input_factor / 1000000.0 + output_cost AS low,
        CASE WHEN NOT cache_unknown THEN usd END AS ascribed,
        CASE WHEN NOT cache_unknown THEN high + (reads * read_rate * input_factor
                + writes_5m * write5_rate + writes_1h * write1_rate) / 1000000.0
             ELSE (high + low) / 2 END AS fallback,
        CASE WHEN tokens > 0 AND (NOT gateway OR is_openai_family)
             THEN coalesce(ascribed, fallback) ELSE ascribed END AS estimate,
        CASE WHEN estimate IS NULL THEN 'unpriced'
             WHEN cache_unknown THEN 'range'
             WHEN ascribed IS NULL OR gateway OR (is_turn AND NOT executed) THEN 'proxy:' || native_model
             ELSE 'exact' END AS method,
        CASE WHEN is_turn THEN 'antigravity_unpriced'
             WHEN cache_unknown THEN 'cache_unknown'
             WHEN native_model = 'claude-haiku-5-5' AND prompt > 100000 THEN 'haiku_long_context'
             WHEN is_alias THEN 'alias'
             WHEN is_onsager OR (harness_key = 'claude' AND is_bare_gpt)
                  THEN 'unmatched_gateway_id' ELSE 'missing_rate' END AS cause,
        CASE WHEN method = 'range' THEN (high - low) / 2 ELSE 0.0 END AS spread
    FROM spend_labels p LEFT JOIN digest_rates r ON r.model =
        CASE WHEN native_model = 'gemini-4-argon' AND dt <= '2026-11-30' THEN 'gemini-4-argon-promo'
             WHEN native_model = 'claude-haiku-5-5' AND prompt > 100000 THEN native_model || '>100000'
             ELSE native_model END
)
SELECT dt, ts, is_turn, harness_key, model_key, exact, usd, tokens, row_count, response_id, native_session_id,
       repo_key, thread_id, cache_unknown, executed, prompt,
       inputs, outputs, reads, writes_5m, writes_1h, ms,
       model, native_model, gateway, input_factor,
       output_factor, output_cost, high, low, ascribed, fallback, estimate, method, cause, spread, scope
FROM estimates
)
