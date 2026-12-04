-- One statement pins pricing, T3 evidence and usage to the same snapshot.
WITH args AS (
    SELECT epoch_ms(CAST(? AS BIGINT)) AS now_utc, ? AS hosts, ? AS lanes,
           CAST(? AS BOOLEAN) AS spend, TRY_CAST(? AS TIMESTAMPTZ) AS quota_observed
), bounds AS (
    SELECT *, date_trunc('day', now_utc) AS today FROM args
), sessions AS (
    SELECT s.*, lower(coalesce(
        json_extract_string(CAST(hosts AS VARCHAR), concat('/', s.machine_key)),
        m.display_name, s.machine_key
    )) AS host
    FROM dim_session s LEFT JOIN dim_machine m ON m.machine_key = s.machine_key CROSS JOIN bounds
), step_threads AS (
    SELECT lower(r.machine_key) AS host, r.native_session_id,
           coalesce(root.workspace_root, th.workspace_root) AS workspace_root,
           coalesce(CASE WHEN th.repo_key <> 'unknown' THEN th.repo_key END, root.repo_key) AS repo_key
    FROM fact_t3_run r
    JOIN dim_t3_thread th ON th.machine_key = r.machine_key AND th.thread_id = r.thread_id
    LEFT JOIN dim_t3_thread root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
    WHERE r.provider = 'codex' AND r.native_session_id IS NOT NULL AND (SELECT spend FROM bounds)
    QUALIFY row_number() OVER (
        PARTITION BY lower(r.machine_key), r.native_session_id
        ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), turn_threads AS (
    SELECT lower(th.machine_key) AS host, th.thread_id,
           coalesce(root.workspace_root, th.workspace_root) AS workspace_root,
           coalesce(CASE WHEN th.repo_key <> 'unknown' THEN th.repo_key END, root.repo_key) AS repo_key
    FROM dim_t3_thread th
    LEFT JOIN dim_t3_thread root ON root.machine_key = th.machine_key AND root.thread_id = th.root_thread_id
    WHERE (SELECT spend FROM bounds)
    QUALIFY row_number() OVER (
        PARTITION BY lower(th.machine_key), th.thread_id ORDER BY th.updated_at DESC, th.machine_key
    ) = 1
), usage AS (
    SELECT f.step_uid AS id, s.session_uid, s.host, s.harness_key,
           CASE WHEN s.harness_key = 'claude' AND f.cache_unknown THEN 'kiro' ELSE s.harness_key END AS provider,
           false AS is_turn, epoch_ms(epoch_ms(f.ts)) AS ts, f.model_key,
           coalesce(CASE WHEN f.repo_key <> 'unknown' THEN f.repo_key END, th.repo_key, f.repo_key) AS repo_key,
           th.workspace_root,
           f.usd_est, f.price_version, f.cache_unknown, f.prompt_size_tokens, f.speed, f.service_tier,
           f.input_tokens, f.output_tokens, f.cache_read_tokens, f.cache_write_5m_tokens,
           f.cache_write_1h_tokens, f.web_search_requests
    FROM fact_step f JOIN sessions s ON s.session_uid = f.session_uid
    LEFT JOIN step_threads th ON s.harness_key = 'codex'
        AND th.host = s.host AND th.native_session_id = s.native_session_id
    WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
    UNION ALL
    SELECT t.turn_uid, s.session_uid, s.host, s.harness_key, 'antigravity', true,
           epoch_ms(epoch_ms(t.started_at)), coalesce(t.executed_model, t.selected_model, 'unknown'),
           coalesce(CASE WHEN s.repo_key <> 'unknown' THEN s.repo_key END, th.repo_key, s.repo_key),
           th.workspace_root,
           t.usd_est, NULL, false, coalesce(t.input_tokens, 0), NULL, NULL,
           greatest(0, t.input_tokens - coalesce(t.cached_input_tokens, 0) - coalesce(t.cache_creation_tokens, 0)),
           t.output_tokens, coalesce(t.cached_input_tokens, 0), coalesce(t.cache_creation_tokens, 0), 0, 0
    FROM fact_turn t JOIN sessions s ON s.session_uid = t.session_uid
    LEFT JOIN turn_threads th ON th.host = s.host AND th.thread_id = t.thread_id
    WHERE s.harness_key = 'antigravity' AND t.run_id IS NOT NULL
), period_usage AS (
    SELECT u.*, coalesce(input_tokens, 0) + coalesce(output_tokens, 0) + cache_read_tokens
               + cache_write_5m_tokens + cache_write_1h_tokens AS tokens,
           CASE WHEN starts_with(model_key, 'onsager/codex/') THEN substring(model_key, 15)
                WHEN starts_with(model_key, 'onsager/auto/') THEN substring(model_key, 14)
                WHEN starts_with(model_key, 'group/auto-') THEN substring(model_key, 12)
                WHEN starts_with(model_key, 'codex/') THEN substring(model_key, 7)
                ELSE model_key END AS base_model
    FROM usage u CROSS JOIN bounds
    WHERE ts <= now_utc AND ts >= CASE WHEN spend THEN today - INTERVAL '89 days'
                                       ELSE now_utc - INTERVAL '24 hours' END
), kinds AS (
    SELECT kind FROM (VALUES ('input'), ('output'), ('cache_read'), ('cache_write_5m'),
                             ('cache_write_1h'), ('web_search_request')) AS k(kind)
), quantities AS (
    SELECT u.*, k.kind,
           CASE k.kind WHEN 'input' THEN CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE input_tokens END
                       WHEN 'output' THEN output_tokens
                       WHEN 'cache_read' THEN cache_read_tokens + CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE 0 END
                       WHEN 'cache_write_5m' THEN cache_write_5m_tokens
                       WHEN 'cache_write_1h' THEN cache_write_1h_tokens
                       WHEN 'web_search_request' THEN web_search_requests END AS quantity
    FROM period_usage u CROSS JOIN kinds k
    WHERE u.usd_est IS NULL AND u.input_tokens IS NOT NULL AND u.output_tokens IS NOT NULL
), rate_models AS (
    SELECT q.*, CASE WHEN m.exact_model THEN q.model_key ELSE q.base_model END AS rate_model
    FROM quantities q CROSS JOIN (VALUES (true), (false)) AS m(exact_model)
    WHERE q.quantity > 0 AND (m.exact_model OR q.model_key <> q.base_model)
), rate_components AS (
    SELECT q.id, q.is_turn, q.quantity *
        CASE WHEN p.unit = 'mtok' THEN p.usd_per_unit / 1000000.0 ELSE p.usd_per_unit END AS usd
    FROM rate_models q
    LEFT JOIN dim_price p ON p.model = q.rate_model
        AND p.rate_kind = q.kind
        AND p.unit = CASE WHEN q.kind = 'web_search_request' THEN 'request' ELSE 'mtok' END
        AND (p.speed IS NULL OR p.speed = q.speed)
        AND (p.service_tier IS NULL OR p.service_tier = q.service_tier)
        AND (p.threshold_tokens IS NULL OR q.prompt_size_tokens > p.threshold_tokens)
        AND epoch_ms(p.valid_from) <= epoch_ms(q.ts)
        AND (p.valid_to IS NULL OR epoch_ms(p.valid_to) > epoch_ms(q.ts))
    QUALIFY row_number() OVER (
        PARTITION BY q.is_turn, q.id, q.kind
        ORDER BY (p.model = q.model_key) DESC NULLS LAST,
                 (p.price_version = q.price_version) DESC NULLS LAST,
                 (p.speed IS NOT NULL) DESC, (p.service_tier IS NOT NULL) DESC,
                 p.threshold_tokens DESC NULLS LAST, p.valid_from DESC, p.learned_at DESC,
                 p.provider, p.price_version
    ) = 1
), fallback_cost AS (
    SELECT id, is_turn, CASE WHEN count(usd) = count(*) THEN sum(usd) END AS usd
    FROM rate_components GROUP BY id, is_turn
), priced AS (
    SELECT u.*, coalesce(u.usd_est, f.usd) AS usd,
           CASE WHEN NOT u.is_turn AND NOT u.cache_unknown AND u.model_key NOT LIKE 'onsager/codex/%'
                THEN u.usd_est END AS exact
    FROM period_usage u LEFT JOIN fallback_cost f ON f.id = u.id AND f.is_turn = u.is_turn
), latest AS (
    SELECT max(ts) AS last_activity, max(ts) FILTER (WHERE NOT is_turn) AS last_step,
           max(ts) FILTER (WHERE is_turn) AS last_turn
    FROM usage CROSS JOIN bounds WHERE ts <= now_utc
), periods AS (
    SELECT 'today' AS period, today AS from_ts, now_utc AS to_ts FROM bounds
    UNION ALL SELECT '24h', now_utc - INTERVAL '24 hours', now_utc FROM bounds
    UNION ALL SELECT '7d', now_utc - INTERVAL '7 days', now_utc FROM bounds WHERE spend
    UNION ALL SELECT '30d', now_utc - INTERVAL '30 days', now_utc FROM bounds WHERE spend
    UNION ALL SELECT 'same_time_yesterday', today - INTERVAL '1 day', now_utc - INTERVAL '1 day' FROM bounds WHERE spend
    UNION ALL SELECT 'prev_7d', today - INTERVAL '7 days', today - INTERVAL '1 millisecond' FROM bounds WHERE spend
), attributed AS (
    SELECT p.*, CASE WHEN spend AND p.ts >= today THEN coalesce(
             CASE WHEN p.workspace_root IS NOT NULL THEN json_extract_string(CAST(lanes AS VARCHAR),
                 concat('/projects/', replace(replace(p.host, '~', '~0'), '/', '~1'), ':',
                     replace(replace(p.workspace_root, '~', '~0'), '/', '~1'))) END,
             json_extract_string(CAST(lanes AS VARCHAR), concat('/repos/', replace(replace(p.repo_key, '~', '~0'), '/', '~1'))),
             json_extract_string(CAST(lanes AS VARCHAR), concat('/repos/', replace(split_part(p.repo_key, '/', -1), '~', '~0'))),
             'unattributed'
           ) END AS lane
    FROM priced p CROSS JOIN bounds
), report_groups AS (
    SELECT 'period' AS section, w.period AS label, NULL AS model, p.*
    FROM periods w LEFT JOIN attributed p ON p.ts BETWEEN w.from_ts AND w.to_ts
    UNION ALL
    SELECT 'hourly_48h', strftime(p.ts, '%Y-%m-%dT%H'), NULL, p.*
    FROM attributed p CROSS JOIN bounds WHERE spend AND p.ts >= date_trunc('hour', now_utc) - INTERVAL '47 hours'
    UNION ALL
    SELECT 'daily_90d', strftime(p.ts, '%Y-%m-%d'), NULL, p.*
    FROM attributed p CROSS JOIN bounds WHERE spend
    UNION ALL
    SELECT 'by_lane', lane, NULL, p.* FROM attributed p WHERE lane IS NOT NULL
    UNION ALL
    SELECT 'by_harness_model', harness_key, model_key, p.* FROM attributed p WHERE lane IS NOT NULL
), costs AS (
    SELECT section, label, model,
           coalesce(sum(exact), 0.0) AS exact_usd,
           coalesce(sum(usd) FILTER (WHERE NOT is_turn), 0.0) AS metered_exact_plus_proxy_usd,
           coalesce(sum(usd) FILTER (WHERE is_turn), 0.0) AS antigravity_list_usd,
           coalesce(sum(usd), 0.0) AS exact_plus_proxy_usd,
           coalesce(sum(tokens), 0) AS total_tokens,
           coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0) AS unpriced_tokens,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NOT NULL) AS priced_steps,
           count(*) FILTER (WHERE NOT is_turn AND usd IS NULL) AS unpriced_steps
    FROM report_groups GROUP BY section, label, model
), quota AS (
    SELECT count(*) FILTER (WHERE p.ts > l.last_turn - INTERVAL '5 hours') AS burn_proxy_5h_turns,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts > l.last_turn - INTERVAL '5 hours'), 0) AS burn_proxy_5h_tokens,
           coalesce(sum(p.tokens) FILTER (WHERE p.ts > l.last_turn - INTERVAL '7 days'), 0) AS burn_proxy_7d_tokens,
           strftime(l.last_turn, '%Y-%m-%dT%H:%M:%S.%gZ') AS burn_proxy_as_of_utc,
           quota_observed IS NOT NULL AS cache_valid,
           coalesce(epoch_ms(now_utc) - epoch_ms(quota_observed) > 3600000, false) AS stale
    FROM bounds CROSS JOIN latest l LEFT JOIN priced p ON p.is_turn
    WHERE spend GROUP BY l.last_turn, now_utc, quota_observed
), freshness AS (
    SELECT strftime(now_utc, '%Y-%m-%dT%H:%M:%S.%gZ') AS generated_at_utc,
           strftime(today, '%Y-%m-%d') AS date_utc,
           strftime(last_activity, '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_activity_utc,
           strftime(last_step, '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_step_utc,
           strftime(last_turn, '%Y-%m-%dT%H:%M:%S.%gZ') AS latest_turn_utc,
           CASE WHEN now_utc >= today + INTERVAL '10 minutes'
                THEN least(1.0, (epoch_ms(now_utc) - epoch_ms(today)) / 86400000.0)
           END AS elapsed_day_fraction
    FROM latest CROSS JOIN bounds
)
