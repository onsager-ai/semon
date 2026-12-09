-- Bind [qualified_native_session_uid, inclusive_utc_start, exclusive_utc_end].
-- This is usage for one selected native conversation, at planner-response grain.
-- UTC bounds are RFC 3339 strings. Count each counter's coverage alongside its sum.
SELECT executed_model, count(*) AS planner_responses,
       count(input_tokens) AS observed_inputs, sum(input_tokens) AS input_tokens,
       count(cache_read_tokens) AS observed_cache_reads, sum(cache_read_tokens) AS cache_read_tokens,
       count(output_tokens) AS observed_outputs, sum(output_tokens) AS output_tokens,
       count(p.usd_est) AS priced_responses, sum(p.usd_est) AS usd_est
FROM fact_antigravity_transcript_step t
JOIN v_transcript_step_cost p USING (dt, session_uid, step_index)
WHERE session_uid = CAST(? AS VARCHAR)
  AND t.observed_at >= CAST(? AS TIMESTAMPTZ)
  AND t.observed_at < CAST(? AS TIMESTAMPTZ)
  AND step_kind = 'planner_response'
GROUP BY executed_model
ORDER BY executed_model;
