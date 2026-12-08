CREATE TABLE dim_machine AS SELECT * FROM (VALUES
    ('origin-primary', ' Example-Host '), ('origin~override/fixture', 'catalog-label')
) d(machine_key, display_name);
CREATE TABLE dim_session AS SELECT * FROM (VALUES
    ('example-claude', 'origin-primary', 'claude', 'claude-native', 'response'),
    ('example-codex', 'origin~override/fixture', 'codex', 'codex-native', 'response'),
    ('example-managed', 'origin-primary', 'antigravity', 'managed-native', 'none'),
    ('example-copilot', 'origin-primary', 'copilot', 'copilot-native', 'none'),
    ('older-claude', 'origin-primary', 'claude', 'older-native', 'response'),
    ('older-managed', 'origin-primary', 'antigravity', 'older-managed-native', 'none')
) d(session_uid, machine_key, harness_key, native_session_id, step_coverage);
CREATE TABLE fact_step AS
SELECT step_uid, session_uid, CAST(ts AS TIMESTAMPTZ) AS ts, left(ts, 10) AS dt,
       CAST(tokens AS BIGINT) AS context_tokens
FROM (VALUES
    ('before', 'example-claude', '2026-01-01T11:59:59.999Z', 900000),
    ('start', 'example-claude', '2026-01-01T12:00:00.000Z', 240000),
    ('a', 'example-claude', '2026-01-02T11:58:00.000Z', 130000),
    ('b', 'example-claude', '2026-01-02T11:58:00.000Z', 100000),
    ('cutoff', 'example-claude', '2026-01-02T12:00:00.000Z', 900000),
    ('before-compaction', 'example-codex', '2026-01-02T11:15:00.000Z', 200000),
    ('recovered', 'example-codex', '2026-01-02T11:30:00.000Z', 272000),
    ('older', 'older-claude', '2025-12-26T12:00:00.000Z', 325000),
    ('older-before', 'older-claude', '2025-12-26T11:59:59.999Z', 999999)
) d(step_uid, session_uid, ts, tokens);
CREATE TABLE fact_compaction AS
SELECT compaction_uid, session_uid, CAST(ts AS TIMESTAMPTZ) AS ts,
       coalesce(left(ts, 10), 'unknown') AS dt, trigger, CAST(pre AS BIGINT) AS pre_tokens
FROM (VALUES
    ('c-a', 'example-claude', '2026-01-02T11:40:00.000Z', 'auto', 120000),
    ('c-b', 'example-claude', '2026-01-02T11:45:00.000Z', 'auto', 110000),
    ('c-c', 'example-claude', '2026-01-02T11:55:00.000Z', 'auto', 90000),
    ('c-codex', 'example-codex', '2026-01-02T11:15:00.000Z', NULL, NULL),
    ('c-copilot', 'example-copilot', '2026-01-02T11:15:00.000Z', 'manual', NULL),
    ('c-older', 'older-claude', '2025-12-27T11:00:00.000Z', 'manual', 160000),
    ('c-undated', 'example-copilot', NULL, 'manual', NULL),
    ('c-cutoff', 'example-claude', '2026-01-02T12:00:00.000Z', 'auto', 1000)
) d(compaction_uid, session_uid, ts, trigger, pre);
CREATE TABLE fact_turn AS
SELECT session_uid, CAST(ts AS TIMESTAMPTZ) AS started_at, left(ts, 10) AS dt, input_tokens
FROM (VALUES
    ('example-managed', '2026-01-02T11:55:00.000Z', 999999),
    ('older-managed', '2026-01-02T12:00:00.000Z', 999999),
    ('older-managed', '2025-12-26T12:00:00.000Z', 999999)
) d(session_uid, ts, input_tokens);
CREATE TABLE dim_t3_thread AS
SELECT machine_key, thread_id, root_thread_id, CAST(ts AS TIMESTAMPTZ) AS updated_at
FROM (VALUES
    ('example-override', 'example-child', 'example-root', '2026-01-02T11:00:00.000Z'),
    (' Example-Override ', 'Example-Child', 'example-root', '2026-01-02T11:30:00.000Z'),
    ('example-override', 'example-root', 'example-root', '2026-01-02T11:45:00.000Z'),
    ('other-host', 'example-child', 'other-root', '2026-01-02T11:59:00.000Z'),
    ('example-host', 'claude-thread', 'claude-thread', '2026-01-02T11:10:00.000Z')
) d(machine_key, thread_id, root_thread_id, ts);
CREATE TABLE fact_t3_run AS
SELECT machine_key, run_id, thread_id, native_session_id, provider,
       CAST(ts AS TIMESTAMPTZ) AS requested_at
FROM (VALUES
    ('example-override', 'r1', 'example-root', 'codex-native', 'codex', '2026-01-02T11:00:00.000Z'),
    (' EXAMPLE-OVERRIDE ', 'r2', ' example-child ', 'codex-native', 'codex', '2026-01-02T11:15:00.000Z'),
    ('example-override', 'r3', 'example-root', 'codex-native', 'codex', '2026-01-02T12:00:00.000Z'),
    ('other-host', 'r4', 'example-child', 'codex-native', 'codex', '2026-01-02T11:59:00.000Z'),
    ('example-host', 'r5', 'claude-thread', 'claude-native', 'claudeAgent', '2026-01-02T11:10:00.000Z')
) d(machine_key, run_id, thread_id, native_session_id, provider, ts);
