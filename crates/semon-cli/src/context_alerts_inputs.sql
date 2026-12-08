WITH step_scan AS (
    SELECT session_uid, step_uid, ts, context_tokens
    FROM fact_step
    WHERE dt BETWEEN CAST($1 AS VARCHAR) AND CAST($2 AS VARCHAR)
      AND epoch_ms(ts) >= CAST($3 AS BIGINT) AND epoch_ms(ts) < CAST($4 AS BIGINT)
), compaction_scan AS (
    SELECT session_uid, compaction_uid, epoch_ms(ts) AS ts_ms, trigger, pre_tokens
    FROM fact_compaction
    WHERE dt BETWEEN CAST($1 AS VARCHAR) AND CAST($2 AS VARCHAR)
      AND epoch_ms(ts) >= CAST($3 AS BIGINT) AND epoch_ms(ts) < CAST($4 AS BIGINT)
), turn_scan AS (
    SELECT session_uid
    FROM fact_turn
    WHERE dt BETWEEN CAST($1 AS VARCHAR) AND CAST($2 AS VARCHAR)
      AND epoch_ms(started_at) >= CAST($3 AS BIGINT) AND epoch_ms(started_at) < CAST($4 AS BIGINT)
), window_sessions AS (
    SELECT s.session_uid, s.machine_key, s.harness_key AS harness,
           s.native_session_id, s.step_coverage
    FROM dim_session s
    WHERE s.harness_key IN ('claude', 'codex', 'antigravity', 'copilot')
      AND s.session_uid IN (
          SELECT session_uid FROM step_scan
          UNION SELECT session_uid FROM compaction_scan
          UNION SELECT session_uid FROM turn_scan
      )
), host_labels AS (
    SELECT k.machine_key,
           ltrim(rtrim(json_extract_string(CAST($5 AS VARCHAR),
               concat('/', replace(replace(k.machine_key, '~', '~0'), '/', '~1'))))) AS override_label,
           ltrim(rtrim(m.display_name)) AS catalog_label
    FROM (SELECT DISTINCT machine_key FROM window_sessions) k
    LEFT JOIN dim_machine m USING (machine_key)
), known_hosts AS (
    SELECT machine_key, lower(CASE
        WHEN override_label <> '' THEN override_label
        WHEN catalog_label <> '' THEN catalog_label
        ELSE ltrim(rtrim(machine_key))
    END) AS host
    FROM host_labels
), eligible AS (
    SELECT s.session_uid, s.harness, s.native_session_id, s.step_coverage, h.host
    FROM window_sessions s JOIN known_hosts h USING (machine_key)
    WHERE (CAST($6 AS VARCHAR) IS NULL OR h.host = CAST($6 AS VARCHAR))
      AND (CAST($7 AS VARCHAR) IS NULL OR s.harness = CAST($7 AS VARCHAR))
), steps AS (
    SELECT s.* FROM step_scan s JOIN eligible e USING (session_uid)
    WHERE e.harness = 'claude' OR (e.harness = 'codex' AND e.step_coverage = 'response')
), compactions AS (
    SELECT c.*, e.harness = 'codex' AS infer_pre_tokens
    FROM compaction_scan c JOIN eligible e USING (session_uid)
    WHERE e.harness IN ('claude', 'codex', 'copilot')
),
