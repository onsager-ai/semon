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
), explicit_hosts AS (
    SELECT h.machine_key, h.host FROM (
        SELECT unnest(CAST($5 AS STRUCT(machine_key VARCHAR, host VARCHAR)[])) AS h
    )
), known_hosts AS (
    SELECT coalesce(h.machine_key, m.machine_key) AS machine_key,
           lower(trim(coalesce(h.host, m.display_name, m.machine_key))) AS host
    FROM dim_machine m FULL JOIN explicit_hosts h ON h.machine_key = m.machine_key
), session_hosts AS (
    SELECT s.session_uid, s.harness_key AS harness, s.native_session_id, s.step_coverage,
           coalesce(m.host, lower(trim(s.machine_key))) AS host
    FROM dim_session s LEFT JOIN known_hosts m USING (machine_key)
    WHERE s.harness_key IN ('claude', 'codex', 'antigravity', 'copilot')
      AND s.session_uid IN (
          SELECT session_uid FROM step_scan
          UNION SELECT session_uid FROM compaction_scan
          UNION SELECT session_uid FROM turn_scan
      )
), eligible AS (
    SELECT * FROM session_hosts
    WHERE (CAST($6 AS VARCHAR) IS NULL OR host = CAST($6 AS VARCHAR))
      AND (CAST($7 AS VARCHAR) IS NULL OR harness = CAST($7 AS VARCHAR))
), steps AS (
    SELECT s.* FROM step_scan s JOIN eligible e USING (session_uid)
    WHERE e.harness = 'claude' OR (e.harness = 'codex' AND e.step_coverage = 'response')
), compactions AS (
    SELECT c.*, e.harness = 'codex' AS infer_pre_tokens
    FROM compaction_scan c JOIN eligible e USING (session_uid)
    WHERE e.harness IN ('claude', 'codex', 'copilot')
),
