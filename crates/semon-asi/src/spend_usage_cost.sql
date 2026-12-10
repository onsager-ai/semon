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
           f.cache_write_5m_tokens AS writes_5m, f.cache_write_1h_tokens AS writes_1h,
           f.split_unknown, f.web_search_requests, f.cache_rates, f.cache_observed_usd, f.cache_digest_eligible
    FROM v_step_cost f JOIN spend_sessions s USING (session_uid)
    WHERE f.model_key IS DISTINCT FROM '<synthetic>' AND f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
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
           coalesce(t.output_tokens, 0) AS outputs, coalesce(t.cached_input_tokens, 0) AS reads, 0, 0, false, 0, NULL, NULL, false
    FROM v_turn_cost t JOIN spend_sessions s USING (session_uid)
    WHERE route_dt IS NULL AND s.harness_key = 'antigravity'
      AND coalesce(t.executed_model, t.selected_model) IS DISTINCT FROM '<synthetic>'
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
    SELECT k.host, r.native_session_id,
           IF(r.provider = 'claudeAgent', 'claude', r.provider) AS provider,
           th.scope_thread_id, th.root_workspace, th.repo_key
    FROM fact_t3_run r JOIN threads th ON th.machine_key = r.machine_key AND th.thread_id = r.thread_id
    JOIN step_link_keys k ON k.host = lower(r.machine_key) AND k.native_session_id = r.native_session_id
    WHERE r.provider IN ('codex', 'claude', 'claudeAgent')
    QUALIFY row_number() OVER (
        PARTITION BY k.host, IF(r.provider = 'claudeAgent', 'claude', r.provider), r.native_session_id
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
), /* spend estimates */
, cache_pricing_input AS (
    SELECT *, native_model AS cache_model, prompt AS min_prompt, prompt AS max_prompt,
           inputs AS input_tokens, outputs AS output_tokens, reads AS cache_read_tokens,
           writes_5m AS cache_write_5m_tokens, writes_1h AS cache_write_1h_tokens
    FROM estimates
)
/* cache valuation */
, spend_details AS (
    SELECT * REPLACE (
        CASE WHEN cache_unknown AND (NOT gateway OR is_openai_family)
             THEN cache_low END AS low,
        CASE WHEN cache_unknown AND (NOT gateway OR is_openai_family)
             THEN cache_high END AS high
    ),
        CASE WHEN cache_estimated_usd IS NOT NULL THEN 'cache_estimated:' || cache_estimate_donor
             WHEN cache_unknown AND (NOT gateway OR is_openai_family)
                  AND cache_low IS NOT NULL THEN 'range'
             WHEN estimate IS NULL THEN 'unpriced'
             WHEN ascribed IS NULL OR gateway OR (starts_with(model, 'group/auto-') OR starts_with(model, 'onsager/auto/')) OR (is_turn AND NOT executed) THEN 'proxy:' || native_model
             ELSE 'exact' END AS method,
        CASE WHEN is_turn THEN 'antigravity_unpriced'
             WHEN cache_unknown THEN 'cache_unknown'
             WHEN native_model = 'claude-haiku-5-5' AND prompt > 100000 THEN 'haiku_long_context'
             WHEN (starts_with(model, 'group/auto-') OR starts_with(model, 'onsager/auto/')) THEN 'alias'
             WHEN starts_with(model, 'onsager/') OR (harness_key = 'claude' AND starts_with(model, 'gpt-'))
                  THEN 'unmatched_gateway_id' ELSE 'missing_rate' END AS cause
    FROM digest_bands
)
SELECT dt, ts, is_turn, harness_key, model_key, exact, usd, tokens, row_count, response_id, native_session_id,
       repo_key, thread_id, cache_unknown, executed, prompt,
       inputs, outputs, reads, writes_5m, writes_1h, ms,
       model, native_model, gateway, input_factor,
       output_factor, output_cost, high, low, ascribed, fallback, estimate, method, cause, scope, cache_estimated_usd
FROM spend_details
)
