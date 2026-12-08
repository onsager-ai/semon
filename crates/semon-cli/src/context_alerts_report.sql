latest_calls AS (
    SELECT session_uid, ts, context_tokens,
           max(context_tokens) OVER (PARTITION BY session_uid) AS peak
    FROM steps
    QUALIFY row_number() OVER (PARTITION BY session_uid ORDER BY ts DESC, step_uid DESC) = 1
), events AS (
    SELECT session_uid, uid, ts_ms, trigger, pre_tokens, pre_tokens_source,
           post_refill_tokens, early, storm
    FROM context_points WHERE kind = 'compaction'
), event_counts AS (
    SELECT session_uid, count(*) AS compaction_count, bool_or(early) AS early, bool_or(storm) AS storm
    FROM events GROUP BY session_uid
), observed_turns AS (
    SELECT DISTINCT t.session_uid FROM turn_scan t JOIN eligible e USING (session_uid)
    WHERE e.harness = 'antigravity'
), observed AS (
    SELECT e.session_uid, e.host, e.harness, e.native_session_id, c.ts AS latest_at,
           c.context_tokens AS latest_tokens, c.peak AS peak_tokens,
           coalesce(b.compaction_count, 0) AS compaction_count,
           coalesce(b.early, false) AS early, coalesce(b.storm, false) AS storm,
           coalesce(c.context_tokens >= CAST($9 AS BIGINT)
                    AND c.context_tokens < CAST($10 AS BIGINT), false) AS high,
           coalesce(c.context_tokens >= CAST($10 AS BIGINT), false) AS critical
    FROM eligible e LEFT JOIN latest_calls c USING (session_uid)
    LEFT JOIN event_counts b USING (session_uid)
    LEFT JOIN observed_turns t USING (session_uid)
    WHERE (c.session_uid IS NOT NULL OR b.session_uid IS NOT NULL OR t.session_uid IS NOT NULL)
      AND (CAST($8 AS BIGINT) IS NULL OR c.context_tokens >= CAST($8 AS BIGINT))
), latest_runs AS (
    SELECT o.session_uid, o.host, lower(ltrim(rtrim(r.thread_id))) AS thread_key
    FROM observed o JOIN fact_t3_run r
      ON o.host = lower(ltrim(rtrim(r.machine_key))) AND r.native_session_id = o.native_session_id
     AND if(r.provider = 'claudeAgent', 'claude', r.provider) = o.harness
    WHERE o.harness IN ('codex', 'claude')
      AND epoch_ms(r.requested_at) < CAST($4 AS BIGINT)
    QUALIFY row_number() OVER (
        PARTITION BY o.session_uid ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
), direct_threads AS (
    SELECT lower(ltrim(rtrim(t.machine_key))) AS host,
           lower(ltrim(rtrim(t.thread_id))) AS thread_key, t.thread_id
    FROM dim_t3_thread t
    SEMI JOIN latest_runs r
      ON r.host = lower(ltrim(rtrim(t.machine_key)))
     AND r.thread_key = lower(ltrim(rtrim(t.thread_id)))
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(t.machine_key))), lower(ltrim(rtrim(t.thread_id)))
        ORDER BY t.updated_at DESC NULLS LAST, t.machine_key, t.thread_id
    ) = 1
), attributed AS (
    SELECT o.*, t.thread_id
    FROM observed o LEFT JOIN latest_runs r USING (session_uid)
    LEFT JOIN direct_threads t ON t.host = r.host AND t.thread_key = r.thread_key
), visible_events AS (
    SELECT e.session_uid, e.uid, e.ts_ms, e.early,
           struct_pack(compaction_uid := e.uid, session_uid := e.session_uid,
               host := a.host, thread_id := a.thread_id,
               occurred_at := strftime(epoch_ms(e.ts_ms), '%Y-%m-%dT%H:%M:%S.%gZ'),
               trigger := e.trigger, pre_tokens := e.pre_tokens,
               pre_tokens_source := e.pre_tokens_source, post_refill_tokens := e.post_refill_tokens,
               early := e.early, storm := e.storm) AS payload
    FROM events e JOIN attributed a USING (session_uid)
), last_events AS (
    SELECT session_uid, payload FROM visible_events
    QUALIFY row_number() OVER (PARTITION BY session_uid ORDER BY ts_ms DESC, uid) = 1
), capped_sessions AS (
    SELECT a.session_uid, a.latest_tokens, a.critical, a.high,
           struct_pack(session_uid := a.session_uid, host := a.host, harness := a.harness,
               thread_id := a.thread_id, latest_context_tokens := a.latest_tokens,
               peak_context_tokens := a.peak_tokens,
               latest_context_at := strftime(epoch_ms(epoch_ms(a.latest_at)), '%Y-%m-%dT%H:%M:%S.%gZ'),
               compaction_count := a.compaction_count,
               alert_reasons := list_value(
                   CASE WHEN a.critical THEN 'critical_context' WHEN a.high THEN 'high_context' END,
                   CASE WHEN a.storm THEN 'compaction_storm' END,
                   CASE WHEN a.early THEN 'early_compaction' END
               ),
               last_compaction := b.payload) AS payload
    FROM attributed a LEFT JOIN last_events b USING (session_uid)
    WHERE a.critical OR a.high OR a.storm OR a.early
    ORDER BY a.critical DESC, a.high DESC, a.latest_tokens DESC NULLS LAST, a.session_uid
    LIMIT CAST($11 AS BIGINT)
), capped_events AS (
    SELECT uid, ts_ms, payload FROM visible_events
    ORDER BY ts_ms DESC, uid
    LIMIT CAST($11 AS BIGINT)
)
SELECT
    count(*) FILTER (WHERE high OR critical OR storm OR early) AS alerting_sessions,
    count(*) FILTER (WHERE high) AS high_context_sessions,
    count(*) FILTER (WHERE critical) AS critical_context_sessions,
    count(*) FILTER (WHERE storm) AS storm_sessions,
    (SELECT count(*) FROM visible_events WHERE early) AS early_compactions,
    (SELECT count(*) FROM visible_events) AS compactions,
    count(*) FILTER (WHERE harness = 'claude') AS claude,
    count(*) FILTER (WHERE harness = 'codex') AS codex,
    count(*) FILTER (WHERE harness = 'antigravity') AS antigravity,
    count(*) FILTER (WHERE harness = 'copilot') AS copilot,
    (SELECT coalesce(to_json(list(payload ORDER BY critical DESC, high DESC,
        latest_tokens DESC NULLS LAST, session_uid))::VARCHAR, '[]') FROM capped_sessions) AS sessions,
    (SELECT coalesce(to_json(list(payload ORDER BY ts_ms DESC, uid))::VARCHAR, '[]')
     FROM capped_events) AS compactions_list
FROM observed
