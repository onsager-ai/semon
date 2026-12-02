-- The consuming query supplies members (source and committed end), and the
-- pending policy from the same runtime observation used for the transcript.
WITH tool_calls AS (
    SELECT c.*,m.end FROM members m
    CROSS JOIN fact_tool_call c ON c.source=m.source AND c.pos<m.end
    WHERE c.tool IS NOT NULL AND c.call_id IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM fact_tool_result r INDEXED BY tool_result_identity
        WHERE r.source=c.source AND r.call_id=c.call_id AND r.pos<m.end
          AND r.call_pos=c.pos AND r.call_block=c.block AND r.kind='yield_poll_wrapper')
), tool_states AS (
    SELECT c.source,c.pos,c.block,c.occurrence,
           (SELECT r.failed AND r.flags & :unknown=0
            FROM fact_tool_result r INDEXED BY tool_result_identity
            WHERE r.source=c.source AND r.call_id=c.call_id AND r.pos<c.end
              AND r.call_pos=c.pos AND r.call_block=c.block
              AND r.kind NOT IN ('yield_poll','yield_poll_wrapper') AND r.flags & :ack=0
            ORDER BY (r.flags & :unknown=0) DESC,
              coalesce(r.ts,-9223372036854775808) DESC,r.pos DESC,r.block DESC,r.occurrence DESC
            LIMIT 1) AS failed,
           :pending AND CASE WHEN EXISTS (
      SELECT 1 FROM fact_tool_result y INDEXED BY tool_result_identity
      WHERE y.source=c.source AND y.call_id=c.call_id AND y.pos<c.end
        AND y.call_pos=c.pos AND y.call_block=c.block AND y.kind='yield_started'
    ) THEN (NOT :work OR EXISTS (
      SELECT 1 FROM fact_tool_result y INDEXED BY tool_result_identity
      WHERE y.source=c.source AND y.call_id=c.call_id AND y.pos<c.end
        AND y.call_pos=c.pos AND y.call_block=c.block AND y.kind='yield_closed'
    )) ELSE (json_type(:boundary)='null' OR (
      coalesce((SELECT r.ts FROM fact_record r WHERE r.source=c.source AND r.pos=c.pos AND r.block=0 AND NOT r.gap),
        (SELECT r.ts FROM fact_record r WHERE r.source=c.source AND r.pos<c.pos AND r.ts IS NOT NULL AND NOT r.gap ORDER BY r.pos DESC LIMIT 1),
        -9223372036854775808),c.source,c.pos
    ) < (json_extract(:boundary,'$[0]'),json_extract(:boundary,'$[1]'),json_extract(:boundary,'$[2]'))) END AS unfinished
    FROM tool_calls c
    WHERE (SELECT count(*) FROM fact_tool_call a WHERE a.source=c.source AND a.pos=c.pos AND a.block=c.block)=1
      AND (SELECT count(*) FROM fact_tool_call a INDEXED BY tool_call_identity
           WHERE a.source=c.source AND a.call_id=c.call_id AND a.pos<c.end)=1
),
