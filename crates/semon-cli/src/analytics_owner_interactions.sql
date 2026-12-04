WITH observations AS (
    SELECT machine_key, epoch_ms(hour_start) AS observed_ms, typed_messages,
           user_input_answered, user_input_issued, secret_prompts, secret_saved,
           0 AS wait_prompts
    FROM fact_t3_owner_interaction_hour
    WHERE $1::VARCHAR IS NULL OR machine_key = $1

    UNION ALL

    SELECT machine_key, epoch_ms(issued_at), 0, 0, 0, 0, 0, 1
    FROM fact_t3_wait
    WHERE kind IN ('user_input', 'approval')
      AND ($1::VARCHAR IS NULL OR machine_key = $1)
), buckets AS (
    SELECT *, observed_ms >= $2::BIGINT AND observed_ms < $3::BIGINT AS hourly
    FROM observations
)
SELECT machine_key, hourly,
       epoch_ms(date_trunc(CASE WHEN hourly THEN 'hour' ELSE 'day' END,
                           epoch_ms(observed_ms))) AS bucket_ms,
       sum(typed_messages), sum(user_input_answered), sum(user_input_issued),
       sum(secret_prompts), sum(secret_saved), sum(wait_prompts)
FROM buckets
GROUP BY machine_key, hourly, bucket_ms
