-- Extension to t3-telemetry.sql. Synthetic rows modeled on T3 6cb4a1f53391.
-- See docs/reference/t3-delegation.md for pinned source and test provenance.
CREATE TABLE orchestration_v2_projection_subagents (
    subagent_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT,
    parent_node_id TEXT NOT NULL, provider TEXT NOT NULL, provider_thread_id TEXT,
    child_thread_id TEXT, origin TEXT NOT NULL, status TEXT NOT NULL,
    started_at TEXT, completed_at TEXT, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_context_transfers (
    context_transfer_id TEXT PRIMARY KEY, source_thread_id TEXT NOT NULL,
    target_thread_id TEXT NOT NULL, target_run_id TEXT, type TEXT NOT NULL,
    status TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
);
ALTER TABLE orchestration_v2_projection_turn_items ADD COLUMN thread_id TEXT;
ALTER TABLE orchestration_v2_projection_turn_items ADD COLUMN run_id TEXT;
ALTER TABLE orchestration_v2_projection_turn_items ADD COLUMN node_id TEXT;

INSERT INTO orchestration_v2_projection_subagents VALUES
    ('delegate-first', 'thread-codex', 'run-codex', 'root-codex', 'codex', NULL,
     'thread-claude', 'app_owned', 'completed', '2026-11-30T23:00:00Z',
     '2026-12-01T00:20:00Z', '2026-12-01T00:20:00Z',
     '{"prompt":"PRIVATE_FIXTURE_BODY","result":"PRIVATE_FIXTURE_BODY"}'),
    ('delegate-nested', 'thread-claude', 'run-claude-retry', 'root-claude-retry', 'codex', NULL,
     'thread-ag', 'app_owned', 'running', '2026-12-01T00:15:00Z', NULL, '2026-12-01T00:22:00Z', '{}'),
    ('delegate-ambiguous', 'thread-codex', 'run-codex', 'root-codex', 'codex', NULL,
     'thread-claude', 'app_owned', 'running', NULL, NULL, '2026-12-01T00:03:00Z', '{}'),
    ('delegate-missing', 'thread-codex', 'run-claude', 'wrong-node', 'codex', NULL,
     'thread-claude', 'app_owned', 'running', NULL, NULL, '2026-12-01T00:00:00Z', '{}'),
    ('delegate-remote', 'thread-codex', 'run-codex', 'root-codex', 'remote', NULL,
     NULL, 'app_owned', 'running', NULL, NULL, '2026-12-01T00:02:00Z',
     '{"remoteChild":{"environmentId":"env-fixture","threadId":"thread-custom","runId":"run-custom","label":"PRIVATE_FIXTURE_BODY"}}'),
    ('delegate-remote-old', 'thread-codex', 'run-codex', 'root-codex', 'remote', NULL,
     NULL, 'app_owned', 'completed', NULL, NULL, '2026-12-01T00:01:00Z',
     '{"remoteChild":{"environmentId":"env-fixture","threadId":"thread-custom"}}'),
    ('provider-private', 'thread-codex', 'run-codex', 'root-codex', 'codex', NULL,
     NULL, 'provider_native', 'completed', NULL, NULL, '2026-12-01T00:01:00Z', '{}');

INSERT INTO orchestration_v2_projection_turn_items
    (turn_item_id, type, payload_json, thread_id, run_id, node_id)
VALUES ('dispatch-item', 'subagent', '{"prompt":"PRIVATE_FIXTURE_BODY"}',
        'thread-codex', 'run-codex', 'delegate-first');

INSERT INTO orchestration_v2_projection_context_transfers VALUES
    ('spawn-1', 'thread-codex', 'thread-claude', 'run-claude', 'subagent_spawn',
     'consumed', '2026-11-30T23:00:00Z',
     '{"sourcePoint":{"threadId":"thread-codex","runId":"run-codex","turnItemId":"dispatch-item"}}');

INSERT INTO orchestration_v2_projection_runs VALUES
    ('run-claude-retry', 'thread-claude', 6, 'claude', NULL, NULL, 'completed',
     '2026-12-01T00:10:00Z', '2026-12-01T00:20:00Z',
     '{"restartContinuationOfRunId":"run-claude","output":{"value":"PRIVATE_FIXTURE_BODY"}}'),
    ('run-cycle-one', 'thread-claude', 7, 'claude', NULL, NULL, 'failed',
     '2026-12-01T00:25:00Z', NULL, '{"restartContinuationOfRunId":"run-cycle-two"}'),
    ('run-cycle-two', 'thread-claude', 8, 'claude', NULL, NULL, 'failed',
     '2026-12-01T00:28:00Z', NULL, '{"restartContinuationOfRunId":"run-cycle-one"}'),
    ('run-orphan', 'thread-claude', 9, 'claude', NULL, NULL, 'failed',
     '2026-12-01T00:30:00Z', NULL, '{"delegatedTaskId":"missing-delegate"}');
UPDATE orchestration_v2_projection_runs
   SET payload_json = '{"delegatedTaskId":"delegate-nested"}' WHERE run_id = 'run-ag';
