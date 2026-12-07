compaction_windows AS (
    SELECT *, COALESCE(
        lead(ts_ms, 2) OVER chronological - ts_ms <= 900000
        OR lead(ts_ms) OVER chronological - lag(ts_ms) OVER chronological <= 900000
        OR ts_ms - lag(ts_ms, 2) OVER chronological <= 900000,
        false
    ) AS storm
    FROM compactions
    WINDOW chronological AS (PARTITION BY session_uid ORDER BY ts_ms NULLS LAST, compaction_uid)
), timeline AS (
    SELECT session_uid, step_uid AS uid, epoch_ms(ts) AS ts_ms, 'step' AS kind, context_tokens,
        CAST(NULL AS VARCHAR) AS trigger, CAST(NULL AS BIGINT) AS pre_tokens,
        CAST(NULL AS BOOLEAN) AS storm, false AS infer_pre_tokens
    FROM steps
    UNION ALL
    SELECT session_uid, compaction_uid, ts_ms, 'compaction', CAST(NULL AS BIGINT), trigger, pre_tokens, storm, infer_pre_tokens
    FROM compaction_windows
), measured AS (
    SELECT *,
        max(context_tokens) OVER (PARTITION BY session_uid) AS peak_context_tokens,
        first_value(CASE WHEN ts_ms IS NOT NULL THEN context_tokens END IGNORE NULLS) OVER (
            PARTITION BY session_uid ORDER BY ts_ms NULLS LAST, kind DESC, uid
            ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING
        ) AS next_context_tokens,
        CASE WHEN infer_pre_tokens AND pre_tokens IS NULL THEN
            last_value(CASE WHEN ts_ms IS NOT NULL THEN context_tokens END IGNORE NULLS) OVER (
                PARTITION BY session_uid ORDER BY ts_ms NULLS LAST, kind DESC, uid
                ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
            )
        END AS preceding_context_tokens
    FROM timeline
), context_points AS (
    SELECT session_uid, uid, ts_ms, kind, context_tokens, trigger,
        coalesce(pre_tokens, preceding_context_tokens) AS pre_tokens,
        CASE
            WHEN pre_tokens IS NOT NULL THEN 'recorded'
            WHEN preceding_context_tokens IS NOT NULL THEN 'preceding_step'
            ELSE 'unknown'
        END AS pre_tokens_source,
        CASE WHEN kind = 'compaction' AND ts_ms IS NOT NULL THEN next_context_tokens END AS post_refill_tokens,
        CASE WHEN kind = 'compaction' THEN
            COALESCE(trigger = 'auto' AND CAST(coalesce(pre_tokens, preceding_context_tokens) AS HUGEINT) * 2 < peak_context_tokens, false)
        END AS early,
        storm
    FROM measured
),
