SELECT machine_key, epoch_ms(coverage_start_at), epoch_ms(latest_interaction_at),
       epoch_ms(latest_run_at), epoch_ms(materialized_at)
FROM dim_t3_source
WHERE $1::VARCHAR IS NULL OR machine_key = $1
ORDER BY machine_key
