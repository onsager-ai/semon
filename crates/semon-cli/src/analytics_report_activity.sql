, activity AS (
    SELECT * FROM report_activity($1::BIGINT, $2::VARCHAR, $4::VARCHAR)
)
