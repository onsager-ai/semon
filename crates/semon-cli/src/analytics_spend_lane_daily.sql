WITH lane_window AS (
    SELECT epoch_ms($1::BIGINT) AS cutoff, epoch_ms($5::BIGINT) AS starts,
           epoch_ms($6::BIGINT) AS ends
)
/* spend facts */
, day_scopes AS (
    SELECT strftime(date_trunc('day', p.ts), '%Y-%m-%d') AS day, scope,
           json_array(day, json_array(
               sum(exact) FILTER (WHERE NOT is_turn),
               sum(usd) FILTER (WHERE NOT is_turn AND NOT cache_unknown),
               sum(usd) FILTER (WHERE is_turn),
               sum(usd) FILTER (WHERE NOT cache_unknown),
               coalesce(sum(tokens), 0), coalesce(sum(tokens) FILTER (WHERE usd IS NULL), 0),
               coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NOT NULL), 0),
               coalesce(sum(row_count) FILTER (WHERE NOT is_turn AND usd IS NULL), 0),
               sum(estimate), sum(cache_low), sum(cache_high),
               coalesce(sum(tokens) FILTER (WHERE cache_unknown), 0),
               count(*) FILTER (WHERE cache_unknown), count(*), NULL
           ), sum(metered_proxy), sum(subscription_list)) AS amounts
    FROM spend_facts p CROSS JOIN lane_window w
    WHERE p.ts >= w.starts AND p.ts < least(w.cutoff, w.ends)
    GROUP BY day, scope
)
SELECT 'lane_scope' AS section,
       json_array(scope.host, scope.workspace, scope.repo, scope.thread_id, scope.native,
                  list(amounts ORDER BY day))::VARCHAR AS payload
FROM day_scopes GROUP BY scope
