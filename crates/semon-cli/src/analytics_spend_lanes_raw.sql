, day_usage AS (
    SELECT DISTINCT p.id, p.is_turn, s.host,
           CASE WHEN NOT p.is_turn AND p.harness_key = 'codex' THEN s.native_session_id END AS native_session_id,
           p.thread_id, CASE WHEN p.is_turn THEN s.repo_key ELSE p.repo_key END AS repo_key
    FROM priced p JOIN sessions s ON s.session_uid = p.session_uid CROSS JOIN bounds
    WHERE p.dt = CAST($8 AS VARCHAR) AND p.ts >= today
      AND (NOT p.is_turn OR s.harness_key = 'antigravity')
), lanes_today AS (
    SELECT id, is_turn, coalesce(
             CASE WHEN workspace_root IS NOT NULL THEN json_extract_string(lanes,
                 concat('/projects/', replace(replace(host, '~', '~0'), '/', '~1'), ':',
                     replace(replace(workspace_root, '~', '~0'), '/', '~1'))) END,
             json_extract_string(lanes, concat('/repos/', replace(replace(repo_key, '~', '~0'), '/', '~1'))),
             json_extract_string(lanes, concat('/repos/', replace(split_part(repo_key, '/', -1), '~', '~0'))),
             'unattributed'
           ) AS lane
    FROM (
        SELECT u.id, u.is_turn, u.host, coalesce(st.workspace_root, tt.workspace_root) AS workspace_root,
               coalesce(CASE WHEN u.repo_key <> 'unknown' THEN u.repo_key END,
                        st.repo_key, tt.repo_key, u.repo_key) AS repo_key
        FROM day_usage u
        LEFT JOIN step_threads st ON st.host = u.host AND st.native_session_id = u.native_session_id
        LEFT JOIN turn_threads tt ON tt.host = u.host AND tt.thread_id = u.thread_id
    ) attributed CROSS JOIN spend_bounds
)
