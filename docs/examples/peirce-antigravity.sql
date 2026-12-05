-- Bind [inclusive_utc_start, exclusive_utc_end, origin, thread_id, instance_id, selected_model].
-- UTC bounds are RFC 3339 strings. Three null identity fields select all local threads.
-- A null selected_model includes all selections.
WITH bounds AS (
    SELECT CAST(? AS TIMESTAMPTZ) AS from_utc, CAST(? AS TIMESTAMPTZ) AS until_utc,
           CAST(? AS VARCHAR) AS origin, CAST(? AS VARCHAR) AS thread_id,
           CAST(? AS VARCHAR) AS instance_id, CAST(? AS VARCHAR) AS selected_model
), sessions AS (
    SELECT session_uid, machine_key, native_session_id, trajectory_id,
           thread_id, provider_instance_id, thread_created_at, thread_updated_at,
           thread_selected_model
    FROM dim_session
    WHERE harness_key = 'antigravity'
), run_stats AS (
    SELECT r.session_uid, count(r.ended_at) AS completed_runs,
           count(*) FILTER (WHERE r.ended_at IS NULL) AS unplaced_runs,
           count(r.duration_ms) AS timed_runs,
           min(r.started_at) FILTER (WHERE r.ended_at IS NOT NULL) AS first_run_start,
           max(r.ended_at) AS last_run_end,
           quantile_cont(r.duration_ms, 0.5) AS run_p50_ms,
           quantile_cont(r.duration_ms, 0.9) AS run_p90_ms
    FROM fact_antigravity_run r JOIN sessions s USING (session_uid) CROSS JOIN bounds b
    WHERE ((r.ended_at >= b.from_utc AND r.ended_at < b.until_utc) OR r.ended_at IS NULL)
      AND (b.selected_model IS NULL OR r.selected_model = b.selected_model)
      AND (
          (b.origin IS NULL AND b.thread_id IS NULL AND b.instance_id IS NULL)
          OR (s.machine_key = b.origin AND r.thread_id = b.thread_id AND r.provider_instance_id = b.instance_id)
      )
    GROUP BY r.session_uid
), ordered_turns AS (
    SELECT t.*, s.machine_key,
           count(*) OVER (
               PARTITION BY s.machine_key, t.thread_id, t.provider_instance_id, t.ended_at
           ) AS same_time,
           count(*) FILTER (WHERE t.ended_at IS NULL) OVER (
               PARTITION BY s.machine_key, t.thread_id, t.provider_instance_id
           ) AS unordered_turns
    FROM v_turn_cost t JOIN sessions s USING (session_uid) CROSS JOIN bounds b
    WHERE t.provider_turn_id IS NOT NULL
      AND (
          (b.origin IS NULL AND b.thread_id IS NULL AND b.instance_id IS NULL)
          OR (s.machine_key = b.origin AND t.thread_id = b.thread_id AND t.provider_instance_id = b.instance_id)
      )
), previous_selection AS (
    SELECT *,
           lag(selected_model) OVER (
               PARTITION BY machine_key, thread_id, provider_instance_id ORDER BY ended_at, turn_uid
           ) AS previous_model,
           lag(same_time) OVER (
               PARTITION BY machine_key, thread_id, provider_instance_id ORDER BY ended_at, turn_uid
           ) AS previous_same_time
    FROM ordered_turns
), turn_stats AS (
    SELECT t.session_uid, count(*) AS completed_turns,
           count(t.duration_ms) AS timed_turns,
           min(t.started_at) AS first_turn_start, max(t.ended_at) AS last_turn_end,
           quantile_cont(t.duration_ms, 0.5) AS turn_p50_ms,
           quantile_cont(t.duration_ms, 0.9) AS turn_p90_ms,
           count(t.selected_model) AS selected_model_turns,
           count(t.executed_model) AS executed_model_turns,
           count(*) FILTER (WHERE t.comparable) AS comparable_selection_pairs,
           count(*) FILTER (WHERE t.comparable AND t.selected_model <> t.previous_model) AS selected_model_switches,
           count(*) FILTER (WHERE t.usage_status = 'complete') AS complete_main_agent_turns,
           count(t.input_tokens) AS input_observed_turns, sum(t.input_tokens) AS observed_input_tokens,
           count(t.output_tokens) AS output_observed_turns, sum(t.output_tokens) AS observed_output_tokens,
           count(t.cached_input_tokens) AS cached_observed_turns, sum(t.cached_input_tokens) AS observed_cached_input_tokens,
           count(t.cache_creation_tokens) AS creation_observed_turns, sum(t.cache_creation_tokens) AS observed_cache_creation_tokens,
           count(t.reasoning_tokens) AS reasoning_observed_turns, sum(t.reasoning_tokens) AS observed_reasoning_tokens,
           count(t.usd_est) AS priced_turns, sum(t.usd_est) AS observed_estimated_usd
    FROM (
        SELECT *,
               unordered_turns = 0 AND same_time = 1 AND previous_same_time = 1
                   AND selected_model IS NOT NULL AND previous_model IS NOT NULL AS comparable
        FROM previous_selection
    ) t CROSS JOIN bounds b
    WHERE t.ended_at >= b.from_utc AND t.ended_at < b.until_utc
      AND (b.selected_model IS NULL OR t.selected_model = b.selected_model)
    GROUP BY t.session_uid
), unplaced_turns AS (
    SELECT t.session_uid, count(*) AS count_unplaced
    FROM ordered_turns t CROSS JOIN bounds b
    WHERE t.ended_at IS NULL
      AND (b.selected_model IS NULL OR t.selected_model = b.selected_model)
    GROUP BY t.session_uid
)
SELECT s.*,
       coalesce(r.completed_runs, 0) AS completed_runs,
       coalesce(r.unplaced_runs, 0) AS unplaced_runs,
       coalesce(r.timed_runs, 0) AS timed_runs,
       r.first_run_start, r.last_run_end, r.run_p50_ms, r.run_p90_ms,
       coalesce(t.completed_turns, 0) AS completed_turns,
       coalesce(u.count_unplaced, 0) AS unplaced_turns,
       coalesce(t.timed_turns, 0) AS timed_turns,
       t.first_turn_start, t.last_turn_end, t.turn_p50_ms, t.turn_p90_ms,
       coalesce(t.selected_model_turns, 0) AS selected_model_turns,
       coalesce(t.executed_model_turns, 0) AS executed_model_turns,
       coalesce(t.comparable_selection_pairs, 0) AS comparable_selection_pairs,
       coalesce(t.selected_model_switches, 0) AS selected_model_switches,
       coalesce(t.complete_main_agent_turns, 0) AS complete_main_agent_turns,
       coalesce(t.input_observed_turns, 0) AS input_observed_turns, t.observed_input_tokens,
       coalesce(t.output_observed_turns, 0) AS output_observed_turns, t.observed_output_tokens,
       coalesce(t.cached_observed_turns, 0) AS cached_observed_turns, t.observed_cached_input_tokens,
       coalesce(t.creation_observed_turns, 0) AS creation_observed_turns, t.observed_cache_creation_tokens,
       coalesce(t.reasoning_observed_turns, 0) AS reasoning_observed_turns, t.observed_reasoning_tokens,
       coalesce(t.priced_turns, 0) AS priced_turns, t.observed_estimated_usd
FROM sessions s
LEFT JOIN run_stats r USING (session_uid)
LEFT JOIN turn_stats t USING (session_uid)
LEFT JOIN unplaced_turns u USING (session_uid)
CROSS JOIN bounds b
WHERE (b.origin IS NULL AND b.thread_id IS NULL AND b.instance_id IS NULL AND b.selected_model IS NULL)
   OR r.session_uid IS NOT NULL OR t.session_uid IS NOT NULL OR u.session_uid IS NOT NULL
ORDER BY s.session_uid
