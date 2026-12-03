-- Qualify a native start against the selected prompt, then look for the
-- terminal that names that exact start before the next boundary.
WITH bounds AS (
  SELECT coalesce((SELECT max(pos) FROM fact_prompt
                    WHERE source=?1 AND pos<?2 AND kind IN ('user','ask')),-1) AS previous,
         coalesce((SELECT min(pos) FROM fact_prompt
                    WHERE source=?1 AND pos>?2 AND pos<?3),?3) AS next
), active AS (
  SELECT t.pos,t.turn_id,b.next FROM bounds b
  JOIN fact_turn_lifecycle t ON t.source=?1 AND t.pos>b.previous AND t.pos<b.next
    AND t.kind='start' AND t.confidence='recorded' AND t.thread_id=?4
  WHERE (?5 IS NULL OR (t.turn_id=?5 AND t.pos>=?2))
    AND (?6 IS NULL OR t.interaction_id=?6)
    AND NOT EXISTS (SELECT 1 FROM fact_turn_lifecycle closed
      WHERE closed.source=t.source AND closed.start_pos=t.pos
        AND closed.kind='terminal' AND closed.pos>t.pos AND closed.pos<?2)
  ORDER BY (t.pos>?2), CASE WHEN t.pos<=?2 THEN -t.pos ELSE t.pos END LIMIT 1
), stop AS (
  SELECT coalesce((SELECT min(t.pos) FROM fact_turn_lifecycle t
    WHERE t.source=?1 AND t.pos>a.pos AND t.pos<a.next AND t.kind IN ('start','invalidated')),
    a.next) AS pos FROM active a
)
SELECT a.pos,a.turn_id,t.phase,t.evidence_pos,ending.ts,t.pos,
       started.occurrence,terminal.occurrence,ending.occurrence
FROM active a CROSS JOIN stop
LEFT JOIN fact_turn_lifecycle t ON t.source=?1 AND t.start_pos=a.pos AND t.pos>=?2
  AND t.pos>a.pos AND t.pos<stop.pos AND t.kind='terminal'
LEFT JOIN fact_record started ON started.source=?1 AND started.pos=a.pos
  AND started.block=0 AND NOT started.gap
LEFT JOIN fact_record terminal ON terminal.source=?1 AND terminal.pos=t.pos
  AND terminal.block=0 AND NOT terminal.gap
LEFT JOIN fact_record ending ON ending.source=?1 AND ending.pos=coalesce(t.evidence_pos,t.pos)
  AND ending.block=0 AND NOT ending.gap
WHERE stop.pos>?2
ORDER BY t.pos LIMIT 1
