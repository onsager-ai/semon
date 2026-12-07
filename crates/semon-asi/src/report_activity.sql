CREATE MACRO report_activity(now_ms, hosts, to_dt) AS TABLE (
WITH activity_bounds AS (
    SELECT hosts AS host_map, epoch_ms(now_ms::BIGINT) AS now_utc,
           strftime(now_utc - INTERVAL '7 days', '%Y-%m-%d') AS week_edge,
           epoch_ms(now_utc - INTERVAL '7 days') AS week_ms,
           epoch_ms(now_utc - INTERVAL '24 hours') AS day_ms
), slices AS (
    SELECT lower(coalesce(json_extract_string(host_map, concat('/', a.machine_key)),
           m.display_name, a.machine_key)) AS host, a.*,
           (epoch_ms(min_ts) < week_ms AND epoch_ms(max_ts) >= week_ms)
           OR (epoch_ms(min_ts) < day_ms AND epoch_ms(max_ts) >= day_ms)
           OR (epoch_ms(min_ts) <= now_ms AND epoch_ms(max_ts) > now_ms) AS partial_day
    FROM agg_session_activity a LEFT JOIN dim_machine m USING (machine_key)
    CROSS JOIN activity_bounds
    WHERE a.dt BETWEEN week_edge AND to_dt AND (has_step OR has_turn)
), events AS (
    SELECT host, provider, session_uid, epoch_ms(epoch_ms(max_ts)) AS ts, exclusive_non_ag_step_count AS steps, turn_count AS turns
    FROM slices WHERE NOT partial_day
    UNION ALL
    SELECT host, provider, session_uid, epoch_ms(unnest(event_ms)), has_step::BIGINT, has_turn::BIGINT
    FROM slices WHERE partial_day
), recent_activity AS (
    SELECT host, provider,
           count(DISTINCT session_uid) FILTER (WHERE in_day) AS sessions_24h,
           count(DISTINCT session_uid) FILTER (WHERE in_week) AS sessions_7d,
           coalesce(sum(steps) FILTER (WHERE in_day), 0) AS steps_24h,
           coalesce(sum(steps) FILTER (WHERE in_week), 0) AS steps_7d,
           coalesce(sum(turns) FILTER (WHERE in_day), 0) AS turns_24h,
           coalesce(sum(turns) FILTER (WHERE in_week), 0) AS turns_7d,
           max(ts) FILTER (WHERE steps > 0) AS last_step,
           max(ts) FILTER (WHERE turns > 0) AS last_turn
    FROM (
        SELECT e.*, ts >= now_utc - INTERVAL '24 hours' AS in_day,
               ts >= now_utc - INTERVAL '7 days' AS in_week
        FROM events e CROSS JOIN activity_bounds WHERE ts <= now_utc
    ) windows
    GROUP BY host, provider
), daily_activity AS (
    SELECT lower(coalesce(json_extract_string(host_map, concat('/', a.machine_key)),
           m.display_name, a.machine_key)) AS host, a.provider,
           epoch_ms(epoch_ms(max(a.last_step) FILTER (WHERE a.dt < week_edge))) AS last_step,
           epoch_ms(epoch_ms(max(a.last_turn) FILTER (WHERE a.dt < week_edge))) AS last_turn,
           epoch_ms(epoch_ms(max(a.last_ingest))) AS last_ingest
    FROM agg_activity_daily a LEFT JOIN dim_machine m USING (machine_key)
    CROSS JOIN activity_bounds WHERE a.dt <= to_dt
    GROUP BY host, a.provider
)
SELECT host, provider, coalesce(sessions_24h, 0) AS sessions_24h, coalesce(sessions_7d, 0) AS sessions_7d,
       coalesce(steps_24h, 0) AS steps_24h, coalesce(steps_7d, 0) AS steps_7d,
       coalesce(turns_24h, 0) AS turns_24h, coalesce(turns_7d, 0) AS turns_7d,
       greatest(r.last_step, d.last_step) AS last_step,
       greatest(r.last_turn, d.last_turn) AS last_turn, d.last_ingest
FROM recent_activity r FULL JOIN daily_activity d USING (host, provider)
)
