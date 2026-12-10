, period_estimates AS (
    SELECT period, coalesce(sum(metered_proxy), 0.0) AS proxy,
           coalesce(sum(subscription_list), 0.0) AS subscription
    FROM periods w LEFT JOIN spend_facts p ON p.ts >= w.from_ts AND p.ts < w.to_ts
    GROUP BY period
), compacted AS MATERIALIZED (
    SELECT epoch_ms(p.ms - (((p.ms - $9) % $10 + $10) % $10)) AS ts,
           coalesce(p.ts < prior_cutoff, false) AS before_prior_cutoff,
           CASE WHEN p.ts >= today THEN 'today' WHEN p.ts >= today - INTERVAL '7 days' THEN 'week' END AS legacy,
           if(legacy IS NOT NULL AND p.cache_unknown, p.dt, NULL) AS kiro_dt,
           CASE WHEN legacy = 'today' THEN date_trunc('hour', p.ts) END AS utc_hour,
           p.scope, p.harness_key, p.model, p.cache_unknown,
           IF(legacy IS NOT NULL OR point IS NOT NULL, p.method, NULL) AS method,
           if(legacy IS NOT NULL AND p.method = 'unpriced', p.cause, '') AS cause,
           struct_pack(
               exact := sum(exact) FILTER (WHERE NOT is_turn),
               proxy := sum(metered_proxy), subscription := sum(subscription_list),
               metered := sum(usd) FILTER (WHERE NOT is_turn AND NOT p.cache_unknown),
               listed := sum(usd) FILTER (WHERE is_turn),
               combined := sum(usd) FILTER (WHERE NOT p.cache_unknown),
               tokens := coalesce(sum(tokens), 0), unpriced := coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0),
               priced := coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NOT NULL), 0),
               missing := coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NULL), 0),
               estimate := sum(estimate),
               low := sum(cache_low), high := sum(cache_high),
               cache_tokens := coalesce(sum(tokens) FILTER (WHERE p.cache_unknown), 0),
               cache_steps := count(*) FILTER (WHERE p.cache_unknown),
               calls := count(*), latest_ms := max(p.ms),
               point := sum(point),
               point_steps := count(point),
               point_tokens := coalesce(sum(tokens) FILTER (WHERE point IS NOT NULL), 0),
               range_steps := count(*) FILTER (WHERE cache_low IS NOT NULL AND point IS NULL),
               range_tokens := coalesce(sum(tokens) FILTER (WHERE cache_low IS NOT NULL AND point IS NULL), 0)
           ) AS cost
    FROM spend_facts p CROSS JOIN bounds
        CROSS JOIN (SELECT max(ends) AS prior_cutoff FROM calendar WHERE period = 'prior')
    WHERE p.ts < now_utc AND p.dt IN (SELECT unnest(detail_dates) FROM spend_settings)
    GROUP BY ALL
), slices AS MATERIALIZED (
    SELECT p.*, concat('w_', c.period) AS period, c.label AS bucket
    FROM compacted p JOIN calendar c ON p.ts >= c.starts AND p.ts < c.ends
        AND (c.period <> 'prior' OR p.before_prior_cutoff)
    UNION ALL
    SELECT p.*, legacy, p.kiro_dt FROM compacted p WHERE legacy IS NOT NULL
), grouped AS (
    SELECT period, 'total' AS kind, '' AS label, '' AS model, false AS cache_unknown,
           '' AS method, '' AS cause, cost FROM slices
    UNION ALL SELECT period, 'model', harness_key, model, cache_unknown, '', '', cost FROM slices
    UNION ALL SELECT period, 'bucket', bucket, '', false, '', '', cost
        FROM slices WHERE period = 'w_current'
    UNION ALL SELECT period, 'method', harness_key, model, cache_unknown, method, cause, cost
        FROM slices WHERE period = legacy OR (period = 'w_current' AND method LIKE 'cache_estimated:%')
    UNION ALL SELECT period, 'kiro', bucket, '', true, '', '', cost
        FROM slices WHERE period = legacy AND cache_unknown
), rollups AS (
    SELECT * EXCLUDE (cost), json_array(
        sum(cost.exact), sum(cost.metered), sum(cost.listed), sum(cost.combined),
        sum(cost.tokens), sum(cost.unpriced),
        sum(cost.priced), sum(cost.missing), sum(cost.estimate), sum(cost.low), sum(cost.high),
        sum(cost.cache_tokens), sum(cost.cache_steps), sum(cost.calls), max(cost.latest_ms),
        json_array(sum(cost.point), sum(cost.point_steps), sum(cost.point_tokens), sum(cost.range_steps), sum(cost.range_tokens))
    ) AS amounts
    FROM grouped GROUP BY ALL
), detail_payloads AS (
    SELECT to_json(list(json_array(period, kind, label, model, cache_unknown, method, cause, amounts)))::VARCHAR AS payload
    FROM rollups GROUP BY period, kind
), sums AS (
    SELECT scope, period,
           if(period = 'today', harness_key, NULL) AS harness,
           if(period = 'today', model, NULL) AS m,
           round(sum(cost.exact), 12) AS exact,
           round(sum(cost.metered), 12) AS metered,
           round(sum(cost.listed), 12) AS listed,
           round(sum(cost.combined), 12) AS combined,
           sum(cost.tokens) AS tokens, sum(cost.unpriced) AS unpriced,
           sum(cost.priced) AS priced, sum(cost.missing) AS missing,
           round(sum(cost.estimate), 12) AS estimate,
           round(sum(cost.low), 12) AS low, round(sum(cost.high), 12) AS high,
           sum(cost.cache_tokens) AS cache_tokens, sum(cost.cache_steps) AS cache_steps,
           json_array(sum(cost.point), sum(cost.point_steps), sum(cost.point_tokens), sum(cost.range_steps), sum(cost.range_tokens)) AS valuation
    FROM slices GROUP BY scope, period, harness, m
), scope_costs AS (
    SELECT scope, period, harness, m,
           CASE WHEN period IN ('today', 'w_current') THEN
               CASE WHEN exact = metered AND exact = combined AND exact = estimate
                         AND listed IS NULL AND unpriced = 0 AND missing = 0 AND cache_steps = 0
                    THEN json_array(exact, tokens, priced)
                    ELSE json_array(exact, metered, listed, combined, tokens, unpriced, priced, missing, estimate,
                                    low, high, cache_tokens, cache_steps, 0, NULL, valuation) END
                WHEN period = 'w_prior' THEN to_json(coalesce(exact, 0))
                ELSE to_json(estimate) END AS a
    FROM sums
), scopes AS (
    SELECT scope.host AS h, scope.workspace AS w, scope.repo AS r,
        scope.native[1] AS n, scope.native[2] AS k, scope.thread_id AS t, scope.native[3] AS s,
        list(json_array(harness, m, a)) FILTER (WHERE period = 'today') AS models,
        first(a) FILTER (WHERE period = 'w_current') AS current,
        first(a) FILTER (WHERE period = 'w_prior') AS prior,
        first(json_array(a)) FILTER (WHERE period = 'week') AS week,
        first(json_array(a)) FILTER (WHERE period = 'w_baseline') AS baseline
    FROM scope_costs GROUP BY scope
), scope_payloads AS (
    -- Group common strings and omit unused slots at the end of each record.
    SELECT json_array(h, w, r, n, k,
        list(list_value(to_json(t), to_json(s), to_json(models), current, prior, week, baseline)[1:
            coalesce(if(baseline IS NOT NULL, 7, NULL), if(week IS NOT NULL, 6, NULL),
                     if(prior IS NOT NULL, 5, NULL), if(current IS NOT NULL, 4, NULL),
                     if(models IS NOT NULL, 3, NULL), if(s IS NOT NULL, 2, NULL), 1)])
    )::VARCHAR AS payload FROM scopes
    GROUP BY h, w, r, n, k
), hourly_costs AS (
    SELECT utc_hour, scope_key,
           coalesce(sum(cost.exact), 0.0) AS verified,
           coalesce(sum(cost.proxy), 0.0) AS proxy,
           coalesce(sum(cost.subscription), 0.0) AS subscription,
           sum(cost.low) AS low, sum(cost.high) AS high,
           sum(cost.tokens) AS tokens, sum(cost.unpriced) AS unpriced,
           sum(cost.priced) AS priced, sum(cost.missing) AS missing,
           sum(cost.cache_steps) AS cache_steps, sum(cost.cache_tokens) AS cache_tokens,
           json_array(sum(cost.point), sum(cost.point_steps), sum(cost.point_tokens), sum(cost.range_steps), sum(cost.range_tokens)) AS valuation
    FROM (
        SELECT utc_hour, cost, struct_pack(host := scope.host, workspace := scope.workspace,
            repo := scope.repo, thread_id := scope.thread_id, harness := harness_key, model := model) AS scope_key
        FROM compacted WHERE utc_hour IS NOT NULL
    )
    GROUP BY GROUPING SETS ((utc_hour), (utc_hour, scope_key))
), hourly_ranked AS (
    SELECT *, row_number() OVER (PARTITION BY utc_hour, scope_key IS NULL
        ORDER BY verified + proxy + subscription + coalesce(valuation[0]::DOUBLE, 0) DESC, high DESC NULLS LAST, tokens DESC,
                 scope_key.host ASC NULLS LAST, scope_key.workspace ASC NULLS LAST,
                 scope_key.repo ASC NULLS LAST, scope_key.thread_id ASC NULLS LAST,
                 scope_key.harness ASC NULLS LAST, scope_key.model ASC NULLS LAST) AS rank
    FROM hourly_costs
    QUALIFY rank <= 5
)
