-- Start from the revision ranges, then follow only dependencies of those
-- sources. Current evidence may be newer than the pinned drain endpoint.
WITH RECURSIVE changed(source) AS (
    SELECT source FROM warehouse_prefix WHERE revision>?2 AND revision<=?3 AND NOT superseded
    UNION
    SELECT CAST(value AS INTEGER) FROM meta WHERE key>?4 AND key<=?5
), components AS (
    SELECT DISTINCT m.component FROM changed c CROSS JOIN lineage_member m USING(source)
), members AS MATERIALIZED (
    SELECT m.source,g.owner FROM components c
    CROSS JOIN lineage_group g ON g.id=c.component
    CROSS JOIN lineage_member m ON m.component=c.component
), shared(message_id,owner) AS (
    SELECT u.message_id,m.owner FROM members m
    CROSS JOIN fact_usage_observation u USING(source)
    WHERE u.kind='per_response' AND u.uuid IS NOT NULL
    UNION
    SELECT p.message_id,g.owner FROM shared s
    CROSS JOIN lineage_member root ON root.source=s.owner
    CROSS JOIN lineage_member part ON part.component=root.component
    CROSS JOIN fact_usage_observation u ON u.source=part.source AND u.message_id=s.message_id
    CROSS JOIN fact_usage_observation p INDEXED BY usage_message ON p.message_id=u.message_id AND p.uuid=u.uuid
    CROSS JOIN lineage_member m ON m.source=p.source
    CROSS JOIN lineage_group g ON g.id=m.component
    WHERE u.kind='per_response' AND p.kind='per_response'
), candidates(owner) AS (
    SELECT owner FROM members
    UNION
    SELECT owner FROM shared
    UNION
    SELECT g.owner FROM json_each(?9) receipt
    CROSS JOIN dim_session d INDEXED BY session_native ON d.harness='claude' AND d.native_id=receipt.value
    CROSS JOIN lineage_member m ON m.source=d.source
    CROSS JOIN lineage_group g ON g.id=m.component
    UNION
    SELECT child.source FROM members m CROSS JOIN dim_session d USING(source)
    CROSS JOIN dim_session child ON child.harness='codex' AND child.parent_id=d.native_id
    WHERE d.harness='codex'
    UNION
    SELECT a.source FROM members m CROSS JOIN dim_session d USING(source)
    CROSS JOIN fact_agent_observation a ON a.storage_parent=d.native_id
    CROSS JOIN maintenance_cursor c ON c.source=a.source AND c.sidecar_revision=a.revision
    WHERE d.harness='claude' AND d.lineage
    UNION
    SELECT a.source FROM members m CROSS JOIN dim_session d USING(source)
    CROSS JOIN fact_claude_call call ON call.source=m.source
    CROSS JOIN fact_agent_observation a ON a.call_id=call.call_id
    CROSS JOIN maintenance_cursor c ON c.source=a.source AND c.sidecar_revision=a.revision
    WHERE d.harness='claude'
), canonical(owner) AS (
    -- A changed source may have lost the native-identity ranking. Resolve
    -- its winner before deduplicating and applying the activity cursor.
    SELECT DISTINCT ({canonical_owner}) FROM candidates k
    CROSS JOIN dim_session d ON d.source=k.owner
    CROSS JOIN warehouse_source s ON s.source=k.owner AND s.origin=?1
)
SELECT d.source,d.harness,d.native_id,d.lineage,d.parent_id,
       coalesce(json_extract(header.metadata,'$.guardian_review'),0),coalesce(d.last_ts,0)
FROM canonical k
CROSS JOIN dim_session d ON d.source=k.owner
LEFT JOIN fact_session_observation header ON header.source=d.source
    AND header.pos=-1 AND header.block=0 AND header.kind='header' AND header.occurrence=0
WHERE ?6 IS NULL OR (coalesce(d.last_ts,0),k.owner)<(?6,?7)
ORDER BY coalesce(d.last_ts,0) DESC,k.owner DESC LIMIT ?8
