//! Read-time pricing view bodies for the partitioned store.

#[cfg(feature = "query-engine")]
#[doc(hidden)]
pub use duckdb::{Connection, Error as DuckdbError, Row as DuckdbRow, params};

/// One wide row per model and uniform catalog interval.
pub const V_PRICE_WIDE_SQL: &str = r#"
SELECT provider, model, model_alias, is_proxy, service_tier, valid_from, valid_to,
    max(price_version) AS price_version,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier IS NULL AND rate_kind = 'input' AND rate_status = 'available') AS std_input,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier IS NULL AND rate_kind = 'output' AND rate_status = 'available') AS std_output,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier IS NULL AND rate_kind = 'cache_read' AND rate_status = 'available') AS std_cache_read,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier IS NULL AND rate_kind = 'cache_write_5m' AND rate_status = 'available') AS std_cache_write_5m,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier IS NULL AND rate_kind = 'cache_write_1h' AND rate_status = 'available') AS std_cache_write_1h,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier = 'long_context' AND rate_kind = 'input' AND rate_status = 'available') AS std_long_input,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier = 'long_context' AND rate_kind = 'output' AND rate_status = 'available') AS std_long_output,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier = 'long_context' AND rate_kind = 'cache_read' AND rate_status = 'available') AS std_long_cache_read,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier = 'long_context' AND rate_kind = 'cache_write_5m' AND rate_status = 'available') AS std_long_cache_write_5m,
    max(usd_per_unit) FILTER (WHERE speed IS NULL AND tier = 'long_context' AND rate_kind = 'cache_write_1h' AND rate_status = 'available') AS std_long_cache_write_1h,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier IS NULL AND rate_kind = 'input' AND rate_status = 'available') AS fast_input,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier IS NULL AND rate_kind = 'output' AND rate_status = 'available') AS fast_output,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier IS NULL AND rate_kind = 'cache_read' AND rate_status = 'available') AS fast_cache_read,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier IS NULL AND rate_kind = 'cache_write_5m' AND rate_status = 'available') AS fast_cache_write_5m,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier IS NULL AND rate_kind = 'cache_write_1h' AND rate_status = 'available') AS fast_cache_write_1h,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier = 'long_context' AND rate_kind = 'input' AND rate_status = 'available') AS fast_long_input,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier = 'long_context' AND rate_kind = 'output' AND rate_status = 'available') AS fast_long_output,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier = 'long_context' AND rate_kind = 'cache_read' AND rate_status = 'available') AS fast_long_cache_read,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier = 'long_context' AND rate_kind = 'cache_write_5m' AND rate_status = 'available') AS fast_long_cache_write_5m,
    max(usd_per_unit) FILTER (WHERE speed = 'fast' AND tier = 'long_context' AND rate_kind = 'cache_write_1h' AND rate_status = 'available') AS fast_long_cache_write_1h,
    max(threshold_tokens) FILTER (WHERE speed IS NULL) AS std_threshold,
    max(threshold_tokens) FILTER (WHERE speed = 'fast') AS fast_threshold,
    coalesce(bool_or(fast_mode <> 'standard'), false) AS has_fast,
    CASE WHEN bool_or(fast_mode = 'fast_rates') THEN 'fast_rates'
         WHEN bool_or(fast_mode = 'fast_multiplier') THEN 'fast_multiplier'
         ELSE 'standard' END AS fast_mode,
    max(fast_multiplier) AS fast_multiplier,
    coalesce(bool_or(rate_status = 'missing' AND tier = 'long_context' AND speed IS NULL), false) AS std_long_missing,
    coalesce(bool_or(rate_status = 'missing' AND tier = 'long_context' AND speed = 'fast'), false) AS fast_long_missing,
    max(usd_per_unit) FILTER (WHERE rate_kind = 'web_search_request' AND rate_status = 'available') AS r_web_search
FROM _asi_active_price
GROUP BY provider, model, model_alias, is_proxy, service_tier, valid_from, valid_to
"#;

// A common selector and component calculation serves both native fact grains.
macro_rules! selected_rate {
    ($kind:literal) => {
        concat!(
            r#"CASE WHEN ambiguous THEN NULL
                 WHEN speed = 'fast' AND fast_mode = 'fast_rates' THEN
                     CASE WHEN prompt_long THEN fast_long_"#,
            $kind,
            " ELSE fast_",
            $kind,
            r#" END
                 WHEN speed = 'fast' AND fast_mode = 'fast_multiplier' THEN fast_multiplier *
                     CASE WHEN prompt_long THEN std_long_"#,
            $kind,
            " ELSE std_",
            $kind,
            r#" END
                 WHEN speed = 'fast' THEN NULL
                 WHEN prompt_long THEN std_long_"#,
            $kind,
            " ELSE std_",
            $kind,
            " END AS r_",
            $kind,
            ",\n"
        )
    };
}

macro_rules! token_cost {
    ($quantity:literal, $rate:literal, $dollars:literal) => {
        concat!(
            "CASE WHEN ",
            $quantity,
            " = 0 THEN 0.0 WHEN isfinite(",
            $quantity,
            " * ",
            $rate,
            " / 1000000.0) THEN ",
            $quantity,
            " * ",
            $rate,
            " / 1000000.0 END AS ",
            $dollars,
            ",\n"
        )
    };
}

macro_rules! step_cost_sql {
    ($input:literal, $result:literal) => {
        concat!(
            "WITH usage_facts AS (", $input, r#"
), models AS (
    SELECT f.*,
        provider = 'google' OR starts_with(model_key, 'google/') AS google_step,
        starts_with(model_key, 'onsager/codex/') AS codex_gateway,
        (starts_with(model_key, 'onsager/codex/') OR starts_with(model_key, 'onsager/auto/')
            OR starts_with(model_key, 'group/auto-')) AS gateway,
        contains(model_key, '/') AS routed,
        CASE WHEN starts_with(model_key, 'google/') THEN substr(model_key, 8) ELSE model_key END AS google_id,
        CASE WHEN starts_with(model_key, 'group/auto-') THEN substr(model_key, 12)
             ELSE split_part(model_key, '/', -1) END AS native_id
    FROM usage_facts f
), candidates AS (
    SELECT f.*,
        p.price_version, p.provider AS rate_provider, p.has_fast, p.fast_mode, p.fast_multiplier, p.r_web_search, p.std_threshold, p.fast_threshold, p.std_long_missing, p.fast_long_missing,
        p.std_input, p.std_output, p.std_cache_read, p.std_cache_write_5m, p.std_cache_write_1h,
        p.std_long_input, p.std_long_output, p.std_long_cache_read, p.std_long_cache_write_5m, p.std_long_cache_write_1h,
        p.fast_input, p.fast_output, p.fast_cache_read, p.fast_cache_write_5m, p.fast_cache_write_1h,
        p.fast_long_input, p.fast_long_output, p.fast_long_cache_read, p.fast_long_cache_write_5m, p.fast_long_cache_write_1h,
        2 * CASE WHEN p.model = f.native_id THEN 1 WHEN p.model = f.model_alias THEN 2 ELSE 3 END
            + CASE WHEN p.service_tier IS NULL THEN 1 ELSE 0 END AS preference
    FROM models f
    LEFT JOIN v_price_wide p ON epoch_ms(p.valid_from) <= epoch_ms(f.as_of)
        AND (p.valid_to IS NULL OR epoch_ms(f.as_of) < epoch_ms(p.valid_to))
        AND (p.service_tier IS NULL OR p.service_tier = f.service_tier)
        AND CASE
            WHEN f.google_step THEN
                f.provider = 'google' AND f.service_tier = 'standard' AND f.speed IS NULL
                AND NOT f.split_unknown AND NOT f.cache_unknown
                AND p.provider = 'google' AND p.model = f.google_id AND p.service_tier = 'standard'
            WHEN f.codex_gateway THEN
                p.provider = 'proxy:openai' AND p.is_proxy
                AND NOT contains(substr(f.model_key, 15), '/') AND p.model = f.model_key
            ELSE
                p.provider <> 'google' AND NOT p.is_proxy
                AND (f.routed OR p.provider = f.provider)
                AND (p.model = f.native_id OR p.model = f.model_alias OR p.model_alias = f.model_alias)
            END
    QUALIFY preference = min(preference) OVER (PARTITION BY dt, session_uid, fact_id, p.provider)
), matched AS (
    -- Apply precedence within each provider before checking ambiguity across providers.
    SELECT *, count(rate_provider) OVER (PARTITION BY dt, session_uid, fact_id) > 1 AS ambiguous,
        prompt_size_tokens > CASE WHEN speed = 'fast' AND has_fast
                                 THEN coalesce(fast_threshold, std_threshold) ELSE std_threshold END AS prompt_long
    FROM candidates
    QUALIFY row_number() OVER (PARTITION BY dt, session_uid, fact_id ORDER BY rate_provider) = 1
), rates AS (
    SELECT *,
"#,
            selected_rate!("input"),
            selected_rate!("output"),
            selected_rate!("cache_read"),
            selected_rate!("cache_write_5m"),
            selected_rate!("cache_write_1h"),
            r#"
        CASE WHEN ambiguous THEN NULL ELSE r_web_search END AS r_web,
        coalesce(prompt_long AND
            CASE WHEN speed = 'fast' AND fast_mode = 'fast_rates' THEN fast_long_missing
                 WHEN speed = 'fast' AND NOT has_fast THEN false
                 ELSE std_long_missing END, false) AS long_missing,
        CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE input_tokens END AS fresh_tokens,
        cache_read_tokens + CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE 0 END AS cached_tokens
    FROM matched
), components AS (
    SELECT *,
"#,
            token_cost!("fresh_tokens", "r_input", "list_input"),
            token_cost!("cached_tokens", "r_cache_read", "list_read"),
            token_cost!("cache_write_5m_tokens", "r_cache_write_5m", "list_write_5m"),
            token_cost!("cache_write_1h_tokens", "r_cache_write_1h", "list_write_1h"),
            token_cost!("output_tokens", "r_output", "list_output"),
            r#"
        CASE WHEN web_search_requests = 0 THEN 0.0 ELSE web_search_requests * r_web END AS list_web,
        r_input IS NOT NULL OR r_cache_read IS NOT NULL OR r_cache_write_5m IS NOT NULL
            OR r_cache_write_1h IS NOT NULL OR r_output IS NOT NULL OR r_web IS NOT NULL AS has_rate
    FROM rates
), list_cost AS (
    SELECT *,
        CASE WHEN usage_known AND as_of IS NOT NULL AND has_rate
                  AND (NOT cache_unknown OR input_tokens > 0 OR cache_read_tokens > 0
                       OR cache_write_5m_tokens > 0 OR cache_write_1h_tokens > 0
                       OR output_tokens > 0 OR web_search_requests > 0)
             THEN list_input + list_read + list_write_5m + list_write_1h + list_output + list_web END AS list_usd,
        CASE WHEN as_of IS NULL THEN 'missing_timestamp'
             WHEN NOT usage_known THEN 'missing_usage_inputs'
             WHEN ambiguous THEN 'ambiguous_model'
             WHEN rate_provider IS NULL THEN 'missing_model'
             WHEN speed = 'fast' AND NOT has_fast AND (NOT has_rate OR
                  list_input + list_read + list_write_5m + list_write_1h + list_output IS NULL)
                 THEN 'missing_fast_rate'
             WHEN prompt_long AND (long_missing OR NOT has_rate OR
                  list_input + list_read + list_write_5m + list_write_1h + list_output IS NULL)
                 THEN 'missing_long_context_rate'
             ELSE 'missing_rate' END AS list_reason
    FROM components
)
"#, $result
        )
    };
}

/// Step-grain estimates, including publication-independent custody overrides.
pub const V_STEP_COST_SQL: &str = step_cost_sql!(
    r#"
    SELECT dt, step_uid AS fact_id, session_uid, model_key, model_alias, provider,
        date_key, repo_key, ts AS as_of, speed, service_tier, context_tokens, reasoning_tokens,
        prompt_size_tokens, split_unknown, cache_unknown, usage_owner, evidence_sha256,
        input_tokens, cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens, output_tokens,
        web_search_requests, input_tokens IS NOT NULL AND cache_read_tokens IS NOT NULL
            AND cache_write_5m_tokens IS NOT NULL AND cache_write_1h_tokens IS NOT NULL
            AND output_tokens IS NOT NULL AND web_search_requests IS NOT NULL AS usage_known
    FROM fact_step
"#,
    r#"
SELECT f.dt, f.fact_id AS step_uid, f.session_uid, f.model_key, f.usage_owner, f.as_of AS ts,
    f.date_key, f.repo_key, f.provider, f.model_alias, f.speed, f.service_tier, f.prompt_size_tokens,
    f.input_tokens, f.output_tokens, f.cache_read_tokens, f.cache_write_5m_tokens, f.cache_write_1h_tokens,
    f.context_tokens, f.reasoning_tokens, f.web_search_requests, f.split_unknown, f.cache_unknown,
    f.list_usd,
    CASE WHEN NOT f.cache_unknown THEN coalesce(f.list_usd, o.usd_est) END AS usd_est,
    CASE WHEN NOT f.cache_unknown AND NOT f.gateway THEN coalesce(f.list_usd, o.usd_est) END AS exact_usd,
    CASE WHEN f.cache_unknown OR f.gateway THEN coalesce(f.list_usd, o.usd_est) END AS proxy_usd,
    CASE WHEN o.step_uid IS NOT NULL THEN 'custody'
         WHEN f.list_usd IS NULL THEN 'unpriced'
         WHEN f.cache_unknown THEN 'proxy_cache_50_50'
         WHEN f.gateway THEN 'proxy_gateway'
         ELSE 'exact' END AS price_basis,
    CASE WHEN f.list_usd IS NULL AND o.step_uid IS NULL
         THEN CASE WHEN f.cache_unknown THEN 'cache_unknown' ELSE f.list_reason END END AS unpriced_reason,
    coalesce(o.override_version, CASE WHEN NOT f.ambiguous THEN f.price_version END) AS price_version,
    CASE WHEN o.step_uid IS NOT NULL THEN o.input_usd
         WHEN NOT f.cache_unknown THEN f.list_input END AS input_usd,
    CASE WHEN o.step_uid IS NOT NULL THEN o.cache_read_usd
         WHEN NOT f.cache_unknown THEN f.list_read END AS cache_read_usd,
    CASE WHEN o.step_uid IS NOT NULL THEN o.cache_write_usd
         WHEN NOT f.cache_unknown THEN f.list_write_5m + f.list_write_1h END AS cache_write_usd,
    CASE WHEN o.step_uid IS NOT NULL THEN o.output_usd
         WHEN NOT f.cache_unknown THEN f.list_output END AS output_usd,
    CASE WHEN NOT f.cache_unknown AND o.step_uid IS NULL THEN f.list_web END AS web_search_usd
FROM list_cost f
LEFT JOIN dim_price_override o ON f.list_usd IS NULL AND NOT f.cache_unknown
    AND o.step_uid = f.fact_id AND o.evidence_sha256 = f.evidence_sha256
"#
);

/// Managed Antigravity turn pricing uses inclusive input/output counters.
pub const V_TURN_COST_SQL: &str = r#"
WITH usage_facts AS (
    SELECT t.*, coalesce(t.executed_model, t.selected_model) AS raw_model,
        coalesce(t.ended_at, t.started_at) AS as_of
    FROM fact_turn t
    WHERE t.provider = 'google' AND t.run_id IS NOT NULL
), models AS (
    SELECT *, CASE WHEN starts_with(raw_model, 'google/') THEN substr(raw_model, 8) ELSE raw_model END AS google_id
    FROM usage_facts
), charges AS (
    SELECT t.turn_uid, t.session_uid, t.initiator, t.started_at, t.ended_at, t.step_count,
        t.provider_turn_id, t.run_id, t.thread_id, t.provider_instance_id, t.duration_ms,
        t.selected_model, t.executed_model, t.usage_scope, t.usage_status, t.input_tokens, t.output_tokens,
        t.cached_input_tokens, t.cache_creation_tokens, t.reasoning_tokens, t.has_subagents,
        t.provider, t.model_alias, t.speed, t.service_tier, t.prompt_size_tokens, t._gen, t.dt, t.as_of,
        p.price_version,
        (t.input_tokens - t.cached_input_tokens) * p.std_input AS fresh,
        t.cached_input_tokens * p.std_cache_read AS cached,
        t.output_tokens * p.std_output AS generated
    FROM models t
    LEFT JOIN v_price_wide p ON
        t.google_id IN ('gemini-4-neon', 'gemini-4-hydrogen', 'gemini-4-argon')
        AND t.usage_status = 'complete' AND coalesce(t.cache_creation_tokens, 0) = 0
        AND t.input_tokens IS NOT NULL AND t.cached_input_tokens IS NOT NULL AND t.output_tokens IS NOT NULL
        AND t.input_tokens >= t.cached_input_tokens AND t.output_tokens >= coalesce(t.reasoning_tokens, 0)
        AND t.as_of IS NOT NULL
        AND p.provider = 'google' AND p.model = t.google_id AND p.service_tier = t.service_tier
        AND t.speed IS NULL AND p.std_input IS NOT NULL AND p.std_cache_read IS NOT NULL AND p.std_output IS NOT NULL
        AND epoch_ms(p.valid_from) <= epoch_ms(t.as_of)
        AND (p.valid_to IS NULL OR epoch_ms(t.as_of) < epoch_ms(p.valid_to))
)
SELECT turn_uid, session_uid, initiator, started_at, ended_at, step_count, provider_turn_id, run_id,
    thread_id, provider_instance_id, duration_ms, selected_model, executed_model, usage_scope, usage_status,
    input_tokens, output_tokens, cached_input_tokens, cache_creation_tokens, reasoning_tokens, has_subagents,
    provider, model_alias, speed, service_tier, prompt_size_tokens, _gen, dt, as_of, price_version,
    (fresh + cached + generated) / 1000000.0 AS usd_est,
    fresh / 1000000.0 AS input_usd, cached / 1000000.0 AS cache_read_usd,
    CASE WHEN fresh IS NOT NULL THEN CAST(0 AS DOUBLE) END AS cache_write_usd,
    generated / 1000000.0 AS output_usd
FROM charges
"#;

/// Native transcript observations are separate from managed billing turns.
pub const V_TRANSCRIPT_STEP_COST_SQL: &str = step_cost_sql!(
    r#"
    SELECT dt, step_index AS fact_id, session_uid, executed_model AS model_key, model_alias,
        provider, observed_at AS as_of, speed, service_tier, prompt_size_tokens,
        false AS split_unknown, false AS cache_unknown,
        input_tokens, cache_read_tokens, coalesce(cache_write_tokens, 0) AS cache_write_5m_tokens,
        0 AS cache_write_1h_tokens, output_tokens, 0 AS web_search_requests,
        step_kind = 'planner_response' AND input_tokens IS NOT NULL AND cache_read_tokens IS NOT NULL
            AND output_tokens IS NOT NULL AS usage_known
    FROM fact_antigravity_transcript_step
"#,
    r#"
SELECT dt, session_uid, fact_id AS step_index, as_of AS observed_at, price_version, list_usd AS usd_est,
    CASE WHEN usage_known THEN list_input END AS input_usd,
    CASE WHEN usage_known THEN list_read END AS cache_read_usd,
    CASE WHEN usage_known THEN list_write_5m + list_write_1h END AS cache_write_usd,
    CASE WHEN usage_known THEN list_output END AS output_usd
FROM list_cost
"#
);

/// Exclusive billable facts only. Sessions without usage retain NULL USD.
pub const V_SESSION_COST_SQL: &str = r#"
WITH exclusive_usage AS (
    SELECT session_uid, usd_est, exact_usd, proxy_usd
    FROM v_step_cost WHERE usage_owner = 'exclusive'
    UNION ALL
    SELECT session_uid, usd_est, NULL AS exact_usd, NULL AS proxy_usd
    FROM v_turn_cost
), totals AS (
    SELECT session_uid, sum(usd_est) AS usd_est, sum(exact_usd) AS exact_usd, sum(proxy_usd) AS proxy_usd,
        count(*) FILTER (WHERE usd_est IS NULL) AS unpriced_steps
    FROM exclusive_usage GROUP BY session_uid
)
SELECT s.session_uid, s.reported_usd, t.usd_est, t.exact_usd, t.proxy_usd, t.unpriced_steps
FROM dim_session s LEFT JOIN totals t ON s.session_uid = t.session_uid
"#;

/// The native session aggregate retains its v9 column order and scalar types.
pub const FACT_SESSION_VIEW_SQL: &str = r#"
WITH step_totals AS (
    SELECT session_uid,
        sum(input_tokens) FILTER (WHERE usage_owner = 'exclusive') AS input_tokens,
        sum(output_tokens) FILTER (WHERE usage_owner = 'exclusive') AS output_tokens,
        sum(cache_read_tokens) FILTER (WHERE usage_owner = 'exclusive') AS cache_read_tokens,
        sum(cache_write_5m_tokens) FILTER (WHERE usage_owner = 'exclusive') AS cache_write_5m_tokens,
        sum(cache_write_1h_tokens) FILTER (WHERE usage_owner = 'exclusive') AS cache_write_1h_tokens,
        sum(reasoning_tokens) FILTER (WHERE usage_owner = 'exclusive') AS reasoning_tokens,
        count(*) FILTER (WHERE usage_owner = 'exclusive' AND reasoning_tokens IS NULL) AS missing_reasoning,
        sum(web_search_requests) FILTER (WHERE usage_owner = 'exclusive') AS web_search_requests,
        sum(model_ms) AS model_ms,
        count(*) FILTER (WHERE model_ms IS NULL) AS missing_model_ms,
        count(*) FILTER (WHERE ok = false) AS failure_count
    FROM fact_step GROUP BY session_uid
)
SELECT s.session_uid,
    CAST(strftime(epoch_ms(epoch_ms(s.started_at)), '%Y%m%d') AS BIGINT) AS date_key,
    s.started_at, s.ended_at,
    CASE WHEN s.step_coverage = 'response' THEN CAST(coalesce(f.input_tokens, 0) AS BIGINT) END AS input_tokens,
    CASE WHEN s.step_coverage = 'response' THEN CAST(coalesce(f.output_tokens, 0) AS BIGINT) END AS output_tokens,
    CASE WHEN s.step_coverage = 'response' THEN CAST(coalesce(f.cache_read_tokens, 0) AS BIGINT) END AS cache_read_tokens,
    CASE WHEN s.step_coverage = 'response' THEN CAST(coalesce(f.cache_write_5m_tokens, 0) AS BIGINT) END AS cache_write_5m_tokens,
    CASE WHEN s.step_coverage = 'response' THEN CAST(coalesce(f.cache_write_1h_tokens, 0) AS BIGINT) END AS cache_write_1h_tokens,
    CASE WHEN s.step_coverage = 'response' AND coalesce(f.missing_reasoning, 0) = 0
         THEN CAST(coalesce(f.reasoning_tokens, 0) AS BIGINT) END AS reasoning_tokens,
    CASE WHEN s.step_coverage = 'response' THEN CAST(coalesce(f.web_search_requests, 0) AS BIGINT) END AS web_search_requests,
    CASE WHEN s.step_coverage = 'response' AND coalesce(c.unpriced_steps, 0) = 0 THEN coalesce(c.usd_est, 0.0) END AS usd_est,
    s.reported_usd,
    CASE WHEN s.ended_at >= s.started_at THEN epoch_ms(s.ended_at) - epoch_ms(s.started_at) END AS wall_ms,
    CASE WHEN s.step_coverage = 'response' AND coalesce(f.missing_model_ms, 0) = 0
         THEN CAST(coalesce(f.model_ms, 0) AS BIGINT) END AS model_ms,
    s.step_count, coalesce(f.failure_count, 0) AS failure_count,
    s.step_coverage, s.usage_coverage, s.source_status, s.computation_status,
    s.exclusive_step_count, s.unknown_step_count, s.unclassified_step_count,
    s.taxonomy_version, s.transform_version, s.rules_version,
    coalesce((SELECT max(price_version) FROM _asi_active_price), 'unpriced') AS price_version
FROM dim_session s
LEFT JOIN step_totals f ON s.session_uid = f.session_uid
LEFT JOIN v_session_cost c ON s.session_uid = c.session_uid
WHERE s.trajectory_id IS NULL
"#;
