-- Spend attribution and the digest rate snapshot from scripts/pricing/digest_cost_readout.py.
CREATE MACRO spend_usage_cost(from_dt, to_dt, dates, hosts, lanes, route_dt) AS TABLE (
WITH /* projected usage */ reported_hosts AS (
    SELECT machine_key, display_name, lower(json_extract_string(hosts, concat('/', machine_key))) AS hostname,
           count(*) OVER (PARTITION BY hostname) AS hostname_count
    FROM dim_machine
), spend_sessions AS (
    SELECT s.session_uid, s.native_session_id, s.harness_key, s.repo_key, s.machine_key, hostname,
           CASE WHEN hostname_count = 1 THEN hostname END AS unique_hostname,
           CASE WHEN json_extract_string(lanes, '$.source') = 'peers'
                THEN unique_hostname
                ELSE lower(coalesce(hostname, m.display_name, s.machine_key))
           END AS host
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
), lane_links AS (
    -- Join the dimensions after deduplicating usage keys, so host and native
    -- identity strings do not travel through pricing on every step.
    SELECT k.*, s.host, s.machine_key, s.unique_hostname, s.hostname,
           CASE WHEN s.harness_key = 'codex' THEN s.native_session_id END AS native_id,
           s.harness_key, s.native_session_id
    FROM (SELECT DISTINCT session_uid, repo_key, thread_id FROM usage_rows) k
    JOIN spend_sessions s USING (session_uid)
), threads AS (
    SELECT th.machine_key, th.thread_id, th.updated_at,
           coalesce(th.root_thread_id, th.thread_id) AS scope_thread_id,
           coalesce(nullif(root.workspace_root, ''), nullif(th.workspace_root, '')) AS root_workspace,
           coalesce(root.workspace_root, th.workspace_root) AS workspace_root,
           coalesce(CASE WHEN th.repo_key <> 'unknown' THEN th.repo_key END, root.repo_key) AS repo_key
    FROM dim_t3_thread th
    LEFT JOIN dim_t3_thread root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
    WHERE route_dt IS NULL
), step_link_keys AS (
    SELECT host, native_id AS native_session_id FROM lane_links WHERE native_id IS NOT NULL
    UNION
    SELECT unique_hostname, native_session_id FROM lane_links
    WHERE unique_hostname IS NOT NULL AND harness_key IN ('codex', 'claude')
), step_threads AS (
    -- Legacy lanes use the latest run regardless of provider. Scope matching
    -- requires the native provider and a unique observed hostname.
    SELECT host, native_session_id,
           arg_min(link, run_order) AS lane_thread,
           arg_min(link, run_order) FILTER (WHERE provider = 'codex') AS codex,
           arg_min(link, run_order) FILTER (WHERE provider = 'claude') AS claude
    FROM (
        SELECT lower(r.machine_key) AS host, r.native_session_id, r.provider,
               struct_pack(thread_id := th.scope_thread_id, root_workspace := th.root_workspace,
                           workspace_root := th.workspace_root, repo_key := th.repo_key) AS link,
               create_sort_key(r.completed_at, 'DESC NULLS LAST', r.requested_at, 'DESC NULLS LAST',
                               r.machine_key, 'ASC NULLS LAST', r.run_id, 'ASC NULLS LAST') AS run_order
        FROM fact_t3_run r JOIN threads th ON th.machine_key = r.machine_key AND th.thread_id = r.thread_id
        SEMI JOIN step_link_keys k ON k.host = lower(r.machine_key) AND k.native_session_id = r.native_session_id
    ) linked
    GROUP BY host, native_session_id
), turn_threads AS (
    SELECT lower(th.machine_key) AS host, th.thread_id, th.workspace_root, th.repo_key,
           th.root_workspace, th.scope_thread_id
    FROM threads th
    SEMI JOIN lane_links l ON l.host = lower(th.machine_key)
        AND l.thread_id = th.thread_id
    QUALIFY row_number() OVER (
        PARTITION BY lower(th.machine_key), th.thread_id ORDER BY th.updated_at DESC, th.machine_key
    ) = 1
), project_hosts AS (
    SELECT DISTINCT split_part(project, ':', 1) AS hostname
    FROM unnest(json_keys(lanes, '$.projects')) AS p(project)
), attributed_lanes AS (
    SELECT l.*, lower(coalesce(nullif(l.repo_key, 'unknown'), st.lane_thread.repo_key, tt.repo_key, l.repo_key)) AS repo,
        coalesce(st.lane_thread.workspace_root, tt.workspace_root) AS t3_workspace,
        coalesce(
        json_extract_string(lanes, concat('/projects/', replace(replace(l.host || ':' ||
             t3_workspace, '~','~0'), '/','~1'))),
        json_extract_string(lanes, concat('/repos/', replace(replace(repo, '~','~0'), '/','~1'))),
        json_extract_string(lanes, concat('/repos/', replace(split_part(repo, '/', -1), '~','~0'))),
        'unattributed') AS lane,
        CASE WHEN t3_workspace IS NULL AND ph.hostname IS NOT NULL
              AND l.thread_id IS NULL AND l.harness_key IN ('claude', 'codex')
              AND l.native_session_id IS NOT NULL
              AND (repo = 'unknown' OR (lane = 'unattributed' AND json_extract_string(lanes, '$.source') = 'peers'))
             THEN struct_pack(machine_key := l.machine_key, unique_hostname := l.unique_hostname,
                              harness_key := l.harness_key, native_session_id := l.native_session_id)
        END AS native_workspace,
        CASE l.harness_key WHEN 'codex' THEN sn.codex WHEN 'claude' THEN sn.claude END AS native_thread,
        coalesce(CASE WHEN l.unique_hostname IS NOT NULL THEN tt.root_workspace END,
                 struct_extract(native_thread, 'root_workspace')) AS scope_workspace,
        struct_pack(host := l.hostname, workspace := scope_workspace,
            repo := coalesce(nullif(nullif(lower(trim(l.repo_key)), 'unknown'), ''),
                             CASE WHEN l.unique_hostname IS NOT NULL
                                  THEN nullif(nullif(lower(trim(tt.repo_key)), 'unknown'), '') END,
                             nullif(nullif(lower(trim(struct_extract(native_thread, 'repo_key'))), 'unknown'), '')),
            thread_id := coalesce(CASE WHEN l.unique_hostname IS NOT NULL THEN tt.scope_thread_id END, struct_extract(native_thread, 'thread_id')),
            native := CASE WHEN (scope_workspace IS NULL OR native_workspace IS NOT NULL)
                               AND nullif(l.native_session_id, '') IS NOT NULL
                           THEN [l.machine_key, l.harness_key, l.native_session_id] END
        ) AS scope
    FROM lane_links l
    LEFT JOIN step_threads st ON st.host = l.host AND st.native_session_id = l.native_id
    LEFT JOIN turn_threads tt ON tt.host = l.host AND tt.thread_id = l.thread_id
    LEFT JOIN step_threads sn ON sn.host = l.unique_hostname
        AND sn.native_session_id = CASE WHEN l.thread_id IS NULL THEN l.native_session_id END
        AND l.harness_key IN ('codex', 'claude')
    LEFT JOIN project_hosts ph ON ph.hostname = l.unique_hostname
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
    SELECT p.*, l.native_session_id, l.host, l.machine_key, l.unique_hostname,
           l.lane, l.native_workspace, l.scope, epoch_ms(ts) AS ms, mc.* EXCLUDE (model_key)
    FROM usage_rows p LEFT JOIN attributed_lanes l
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
       host, machine_key, repo_key, unique_hostname, thread_id, cache_unknown, executed, prompt,
       inputs, outputs, reads, writes_5m, writes_1h, lane, native_workspace, ms,
       model, native_model, gateway, input_factor,
       output_factor, output_cost, high, low, ascribed, fallback, estimate, method, cause, spread, scope
FROM estimates
)
