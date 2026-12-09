WITH native_links AS (
    SELECT lower(ltrim(rtrim(r.machine_key))) AS host,
           IF(r.provider = 'claudeAgent', 'claude', r.provider) AS provider,
           r.native_session_id, r.thread_id
    FROM fact_t3_run r
    WHERE r.native_session_id IS NOT NULL
    QUALIFY row_number() OVER (
        PARTITION BY lower(ltrim(rtrim(r.machine_key))),
                     IF(r.provider = 'claudeAgent', 'claude', r.provider), r.native_session_id
        ORDER BY r.requested_at DESC, r.machine_key, r.run_id
    ) = 1
)
SELECT host, provider, native_session_id, thread_id FROM native_links
WHERE $1::BIGINT = 1 OR host > $2::VARCHAR
   OR (host = $2::VARCHAR AND (native_session_id > $3::VARCHAR
       OR (native_session_id = $3::VARCHAR AND (($4::VARCHAR IS NULL AND provider IS NOT NULL)
           OR provider > $4::VARCHAR))))
ORDER BY host, native_session_id, provider NULLS FIRST LIMIT 4000
