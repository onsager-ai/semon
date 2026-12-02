members AS MATERIALIZED (
  SELECT json_extract(value,'$[0]') AS source,json_extract(value,'$[1]') AS end,
         json_extract(value,'$[2]') AS revision,json_extract(value,'$[3]') AS predecessors
  FROM json_each(:members)
), marks(source,pos,display_block,signal) AS (
  SELECT source,pos,block,NULL FROM tool_states
  WHERE :kind='errors' AND coalesce(failed,unfinished)
  UNION ALL
  SELECT o.source,o.pos,o.block,NULL FROM members m
  CROSS JOIN fact_operation o ON o.source=m.source AND o.pos<m.end
  WHERE :kind='errors' AND o.ok=0
  UNION ALL
  SELECT s.source,s.pos,0,json_extract(s.payload,'$.k') FROM members m
  CROSS JOIN warehouse_signal s ON s.source=m.source AND s.pos<m.end
    AND s.revision<=m.revision AND (s.retired_revision IS NULL OR s.retired_revision>m.revision)
  WHERE :kind='signals'
), visible AS MATERIALIZED (
  SELECT DISTINCT r.source,r.pos,r.block,r.occurrence,r.uuid,r.ts,a.display_block,a.signal
  FROM marks a JOIN fact_record r ON r.source=a.source AND r.pos=a.pos AND NOT r.gap
  JOIN members m ON m.source=a.source
  WHERE NOT EXISTS (
    SELECT 1 FROM json_each(m.predecessors) p
    CROSS JOIN fact_record old ON old.source=CAST(p.key AS INTEGER) AND old.uuid=r.uuid AND old.pos<p.value
    WHERE r.uuid IS NOT NULL
  )
), page AS (
  SELECT * FROM visible ORDER BY ts,source,pos,block,occurrence,display_block,signal LIMIT :limit OFFSET :first
)
SELECT total.n,page.source,page.pos,page.block,page.occurrence,page.uuid,page.display_block,page.signal
FROM (SELECT count(*) AS n FROM visible) total LEFT JOIN page ON true
ORDER BY page.ts,page.source,page.pos,page.block,page.occurrence,page.display_block,page.signal;
