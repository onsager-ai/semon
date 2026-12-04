SELECT machine_key, run_id, thread_id, ordinal, status, executed_model,
       epoch_ms(started_at) AS started_ms, epoch_ms(completed_at) AS completed_ms, duration_ms
FROM fact_t3_run
WHERE coalesce(started_at, requested_at) >= to_timestamp(CAST(? AS DOUBLE) / 1000)
ORDER BY coalesce(started_at, requested_at) DESC, machine_key, run_id
LIMIT 10000
