-- Start from the revision ranges, then follow only dependencies of those
-- sources. Current evidence may be newer than the pinned drain endpoint.
WITH RECURSIVE amendments AS MATERIALIZED (
    SELECT value,CAST(substr(key,length('warehouse_analytics_change/')+1) AS INTEGER) revision
    FROM meta WHERE key>?4 AND key<=?5
), retired AS MATERIALIZED (
    SELECT revision,value->>'source' source,value->>'harness' harness,value->>'id' native_id,
           value->>'lineage' lineage,value->'peers' peers
    FROM amendments WHERE json_type(value)='object'
), changed(source) AS (
    SELECT source FROM warehouse_prefix WHERE revision>?2 AND revision<=?3 AND NOT superseded
    UNION
    SELECT CAST(value AS INTEGER) FROM amendments WHERE json_type(value)='integer'
    UNION
    SELECT source FROM retired
    UNION
    SELECT peer.value FROM retired r CROSS JOIN json_each(r.peers) peer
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
    SELECT p.message_id,g.owner FROM retired r
    CROSS JOIN fact_usage_observation u ON u.source=r.source
    CROSS JOIN fact_usage_observation p INDEXED BY usage_message ON p.message_id=u.message_id AND p.uuid=u.uuid
    CROSS JOIN lineage_member m ON m.source=p.source
    CROSS JOIN lineage_group g ON g.id=m.component
    WHERE u.kind='per_response' AND p.kind='per_response'
    UNION
    SELECT p.message_id,g.owner FROM shared s
    CROSS JOIN lineage_member root ON root.source=s.owner
    CROSS JOIN lineage_member part ON part.component=root.component
    CROSS JOIN fact_usage_observation u ON u.source=part.source AND u.message_id=s.message_id
    CROSS JOIN fact_usage_observation p INDEXED BY usage_message ON p.message_id=u.message_id AND p.uuid=u.uuid
    CROSS JOIN lineage_member m ON m.source=p.source
    CROSS JOIN lineage_group g ON g.id=m.component
    WHERE u.kind='per_response' AND p.kind='per_response'
), affected(source,harness,native_id,lineage) AS (
    SELECT d.source,d.harness,d.native_id,d.lineage FROM members m CROSS JOIN dim_session d USING(source)
    UNION
    SELECT source,harness,native_id,lineage FROM retired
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
    SELECT child.source FROM affected d
    CROSS JOIN dim_session child ON child.harness='codex' AND child.parent_id=d.native_id
    WHERE d.harness='codex'
    UNION
    SELECT a.source FROM affected d
    CROSS JOIN fact_agent_observation a ON a.storage_parent=d.native_id
    CROSS JOIN maintenance_cursor c ON c.source=a.source AND c.sidecar_revision=a.revision
    WHERE d.harness='claude' AND d.lineage
    UNION
    SELECT a.source FROM affected d
    CROSS JOIN fact_claude_call call ON call.source=d.source
    CROSS JOIN fact_agent_observation a ON a.call_id=call.call_id
    CROSS JOIN maintenance_cursor c ON c.source=a.source AND c.sidecar_revision=a.revision
    WHERE d.harness='claude'
), identities AS (
    SELECT d.harness,d.native_id,NULL retirement FROM candidates k
    CROSS JOIN dim_session d ON d.source=k.owner
    CROSS JOIN warehouse_source s ON s.source=k.owner AND s.origin=?1
    UNION ALL
    -- A retired member may have been published before it joined a lineage.
    SELECT r.harness,r.native_id,r.revision FROM retired r
    CROSS JOIN warehouse_source s ON s.source=r.source AND s.origin=?1
), canonical AS (
    -- A changed source may have lost the native-identity ranking. Resolve
    -- its winner before deduplicating and applying the activity cursor.
    SELECT ({canonical_owner}) owner,d.harness,d.native_id,max(retirement) retirement
    FROM identities d GROUP BY d.harness,d.native_id
), output AS (
    SELECT d.source,d.harness,d.native_id,d.lineage,d.parent_id,
           coalesce(json_extract(header.metadata,'$.guardian_review'),0) guardian,
           coalesce(d.last_ts,0) last_ts,0 missing
    FROM canonical k CROSS JOIN dim_session d ON d.source=k.owner
    LEFT JOIN fact_session_observation header ON header.source=d.source
        AND header.pos=-1 AND header.block=0 AND header.kind='header' AND header.occurrence=0
    UNION ALL
    -- A retirement revision gives each missing identity its own cursor key,
    -- even when the same physical source now carries a different identity.
    SELECT -retirement,harness,native_id,0,NULL,0,0,1
    FROM canonical WHERE owner IS NULL AND retirement IS NOT NULL
)
SELECT source,harness,native_id,lineage,parent_id,guardian,last_ts,missing FROM output
WHERE ?6 IS NULL OR (last_ts,source)<(?6,?7)
ORDER BY last_ts DESC,source DESC LIMIT ?8
