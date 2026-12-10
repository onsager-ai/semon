//! Read-time pricing view bodies for the partitioned store.

#[cfg(feature = "query-engine")]
#[doc(hidden)]
pub use duckdb::{
    Connection, Error as DuckdbError, Row as DuckdbRow, Statement as DuckdbStatement, params,
};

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

// Shared step selectors and component math for raw, daily and matched task usage.
macro_rules! step_selector_models {
    () => {
        r#"provider = 'google' OR starts_with(model_key, 'google/') AS google_step,
        starts_with(model_key, 'onsager/codex/') AS codex_gateway,
        contains(model_key, '/') AS routed,
        CASE WHEN starts_with(model_key, 'google/') THEN substr(model_key, 8) ELSE model_key END AS google_id,
        CASE WHEN starts_with(model_key, 'group/auto-') THEN substr(model_key, 12)
             ELSE split_part(model_key, '/', -1) END AS native_id "#
    };
}

macro_rules! step_catalog_match {
    () => {
        r#"CASE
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
            END "#
    };
}

macro_rules! step_preference {
    () => {
        r#"2 * CASE WHEN p.model = f.native_id THEN 1 WHEN p.model = f.model_alias THEN 2 ELSE 3 END
            + CASE WHEN p.service_tier IS NULL THEN 1 ELSE 0 END "#
    };
}

macro_rules! step_prompt_long {
    () => {
        r#"f.prompt_size_tokens > CASE WHEN f.speed = 'fast' AND p.has_fast
            THEN coalesce(p.fast_threshold, p.std_threshold) ELSE p.std_threshold END "#
    };
}

macro_rules! step_gateway {
    () => {
        r#"(starts_with(f.model_key, 'onsager/codex/') OR starts_with(f.model_key, 'onsager/auto/')
            OR starts_with(f.model_key, 'group/auto-')) "#
    };
}

macro_rules! cache_split {
    () => {
        r#"CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE input_tokens END AS fresh_tokens,
        cache_read_tokens + CASE WHEN cache_unknown THEN input_tokens / 2.0 ELSE 0 END AS cached_tokens "#
    };
}

macro_rules! step_list_usd {
    () => {
        r#"CASE WHEN usage_known AND as_of IS NOT NULL AND has_rate
                  AND (NOT cache_unknown OR input_tokens > 0 OR cache_read_tokens > 0
                       OR cache_write_5m_tokens > 0 OR cache_write_1h_tokens > 0
                       OR output_tokens > 0 OR web_search_requests > 0)
             THEN list_input + list_read + list_write_5m + list_write_1h + list_output + list_web END "#
    };
}

macro_rules! step_rates {
    () => {
        concat!(
            selected_rate!("input"),
            selected_rate!("output"),
            selected_rate!("cache_read"),
            selected_rate!("cache_write_5m"),
            selected_rate!("cache_write_1h"),
            "CASE WHEN ambiguous THEN NULL ELSE r_web_search END AS r_web,\n",
        )
    };
}

macro_rules! step_components {
    () => {
        concat!(
            token_cost!("fresh_tokens", "r_input", "list_input"),
            token_cost!("cached_tokens", "r_cache_read", "list_read"),
            token_cost!("cache_write_5m_tokens", "r_cache_write_5m", "list_write_5m"),
            token_cost!("cache_write_1h_tokens", "r_cache_write_1h", "list_write_1h"),
            token_cost!("output_tokens", "r_output", "list_output"),
            r#"
        CASE WHEN web_search_requests = 0 THEN 0.0 ELSE web_search_requests * r_web END AS list_web,
        r_input IS NOT NULL OR r_cache_read IS NOT NULL OR r_cache_write_5m IS NOT NULL
            OR r_cache_write_1h IS NOT NULL OR r_output IS NOT NULL OR r_web IS NOT NULL AS has_rate
"#,
        )
    };
}

macro_rules! step_cost_sql {
    ($input:literal, $result:literal $(, $tail:expr)*) => {
        concat!(
            "WITH usage_facts AS NOT MATERIALIZED (", $input, r#"
), distinct_selectors AS (
    -- Keep dt in every selector so the date filter reaches both fact scans.
    SELECT DISTINCT dt, provider, model_key, model_alias, service_tier, speed, split_unknown, cache_unknown
    FROM usage_facts
), selector_models AS (
    SELECT f.*,
"#,
            step_selector_models!(),
            r#"
    FROM distinct_selectors f
), selector_candidates AS (
    SELECT f.dt, f.provider AS f_provider, f.model_key AS f_model_key, f.model_alias AS f_model_alias,
        f.service_tier AS f_service_tier, f.speed AS f_speed,
        f.split_unknown AS f_split_unknown, f.cache_unknown AS f_cache_unknown,
        epoch_ms(p.valid_from) AS valid_from_ms, epoch_ms(p.valid_to) AS valid_to_ms,
        p.provider AS rate_provider,
        p.* EXCLUDE (provider, model, model_alias, is_proxy, service_tier, valid_from, valid_to),
        "#, step_preference!(), r#" AS preference
    FROM selector_models f
    JOIN v_price_wide p ON (p.service_tier IS NULL OR p.service_tier = f.service_tier)
        AND "#, step_catalog_match!(), r#"
), selector_points AS (
    -- The active candidates can change at any start or end in the catalog.
    SELECT dt, f_provider, f_model_key, f_model_alias, f_service_tier, f_speed, f_split_unknown,
        f_cache_unknown, valid_from_ms AS boundary
    FROM selector_candidates
    UNION
    SELECT dt, f_provider, f_model_key, f_model_alias, f_service_tier, f_speed, f_split_unknown,
        f_cache_unknown, valid_to_ms AS boundary
    FROM selector_candidates WHERE valid_to_ms IS NOT NULL
), selector_segments AS (
    SELECT dt, f_provider, f_model_key, f_model_alias, f_service_tier, f_speed, f_split_unknown,
        f_cache_unknown, boundary AS seg_from,
        lead(boundary) OVER (
            PARTITION BY dt, f_provider, f_model_key, f_model_alias, f_service_tier, f_speed,
                f_split_unknown, f_cache_unknown ORDER BY boundary
        ) AS seg_to
    FROM selector_points
), segment_candidates AS (
    SELECT p.* EXCLUDE (valid_from_ms, valid_to_ms), s.seg_from, s.seg_to
    FROM selector_segments s JOIN selector_candidates p ON s.dt = p.dt
        AND s.f_provider IS NOT DISTINCT FROM p.f_provider
        AND s.f_model_key IS NOT DISTINCT FROM p.f_model_key
        AND s.f_model_alias IS NOT DISTINCT FROM p.f_model_alias
        AND s.f_service_tier IS NOT DISTINCT FROM p.f_service_tier
        AND s.f_speed IS NOT DISTINCT FROM p.f_speed
        AND s.f_split_unknown IS NOT DISTINCT FROM p.f_split_unknown
        AND s.f_cache_unknown IS NOT DISTINCT FROM p.f_cache_unknown
        AND p.valid_from_ms <= s.seg_from AND (p.valid_to_ms IS NULL OR s.seg_from < p.valid_to_ms)
    QUALIFY preference = min(preference) OVER (
        PARTITION BY p.dt, p.f_provider, p.f_model_key, p.f_model_alias, p.f_service_tier, p.f_speed,
            p.f_split_unknown, p.f_cache_unknown, s.seg_from, p.rate_provider
    )
), resolved_rates AS (
    -- Resolve preference within each provider before counting tied candidates.
    SELECT * EXCLUDE (preference), count(rate_provider) OVER (PARTITION BY dt, f_provider,
        f_model_key, f_model_alias, f_service_tier, f_speed, f_split_unknown, f_cache_unknown,
        seg_from) > 1 AS ambiguous
    FROM segment_candidates
    QUALIFY row_number() OVER (PARTITION BY dt, f_provider, f_model_key, f_model_alias,
        f_service_tier, f_speed, f_split_unknown, f_cache_unknown, seg_from ORDER BY rate_provider) = 1
), matched AS (
    SELECT f.*, p.* EXCLUDE (dt, f_provider, f_model_key, f_model_alias, f_service_tier,
        f_speed, f_split_unknown, f_cache_unknown, seg_from, seg_to, ambiguous),
        "#, step_gateway!(), r#" AS gateway,
        coalesce(p.ambiguous, false) AS ambiguous,
        "#, step_prompt_long!(), r#" AS prompt_long
    FROM usage_facts f LEFT JOIN resolved_rates p ON f.dt = p.dt
        AND f.provider IS NOT DISTINCT FROM p.f_provider
        AND f.model_key IS NOT DISTINCT FROM p.f_model_key
        AND f.model_alias IS NOT DISTINCT FROM p.f_model_alias
        AND f.service_tier IS NOT DISTINCT FROM p.f_service_tier
        AND f.speed IS NOT DISTINCT FROM p.f_speed
        AND f.split_unknown IS NOT DISTINCT FROM p.f_split_unknown
        AND f.cache_unknown IS NOT DISTINCT FROM p.f_cache_unknown
        AND p.seg_from <= epoch_ms(f.as_of)
        -- An exclusive upper bound above BIGINT keeps open intervals hash-joinable.
        AND epoch_ms(f.as_of) < coalesce(CAST(p.seg_to AS HUGEINT), 9223372036854775808)
), rates AS (
    SELECT *,
"#,
            step_rates!(),
            r#"
        coalesce(prompt_long AND
            CASE WHEN speed = 'fast' AND fast_mode = 'fast_rates' THEN fast_long_missing
                 WHEN speed = 'fast' AND NOT has_fast THEN false
                 ELSE std_long_missing END, false) AS long_missing,
"#,
            cache_split!(),
            r#"
    FROM matched
), components AS (
    SELECT *,
"#,
            step_components!(),
            r#"
    FROM rates
), list_cost AS (
    SELECT *,
        "#, step_list_usd!(), r#" AS list_usd,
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
"#, $result $(, $tail)*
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
    FROM fact_step WHERE model_key IS DISTINCT FROM '<synthetic>'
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
LEFT JOIN dim_price_override o
    ON o.step_uid = CASE WHEN f.list_usd IS NULL AND NOT f.cache_unknown THEN f.fact_id END
    AND o.evidence_sha256 = f.evidence_sha256
"#
);

// Both turn grains use the same catalog eligibility and interval join.
macro_rules! turn_catalog_rates {
    () => {
        "p.std_input IS NOT NULL AND p.std_cache_read IS NOT NULL AND p.std_output IS NOT NULL"
    };
}

macro_rules! turn_cost {
    ($fresh:literal, $cached:literal, $generated:literal) => {
        concat!(
            "(",
            $fresh,
            " + ",
            $cached,
            " + ",
            $generated,
            ") / 1000000.0"
        )
    };
}

macro_rules! turn_catalog_match {
    () => {
        concat!(
            "p.provider = 'google' AND p.model = t.eligible_google_id AND p.service_tier = t.service_tier AND ",
            turn_catalog_rates!(),
            r#"
        AND epoch_ms(p.valid_from) <= epoch_ms(t.as_of)
        AND epoch_ms(t.as_of) < coalesce(CAST(epoch_ms(p.valid_to) AS HUGEINT), 9223372036854775808)"#
        )
    };
}

/// Managed Antigravity turn pricing uses inclusive input/output counters.
pub const V_TURN_COST_SQL: &str = concat!(
    r#"
WITH usage_facts AS (
    SELECT t.*, coalesce(t.executed_model, t.selected_model) AS raw_model,
        coalesce(t.ended_at, t.started_at) AS as_of
    FROM fact_turn t
    WHERE t.provider = 'google' AND t.run_id IS NOT NULL
      AND coalesce(t.executed_model, t.selected_model) IS DISTINCT FROM '<synthetic>'
), models AS (
    SELECT *, CASE WHEN starts_with(raw_model, 'google/') THEN substr(raw_model, 8) ELSE raw_model END AS google_id
    FROM usage_facts
), eligible AS (
    SELECT *, CASE WHEN google_id IN ('gemini-4-neon', 'gemini-4-hydrogen', 'gemini-4-argon', 'gemini-4-carbon')
        AND usage_status = 'complete' AND coalesce(cache_creation_tokens, 0) = 0
        AND input_tokens IS NOT NULL AND cached_input_tokens IS NOT NULL AND output_tokens IS NOT NULL
        AND input_tokens >= cached_input_tokens AND output_tokens >= coalesce(reasoning_tokens, 0)
        AND as_of IS NOT NULL AND speed IS NULL THEN google_id END AS eligible_google_id
    FROM models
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
    FROM eligible t
    LEFT JOIN v_price_wide p ON
        "#,
    turn_catalog_match!(),
    r#"
)
SELECT turn_uid, session_uid, initiator, started_at, ended_at, step_count, provider_turn_id, run_id,
    thread_id, provider_instance_id, duration_ms, selected_model, executed_model, usage_scope, usage_status,
    input_tokens, output_tokens, cached_input_tokens, cache_creation_tokens, reasoning_tokens, has_subagents,
    provider, model_alias, speed, service_tier, prompt_size_tokens, _gen, dt, as_of, price_version,
    "#,
    turn_cost!("fresh", "cached", "generated"),
    r#" AS usd_est,
    fresh / 1000000.0 AS input_usd, cached / 1000000.0 AS cache_read_usd,
    CASE WHEN fresh IS NOT NULL THEN CAST(0 AS DOUBLE) END AS cache_write_usd,
    generated / 1000000.0 AS output_usd
FROM charges
"#
);

/// Insert pricing for the report's materialized `matched_usage` CTE.
/// Inputs exclude synthetic rows alongside their date filters, before materialization.
pub fn task_usage_query(template: &str) -> String {
    template.replace("/* task pricing */", TASK_USAGE_PRICE_CTES)
}

// The spend report uses the same digest model keys and context thresholds at
// detail, timestamped-rollup and daily-rollup grain.
macro_rules! digest_native_model {
    () => {
        "CASE WHEN starts_with(model_key, 'onsager/codex/') THEN substr(model_key, 15)
              WHEN starts_with(model_key, 'onsager/auto/') THEN substr(model_key, 14)
              WHEN starts_with(model_key, 'group/auto-') THEN substr(model_key, 12)
              WHEN starts_with(model_key, 'codex/') THEN substr(model_key, 7)
              ELSE model_key END"
    };
}

macro_rules! digest_openai_family {
    ($model:literal) => {
        concat!(
            "(starts_with(",
            $model,
            ", 'gpt-') OR starts_with(",
            $model,
            ", 'o1')
              OR starts_with(",
            $model,
            ", 'o3') OR starts_with(",
            $model,
            ", 'o4'))"
        )
    };
}
const SPEND_DIGEST_RATES_SQL: &str = include_str!("spend_digest_rates.sql");

macro_rules! digest_rate_model {
    ($model:literal, $prompt:literal) => {
        concat!(
            "CASE WHEN ",
            $model,
            " = 'gemini-4-argon' AND dt <= '2026-11-30' THEN 'gemini-4-argon-promo'
                  WHEN ",
            $model,
            " = 'claude-haiku-5-5' AND ",
            $prompt,
            " > 100000 THEN 'claude-haiku-5-5>100000' ELSE ",
            $model,
            " END"
        )
    };
}

macro_rules! digest_long_gpt {
    ($model:literal, $prompt:literal) => {
        concat!(
            "starts_with(",
            $model,
            ", 'gpt-') AND ",
            $prompt,
            " > 272000"
        )
    };
}

// The selected rates already incorporate the catalog interval, speed and
// context tier. The fixed part keeps observed token components and fees.
macro_rules! spend_cache_rates {
    () => {
        r#"CASE WHEN cache_unknown THEN [r_input, r_cache_read, r_cache_write_5m, r_cache_write_1h]
             END AS cache_rates,
        CASE WHEN cache_unknown THEN [list_output,
            CASE WHEN cache_read_tokens = 0 THEN 0.0
                 ELSE cache_read_tokens * r_cache_read / 1000000.0 END,
            list_write_5m, list_write_1h, list_web] END AS cache_observed_usd,
        speed IS NULL AND coalesce(service_tier, 'standard') = 'standard' AS cache_digest_eligible"#
    };
}

#[doc(hidden)]
pub const SPEND_CACHE_PROFILES: &str = include_str!("spend_cache_profiles.json");

macro_rules! spend_cache_valuation_ctes {
    () => {
        concat!(
            ", cache_profile_source AS (SELECT '",
            include_str!("spend_cache_profiles.json"),
            "' AS profiles)",
            include_str!("spend_cache_valuation.sql"),
        )
    };
}

// Digest fallback supplies standard token rates only. A zero digest write
// column means the snapshot has no rate for that component. Web fees must
// come from the dated catalog.
macro_rules! digest_cache_bound {
    ($rates:literal, $input_factor:literal, $edge:literal) => {
        concat!(
            "cache_observed_usd[5]
                + coalesce(cache_observed_usd[1], output_tokens * ",
            $rates,
            ".output_rate * IF(",
            $input_factor,
            " = 2, 1.5, 1) / 1000000.0)
                + coalesce(cache_observed_usd[2], cache_read_tokens * ",
            $rates,
            ".read_rate * ",
            $input_factor,
            " / 1000000.0)
                + CASE WHEN split_unknown AND cache_write_5m_tokens > 0 THEN
                    CASE WHEN ",
            $rates,
            "_write5 IS NOT NULL AND ",
            $rates,
            "_write1 IS NOT NULL THEN cache_write_5m_tokens * ",
            $edge,
            "(",
            $rates,
            "_write5, ",
            $rates,
            "_write1) / 1000000.0 END
                  ELSE coalesce(cache_observed_usd[3], cache_write_5m_tokens * ",
            $rates,
            "_write5 / 1000000.0) END
                + coalesce(cache_observed_usd[4], cache_write_1h_tokens * ",
            $rates,
            "_write1 / 1000000.0)
                + CASE WHEN input_tokens = 0 THEN 0.0 ELSE
                    input_tokens * ",
            $edge,
            "(
                        coalesce(cache_rates[1], ",
            $rates,
            ".input_rate * ",
            $input_factor,
            "),
                        coalesce(cache_rates[2], ",
            $rates,
            ".read_rate * ",
            $input_factor,
            "),
                        ",
            $rates,
            "_write5,
                        ",
            $rates,
            "_write1
                    ) / 1000000.0 END"
        )
    };
}

macro_rules! spend_cache_band_ctes {
    () => {
        concat!(
            spend_cache_valuation_ctes!(),
            r#"
, digest_eligible AS (
    SELECT *, CASE WHEN cache_unknown AND (tokens > 0 OR web_search_requests > 0)
                        AND cache_digest_eligible
                        AND (NOT starts_with(model_key, 'onsager/codex/') OR "#,
            digest_openai_family!("cache_model"),
            r#") THEN cache_model END AS band_model
    FROM cache_valued
), digest_candidates AS (
    -- Daily buckets can span a digest rate threshold. Bound their cost using
    -- the lowest and highest observed prompt sizes.
    SELECT u.*, IF("#,
            digest_long_gpt!("band_model", "min_prompt"),
            r#", 2, 1) AS low_input_factor, IF("#,
            digest_long_gpt!("band_model", "max_prompt"),
            r#", 2, 1) AS high_input_factor,
        coalesce(cache_rates[3], CASE WHEN lo.write5_rate <> 0 THEN lo.write5_rate END) AS lo_write5,
        coalesce(cache_rates[4], CASE WHEN lo.write1_rate <> 0 THEN lo.write1_rate END) AS lo_write1,
        coalesce(cache_rates[3], CASE WHEN hi.write5_rate <> 0 THEN hi.write5_rate END) AS hi_write5,
        coalesce(cache_rates[4], CASE WHEN hi.write1_rate <> 0 THEN hi.write1_rate END) AS hi_write1,
        -- The parser stores unsplit writes in the 5m column. Both TTL rates
        -- must exist to bound those writes.
        CASE WHEN lo.model IS NOT NULL AND catalog_cache_low IS NULL THEN "#,
            digest_cache_bound!("lo", "low_input_factor", "least"),
            r#" END AS digest_low,
        CASE WHEN hi.model IS NOT NULL AND catalog_cache_high IS NULL THEN "#,
            digest_cache_bound!("hi", "high_input_factor", "greatest"),
            r#" END AS digest_high
    FROM digest_eligible u
    LEFT JOIN digest_rates lo ON lo.model = "#,
            digest_rate_model!("band_model", "min_prompt"),
            r#"
    LEFT JOIN digest_rates hi ON hi.model = "#,
            digest_rate_model!("band_model", "max_prompt"),
            r#"
), digest_bands AS (
    SELECT *,
        coalesce(catalog_cache_low, IF(digest_high IS NOT NULL, digest_low, NULL)) AS cache_low,
        coalesce(catalog_cache_high, IF(digest_low IS NOT NULL, digest_high, NULL)) AS cache_high
    FROM digest_candidates
)
"#
        )
    };
}

macro_rules! historical_cache_band_ctes {
    () => {
        concat!(
            ", ",
            include_str!("spend_digest_rates.sql"),
            spend_cache_band_ctes!()
        )
    };
}

/// Range-scoped usage pricing for curated reports. The date arguments are
/// applied inside the materialized input so only the selected Hive files bind
/// to the catalog join.
pub fn task_usage_cost_macro() -> String {
    task_usage_query(concat!(
        r#"
CREATE MACRO task_usage_cost(from_dt, to_dt, from_ms, to_ms, dates) AS TABLE (
    WITH matched_usage AS MATERIALIZED (
        SELECT u.*
        FROM agg_task_usage u
        WHERE u.dt BETWEEN from_dt AND to_dt AND list_contains(dates, u.dt)
          AND u.model_key IS DISTINCT FROM '<synthetic>'
          AND epoch_ms(u.attributed_at) BETWEEN CAST(from_ms AS BIGINT) AND CAST(to_ms AS BIGINT)
    )
    /* task pricing */
    , cache_pricing_input AS (
        SELECT *, prompt_size_tokens AS min_prompt, prompt_size_tokens AS max_prompt,
            "#,
        digest_native_model!(),
        " AS cache_model, ",
        spend_cache_rates!(),
        r#"
        FROM priced_usage
    )
"#,
        historical_cache_band_ctes!(),
        r#"
    SELECT dt, attributed_at, machine_key, session_uid, harness_key, native_session_id, thread_id,
           repo_key, is_turn, model_key, tokens, exact, usd, cache_unknown, cache_low, cache_high,
           cache_estimated_usd
    FROM digest_bands
)
"#
    ))
}

#[doc(hidden)]
pub fn spend_usage_cost_template() -> String {
    include_str!("spend_usage_cost.sql")
        .replace("/* cache valuation */", spend_cache_band_ctes!())
        .replace(
        "/* spend estimates */",
        &spend_estimates_sql(r#"    SELECT p.*, s.native_session_id, l.scope, epoch_ms(ts) AS ms, mc.* EXCLUDE (model_key)
    FROM usage_rows p JOIN spend_sessions s USING (session_uid)
    LEFT JOIN scopes l
      ON p.session_uid = l.session_uid AND p.repo_key IS NOT DISTINCT FROM l.repo_key
      AND p.thread_id IS NOT DISTINCT FROM l.thread_id
    JOIN model_catalog mc ON p.model_key IS NOT DISTINCT FROM mc.model_key"#),
    )
}

fn spend_estimates_sql(labels: &str) -> String {
    include_str!("spend_estimates.sql")
        .replace("/* digest rates */", SPEND_DIGEST_RATES_SQL)
        .replace("/* spend labels */", labels)
        .replace("/* digest native model */", digest_native_model!())
        .replace(
            "/* digest OpenAI family */",
            digest_openai_family!("native_model"),
        )
        .replace(
            "/* digest long GPT */",
            digest_long_gpt!("native_model", "prompt"),
        )
        .replace(
            "/* digest rate model */",
            digest_rate_model!("native_model", "prompt"),
        )
}

/// Task money classes use the same digest fallback as the spend report.
/// Strip template indentation and full-line comments to stay within the SQL byte cap.
pub fn task_spend_query(template: &str) -> String {
    task_usage_query(template)
        .replace(
            "/* spend estimates */",
            &spend_estimates_sql(
                r#"
        SELECT p.*, mc.* EXCLUDE (model_key)
        FROM usage_rows p JOIN model_catalog mc
          ON p.model_key IS NOT DISTINCT FROM mc.model_key
    "#,
            ),
        )
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Apply the spend window before the raw pricing view builds distinct selectors.
pub fn spend_usage_cost_macro() -> String {
    let step_cost = V_STEP_COST_SQL
        .replace(
            "FROM fact_step WHERE",
            "FROM fact_step WHERE dt BETWEEN from_dt AND to_dt
             AND (dates IS NULL OR list_contains(dates, dt)) AND",
        )
        .replace(
            "FROM list_cost f",
            &format!(", {} FROM list_cost f", spend_cache_rates!()),
        );
    spend_usage_cost_template().replace(
        "/* projected usage */",
        &format!("v_step_cost AS ({step_cost}),"),
    )
}

/// Spend uses the timestamped rollup for steps. The UTC-day route query
/// supplies a date to read the native response IDs for billing reconciliation.
pub fn spend_projected_usage_cost_macro() -> String {
    let template = spend_usage_cost_template();
    let (before, steps) = template.split_once("/* step usage begin */").unwrap();
    let (_, after) = steps.split_once("/* step usage end */").unwrap();
    let after = after.replace("FROM v_turn_cost t", "FROM _asi_spend_turn_cost t");
    let pricing = task_usage_query(include_str!("spend_projected_steps.sql"));
    let before = before
        .replace("spend_usage_cost(", "spend_projected_usage_cost(")
        .replace(
            "/* projected usage */",
            r#"projected_usage AS MATERIALIZED (
                SELECT * FROM agg_task_usage
                WHERE dt BETWEEN from_dt AND to_dt AND list_contains(dates, dt)
                  AND (route_dt IS NULL OR (NOT is_turn AND harness_key IN ('codex', 'claude')))
            ), projected_sessions AS (
                SELECT session_uid, native_session_id, harness_key, machine_key,
                       max(repo_key) FILTER (WHERE is_turn) AS repo_key
                FROM projected_usage WHERE harness_key IS NOT NULL
                GROUP BY ALL
            ),"#,
        )
        .replace("FROM dim_session s", "FROM projected_sessions s")
        .replace("/* projected pricing */", &format!("{pricing},"));
    format!(
        "{before}
        SELECT f.dt, epoch_ms(epoch_ms(f.attributed_at)) AS ts, false AS is_turn, s.harness_key, f.model_key,
               f.exact, f.usd, f.tokens, 1::BIGINT AS row_count, f.response_id,
               s.session_uid, f.repo_key,
               NULL::VARCHAR AS thread_id, f.cache_unknown, true AS executed, f.prompt_size_tokens AS prompt,
               f.input_tokens AS inputs, f.output_tokens AS outputs, f.cache_read_tokens AS reads,
               f.cache_write_5m_tokens AS writes_5m, f.cache_write_1h_tokens AS writes_1h,
               f.split_unknown, f.web_search_requests, {}
        FROM priced_usage f JOIN spend_sessions s USING (session_uid)
        {after}",
        spend_cache_rates!()
    )
}

// Active catalog intervals and prompt thresholds partition inputs into
// equivalence classes. Only selectors take part in catalog resolution.
const TASK_USAGE_PRICE_CTES: &str = concat!(
    r#"
, catalog AS MATERIALIZED (
    SELECT * FROM v_price_wide
), catalog_boundaries AS (
    SELECT valid_from AS rate_at FROM catalog
    UNION
    SELECT valid_to FROM catalog WHERE valid_to IS NOT NULL
), prompt_thresholds AS (
    SELECT std_threshold AS floor FROM catalog WHERE std_threshold IS NOT NULL
    UNION
    SELECT fast_threshold FROM catalog WHERE fast_threshold IS NOT NULL
), catalog_ranges AS (
    SELECT rate_at, lead(rate_at) OVER (ORDER BY rate_at) AS catalog_end FROM catalog_boundaries
), prompt_ranges AS (
    SELECT floor, lead(floor) OVER (ORDER BY floor) AS prompt_ceiling FROM prompt_thresholds
), usage_buckets AS (
    SELECT f.*, c.rate_at, t.floor
    FROM matched_usage f
    LEFT JOIN catalog_ranges c ON f.as_of >= c.rate_at AND (c.catalog_end IS NULL OR f.as_of < c.catalog_end)
    LEFT JOIN prompt_ranges t ON f.prompt_size_tokens > t.floor
                             AND (t.prompt_ceiling IS NULL OR f.prompt_size_tokens <= t.prompt_ceiling)
), bucketed_usage AS MATERIALIZED (
    SELECT *, dense_rank() OVER (ORDER BY is_turn, eligible_google_id, model_key, model_alias,
        provider, speed, service_tier, split_unknown, cache_unknown, rate_at, floor) AS selector_id
    FROM usage_buckets
), selectors AS MATERIALIZED (
    SELECT DISTINCT selector_id, is_turn, eligible_google_id, model_key, model_alias, provider, speed,
        service_tier, split_unknown, cache_unknown, rate_at, floor
    FROM bucketed_usage
), models AS (
    SELECT f.*,
    "#,
    step_selector_models!(),
    r#"
    FROM selectors f
), lookup AS (
    -- Expand the OR on model names into hash keys. The catalog key can be
    -- either a model ID or an alias. Suppress duplicate routes to the same rate.
    SELECT f.*, k.kind = 2 AS lookup_alias,
        CASE
            WHEN k.kind = 0 THEN CASE
                WHEN f.is_turn THEN f.eligible_google_id
                WHEN f.google_step THEN f.google_id
                WHEN f.codex_gateway THEN f.model_key
                ELSE f.native_id END
            WHEN NOT f.is_turn AND NOT f.google_step AND NOT f.codex_gateway
                 AND (k.kind = 2 OR f.model_alias IS DISTINCT FROM f.native_id)
            THEN f.model_alias
        END AS lookup_key
    FROM models f CROSS JOIN (VALUES (0), (1), (2)) k(kind)
), catalog_lookup AS (
    SELECT p.*, k.is_alias AS lookup_alias,
        CASE WHEN k.is_alias THEN p.model_alias ELSE p.model END AS lookup_key
    FROM catalog p CROSS JOIN (VALUES (false), (true)) k(is_alias)
), candidates AS (
    SELECT f.selector_id, f.is_turn, f.speed, p.provider AS rate_provider,
        "#,
    step_preference!(),
    r#" AS preference,
        f.floor >= CASE WHEN f.speed = 'fast' AND p.has_fast
            THEN coalesce(p.fast_threshold, p.std_threshold) ELSE p.std_threshold END AS prompt_long,
        p.* EXCLUDE (provider, model, model_alias, is_proxy, service_tier,
                     valid_from, valid_to, lookup_alias, lookup_key)
    FROM lookup f JOIN catalog_lookup p
      ON p.lookup_alias = f.lookup_alias AND p.lookup_key = f.lookup_key
     AND p.valid_from <= f.rate_at AND (p.valid_to IS NULL OR f.rate_at < p.valid_to)
     AND (NOT f.lookup_alias OR (p.model IS DISTINCT FROM f.native_id
                                AND p.model IS DISTINCT FROM f.model_alias))
     AND CASE WHEN f.is_turn THEN
         p.provider = 'google' AND p.service_tier = f.service_tier AND "#,
    turn_catalog_rates!(),
    r#"
     ELSE (p.service_tier IS NULL OR p.service_tier = f.service_tier)
         AND "#,
    step_catalog_match!(),
    r#"
     END
), preferred AS (
    SELECT * FROM candidates
    QUALIFY is_turn OR preference = min(preference) OVER (PARTITION BY selector_id, rate_provider)
), resolved AS (
    SELECT * EXCLUDE (is_turn, preference, rate_provider),
        NOT is_turn AND count(*) OVER (PARTITION BY selector_id) > 1 AS ambiguous
    FROM preferred
    QUALIFY is_turn OR row_number() OVER (PARTITION BY selector_id ORDER BY rate_provider) = 1
), selected_rates AS (
    -- Select the rate family once for all five token components.
    SELECT selector_id, std_input, std_cache_read, std_output,
        CASE WHEN ambiguous THEN NULL
             WHEN speed = 'fast' AND fast_mode = 'fast_rates' THEN
                 CASE WHEN prompt_long THEN [fast_long_input, fast_long_output, fast_long_cache_read, fast_long_cache_write_5m, fast_long_cache_write_1h]
                      ELSE [fast_input, fast_output, fast_cache_read, fast_cache_write_5m, fast_cache_write_1h] END
             WHEN speed = 'fast' AND fast_mode IS DISTINCT FROM 'fast_multiplier' THEN NULL
             WHEN prompt_long THEN [std_long_input, std_long_output, std_long_cache_read, std_long_cache_write_5m, std_long_cache_write_1h]
             ELSE [std_input, std_output, std_cache_read, std_cache_write_5m, std_cache_write_1h] END AS rates,
        CASE WHEN speed = 'fast' AND fast_mode = 'fast_multiplier' THEN fast_multiplier ELSE 1 END AS factor,
        CASE WHEN ambiguous THEN NULL ELSE r_web_search END AS r_web
    FROM resolved
), rated_usage AS (
    SELECT f.*, p.* EXCLUDE (selector_id),
        rates[1] * factor AS r_input,
        rates[2] * factor AS r_output,
        rates[3] * factor AS r_cache_read,
        rates[4] * factor AS r_cache_write_5m,
        rates[5] * factor AS r_cache_write_1h
    FROM bucketed_usage f LEFT JOIN selected_rates p ON f.selector_id = p.selector_id
), rates AS (
    SELECT f.*,
        true AS usage_known,
        "#,
    step_gateway!(),
    r#" AS gateway,
        "#,
    cache_split!(),
    r#",
        f.input_tokens * f.std_input AS turn_fresh,
        f.cache_read_tokens * f.std_cache_read AS turn_cached,
        f.output_tokens * f.std_output AS turn_generated
    FROM rated_usage f
), components AS (
    SELECT *,
        "#,
    step_components!(),
    r#"
    FROM rates
), list_cost AS (
    SELECT *,
        CASE WHEN is_turn THEN "#,
    turn_cost!("turn_fresh", "turn_cached", "turn_generated"),
    r#"
             ELSE "#,
    step_list_usd!(),
    r#" END AS list_usd
    FROM components
), priced_usage AS (
    SELECT *,
        CASE WHEN NOT is_turn AND NOT cache_unknown AND NOT gateway
             THEN coalesce(list_usd, override_usd) END AS exact,
        coalesce(list_usd, override_usd) AS usd
    FROM list_cost
)
"#
);

/// Price daily buckets with the same selector, rates and custody precedence as
/// the raw views. Curated reports exclude days that need exact fact timestamps
/// or prompt thresholds that the buckets were not built to preserve.
pub const V_USAGE_DAILY_COST_SQL: &str = step_cost_sql!(
    r#"
    SELECT *, min_prompt_tokens AS prompt_size_tokens
    FROM agg_usage_daily WHERE NOT is_turn AND model_key IS DISTINCT FROM '<synthetic>'
"#,
    r#"
, cache_pricing_input AS (
    SELECT *, min_prompt_tokens AS min_prompt, max_prompt_tokens AS max_prompt,
       "#,
    digest_native_model!(),
    " AS cache_model, ",
    spend_cache_rates!(),
    r#"
    FROM list_cost
)
"#,
    historical_cache_band_ctes!(),
    r#"
SELECT dt, is_turn, tokens, row_count,
    CASE WHEN NOT cache_unknown AND NOT gateway THEN coalesce(list_usd, override_usd) END AS exact_usd,
    CASE WHEN cache_unknown OR gateway THEN coalesce(list_usd, override_usd) END AS proxy_usd,
    NULL::DOUBLE AS turn_usd, cache_unknown, cache_low, cache_high, cache_estimated_usd
FROM digest_bands
UNION ALL
SELECT t.dt, t.is_turn, t.tokens, t.row_count, NULL, NULL,
    (t.input_tokens * p.std_input + t.cache_read_tokens * p.std_cache_read
        + t.output_tokens * p.std_output) / 1000000.0 AS turn_usd,
    false, NULL, NULL, NULL
FROM agg_usage_daily t
LEFT JOIN v_price_wide p ON
"#,
    turn_catalog_match!(),
    " WHERE t.is_turn AND t.model_key IS DISTINCT FROM '<synthetic>'"
);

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
