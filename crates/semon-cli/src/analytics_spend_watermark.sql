, spend_events AS (
    SELECT epoch_ms(ts) AS stamp, 'usage' AS kind FROM priced_raw
    /* activity watermark begin */
    UNION ALL
    SELECT unnest(event_ms), 'activity' FROM agg_session_activity
    WHERE dt IN ($8::VARCHAR, strftime(epoch_ms($1::BIGINT) - INTERVAL '1 day', '%Y-%m-%d'),
                 strftime(epoch_ms($1::BIGINT) - INTERVAL '7 days', '%Y-%m-%d'))
      AND (has_step OR has_turn)
    /* activity watermark end */
    UNION ALL
    SELECT epoch_ms(requested_at), 't3' FROM fact_t3_run
), spend_watermark AS (
    SELECT least(epoch_ms(date_trunc('hour', now_utc) + INTERVAL '1 hour'),
        min(stamp) FILTER (WHERE stamp >= epoch_ms(now_utc)) + 1,
        min(stamp) FILTER (WHERE kind = 'usage' AND stamp >= epoch_ms(yesterday_end)) + 86400001,
        min(stamp) FILTER (WHERE stamp >= epoch_ms(start_24h)) + 86400001,
        min(stamp) FILTER (WHERE stamp >= epoch_ms(start_7d)) + 604800001,
        min(stamp) FILTER (WHERE kind = 'usage' AND stamp >= epoch_ms(start_30d)) + 2592000001,
        CASE WHEN epoch_ms(quota_observed) + 3600001 > epoch_ms(now_utc)
             THEN epoch_ms(quota_observed) + 3600001 END
    ) AS next_boundary_ms
    FROM spend_bounds CROSS JOIN (SELECT NULL::BIGINT AS stamp, NULL::VARCHAR AS kind
                                 UNION ALL SELECT stamp, kind FROM spend_events) e
    GROUP BY now_utc, yesterday_end, start_24h, start_7d, start_30d, quota_observed
)
