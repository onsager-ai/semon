-- Use the producer's pending and yielded event keys to seek directly into
-- the native event rows. The caller checks that the winner is in the last turn.
WITH members AS MATERIALIZED (
    SELECT m.source,f.file_id,f.pending,f.yields,f.cwd,d.harness,d.native_id,p.pos AS end
    FROM lineage_member m
    CROSS JOIN dim_session d USING(source)
    CROSS JOIN warehouse_current c USING(source)
    CROSS JOIN warehouse_prefix p ON p.source=m.source AND p.superseded=0
    CROSS JOIN files f ON f.path=c.path AND f.resume_at=p.pos
    WHERE m.component=?1
), running AS (
    SELECT m.source,m.file_id,m.end,call.value AS seq,0 AS yielded
    FROM members m CROSS JOIN json_each(m.pending) call
    UNION ALL
    SELECT m.source,m.file_id,m.end,call.value,1
    FROM members m CROSS JOIN json_each(m.yields) call
)
SELECT coalesce(r.ts,-9223372036854775808),r.source,r.pos,r.block,r.occurrence,
       CASE WHEN call.yielded THEN 'exec_command' ELSE coalesce(e.n,'tool') END,e.t,e.b,m.cwd
FROM running call
CROSS JOIN events e ON e.file_id=call.file_id AND e.extra=0 AND e.seq=call.seq
CROSS JOIN fact_record r ON r.source=call.source AND r.pos=e.o AND r.block=0 AND NOT r.gap
CROSS JOIN members m ON m.source=call.source
CROSS JOIN fact_tool_call c ON c.source=call.source AND c.pos=r.pos AND c.block=e.b AND c.call_id=e.id
WHERE e.k='tool' AND r.pos<call.end
  AND (SELECT count(*) FROM fact_tool_call a WHERE a.source=c.source AND a.pos=c.pos AND a.block=c.block)=1
  AND (SELECT count(*) FROM fact_tool_call a INDEXED BY tool_call_identity
       WHERE a.source=c.source AND a.call_id=c.call_id AND a.pos<call.end)=1
  AND NOT EXISTS (
      SELECT 1 FROM fact_tool_result answer INDEXED BY tool_result_identity
      WHERE answer.source=c.source AND answer.call_id=c.call_id AND answer.pos<call.end
        AND answer.call_pos=c.pos AND answer.call_block=c.block
        AND (answer.flags & ?2=0 OR answer.kind IN ('yield_closed','yield_poll_wrapper'))
  )
  AND NOT EXISTS (
      SELECT 1 FROM fact_relation_observation edge
      CROSS JOIN members old ON old.source=edge.source AND edge.pos<old.end
      CROSS JOIN dim_session d ON d.source=old.source AND d.lineage
      CROSS JOIN fact_record original ON original.source=old.source AND original.uuid=r.uuid AND original.pos<old.end
      WHERE r.uuid IS NOT NULL AND m.harness='claude' AND m.source<>old.source
        AND edge.target=m.native_id AND edge.kind='continued-in'
  )
ORDER BY 1 DESC,2 DESC,3 DESC,e.b DESC,5 DESC,call.yielded DESC LIMIT 1;
