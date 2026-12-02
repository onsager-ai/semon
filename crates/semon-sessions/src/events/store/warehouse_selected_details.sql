-- Aggregate only the selected component's committed native facts. Use the
-- transcript's copy suppression and call/result identity rules before counting.
members AS MATERIALIZED (
    SELECT m.source,d.native_id,d.harness,p.pos AS end,p.revision
    FROM lineage_member root
    CROSS JOIN lineage_member m ON m.component=root.component
    CROSS JOIN dim_session d ON d.source=m.source
    CROSS JOIN warehouse_prefix p ON p.source=m.source AND p.superseded=0
    WHERE root.source=:owner
), copies AS MATERIALIZED (
    SELECT DISTINCT m.source AS target,old.source,old.end
    FROM members m
    CROSS JOIN fact_relation_observation edge ON edge.target=m.native_id AND edge.kind='continued-in'
    CROSS JOIN members old ON old.source=edge.source AND old.end>edge.pos
    CROSS JOIN dim_session d ON d.source=old.source AND d.lineage
    WHERE m.harness='claude' AND m.source<>old.source
), candidates AS (
    SELECT p.source,p.pos FROM members m CROSS JOIN fact_prompt p ON p.source=m.source AND p.pos<m.end
    UNION
    SELECT c.source,c.pos FROM members m CROSS JOIN fact_tool_call c ON c.source=m.source AND c.pos<m.end
    UNION
    SELECT o.source,o.pos FROM members m CROSS JOIN fact_operation o ON o.source=m.source AND o.pos<m.end
    UNION
    SELECT r.source,r.pos FROM members m CROSS JOIN fact_relay_receipt r ON r.source=m.source AND r.pos<m.end
    UNION
    SELECT s.source,s.pos FROM members m CROSS JOIN warehouse_signal s ON s.source=m.source AND s.pos<m.end
      AND s.revision<=m.revision AND (s.retired_revision IS NULL OR s.retired_revision>m.revision)
), visible AS MATERIALIZED (
    SELECT DISTINCT r.source,r.pos
    FROM candidates a
    CROSS JOIN fact_record r ON r.source=a.source AND r.pos=a.pos AND r.pos>=0 AND NOT r.gap
    WHERE NOT EXISTS (
        SELECT 1 FROM copies c
        CROSS JOIN fact_record old ON old.source=c.source AND old.uuid=r.uuid AND old.pos<c.end
        WHERE c.target=a.source AND r.uuid IS NOT NULL
    )
), visible_calls AS (
    SELECT c.tool,coalesce(r.failed,r.unfinished,0) AS failed
    FROM tool_calls c
    JOIN visible v ON v.source=c.source AND v.pos=c.pos
    LEFT JOIN tool_states r ON r.source=c.source AND r.pos=c.pos
      AND r.block=c.block AND r.occurrence=c.occurrence
    WHERE (r.source IS NOT NULL AND r.failed IS NULL) OR r.failed=1 OR NOT EXISTS (
        SELECT 1 FROM fact_operation o INDEXED BY operation_parent
        WHERE o.source=c.source AND o.call_pos=c.pos AND o.call_block=c.block AND o.pos<c.end
    )
    UNION ALL
    SELECT o.tool,coalesce(o.ok=0,0)
    FROM members m
    CROSS JOIN fact_operation o ON o.source=m.source AND o.pos<m.end
    CROSS JOIN visible v ON v.source=o.source AND v.pos=o.pos
), turns AS (
    SELECT DISTINCT p.source,p.pos
    FROM visible v CROSS JOIN fact_prompt p USING(source,pos)
    UNION
    SELECT r.source,r.pos FROM visible v CROSS JOIN fact_relay_receipt r USING(source,pos)
), signal_marks AS (
    SELECT DISTINCT s.source,s.pos,json_extract(s.payload,'$.k') AS signal
    FROM members m
    CROSS JOIN warehouse_signal s ON s.source=m.source AND s.pos<m.end
      AND s.revision<=m.revision AND (s.retired_revision IS NULL OR s.retired_revision>m.revision)
    CROSS JOIN visible v ON v.source=s.source AND v.pos=s.pos
)
SELECT 'turns',NULL,count(*),0 FROM turns
UNION ALL
SELECT 'call',tool,count(*),sum(failed) FROM visible_calls GROUP BY tool
UNION ALL
SELECT 'signal',signal,count(*),0 FROM signal_marks GROUP BY signal;
