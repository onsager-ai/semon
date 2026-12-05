, day_usage AS (
    SELECT DISTINCT lane_key FROM priced_raw WHERE lane_key IS NOT NULL AND ts <= epoch_ms(CAST($1 AS BIGINT))
), lane_hosts AS (
    SELECT lane_key, lower(coalesce(json_extract_string(hosts, concat('/', lane_key.machine)),
           m.display_name, lane_key.machine)) AS host
    FROM day_usage LEFT JOIN dim_machine m ON m.machine_key = lane_key.machine CROSS JOIN bounds
), lane_links AS (
    SELECT DISTINCT host, lane_key.native_id AS native_id, lane_key.thread AS thread FROM lane_hosts
), lane_workspaces AS (
    SELECT l.*, coalesce(st.workspace_root, tt.workspace_root) AS workspace_root,
           coalesce(st.repo_key, tt.repo_key) AS linked_repo
    FROM lane_links l
    LEFT JOIN step_threads st ON st.host = l.host AND st.native_session_id = l.native_id
    LEFT JOIN turn_threads tt ON tt.host = l.host AND tt.thread_id = l.thread
), lanes_today AS (
    SELECT lane_key, coalesce(
             CASE WHEN workspace_root IS NOT NULL THEN json_extract_string(lanes,
                 concat('/projects/', replace(replace(host, '~', '~0'), '/', '~1'), ':',
                     replace(replace(workspace_root, '~', '~0'), '/', '~1'))) END,
             json_extract_string(lanes, concat('/repos/', replace(replace(repo_key, '~', '~0'), '/', '~1'))),
             json_extract_string(lanes, concat('/repos/', replace(split_part(repo_key, '/', -1), '~', '~0'))),
             'unattributed'
           ) AS lane
    FROM (
        SELECT u.lane_key, u.host, w.workspace_root,
               coalesce(CASE WHEN u.lane_key.repo <> 'unknown' THEN u.lane_key.repo END,
                        w.linked_repo, u.lane_key.repo) AS repo_key
        FROM lane_hosts u JOIN lane_workspaces w ON w.host = u.host
            AND w.native_id IS NOT DISTINCT FROM u.lane_key.native_id
            AND w.thread IS NOT DISTINCT FROM u.lane_key.thread
    ) attributed CROSS JOIN spend_bounds
)
