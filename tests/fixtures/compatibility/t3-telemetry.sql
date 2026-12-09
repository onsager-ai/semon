-- Synthetic T3 SQLite projection metadata. Every body and answer here is invented.
CREATE TABLE projection_projects (
    project_id TEXT PRIMARY KEY, title TEXT NOT NULL, workspace_root TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_threads (
    thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_messages (
    message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, role TEXT NOT NULL,
    created_at TEXT NOT NULL, payload_json TEXT NOT NULL, search_text TEXT
);
CREATE TABLE orchestration_v2_projection_runtime_requests (
    runtime_request_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, node_id TEXT NOT NULL,
    provider_turn_id TEXT, kind TEXT NOT NULL, status TEXT NOT NULL,
    created_at TEXT NOT NULL, resolved_at TEXT, payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_turn_items (
    turn_item_id TEXT PRIMARY KEY, type TEXT NOT NULL, payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_runs (
    run_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
    provider TEXT NOT NULL, provider_thread_id TEXT, provider_instance_id TEXT,
    status TEXT NOT NULL, requested_at TEXT NOT NULL, completed_at TEXT, payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_run_attempts (
    attempt_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL,
    provider_thread_id TEXT NOT NULL, provider_instance_id TEXT, provider_turn_id TEXT
);
CREATE TABLE orchestration_v2_projection_provider_turns (
    provider_turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, provider_thread_id TEXT NOT NULL,
    run_attempt_id TEXT, payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_provider_threads (
    provider_thread_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, provider_instance_id TEXT, driver TEXT NOT NULL,
    payload_json TEXT NOT NULL
);

INSERT INTO projection_projects VALUES
    ('project-fixture', 'Fixture project', '/fixture/workspace');

INSERT INTO orchestration_v2_projection_threads VALUES
    ('thread-codex', 'project-fixture', 'PRIVATE_FIXTURE_BODY', '2026-11-30T20:00:00Z', '2026-12-01T03:00:00Z', '{"title":"PRIVATE_FIXTURE_BODY","lineage":{"rootThreadId":"thread-codex"}}'),
    ('thread-claude', 'project-fixture', 'PRIVATE_FIXTURE_BODY', '2026-11-30T23:00:00Z', '2026-12-01T03:00:00Z', '{"lineage":{"parentThreadId":"thread-codex","relationshipToParent":"subagent","rootThreadId":"thread-codex"}}'),
    ('thread-ag', 'project-fixture', 'PRIVATE_FIXTURE_BODY', '2026-12-01T00:22:00Z', '2026-12-01T03:00:00Z', '{"lineage":{"parentThreadId":"thread-claude","rootThreadId":"stale-root"}}'),
    ('thread-custom', 'removed-project', 'PRIVATE_FIXTURE_BODY', '2026-12-01T02:30:00Z', '2026-12-01T03:00:00Z', '{}'),
    ('thread-cycle-a', 'project-fixture', 'PRIVATE_FIXTURE_BODY', '2026-12-01T00:00:00Z', '2026-12-01T03:00:00Z', '{"lineage":{"parentThreadId":"thread-cycle-b"}}'),
    ('thread-cycle-b', 'project-fixture', 'PRIVATE_FIXTURE_BODY', '2026-12-01T00:00:00Z', '2026-12-01T03:00:00Z', '{"lineage":{"parentThreadId":"thread-cycle-a"}}'),
    ('thread-missing-parent', 'project-fixture', 'PRIVATE_FIXTURE_BODY', '2026-12-01T00:00:00Z', '2026-12-01T03:00:00Z', '{"lineage":{"parentThreadId":"removed-thread"}}'),
    ('thread-role-only', 'project-fixture', 'PRIVATE_FIXTURE_BODY', '2026-12-01T00:00:00Z', '2026-12-01T03:00:00Z', '{"lineage":{"relationshipToParent":"subagent"}}');

INSERT INTO orchestration_v2_projection_messages VALUES
    ('web', 'thread-codex', 'user', '2026-12-01T00:05:00.125Z', '{"createdBy":"user","creationSource":"web","text":"PRIVATE_FIXTURE_BODY"}', 'PRIVATE_FIXTURE_BODY'),
    ('mobile', 'thread-codex', 'user', '2026-12-01T02:12:00+02:00', '{"createdBy":"user","creationSource":"mobile"}', NULL),
    ('desktop', 'thread-codex', 'user', '2026-12-01T01:00:00Z', '{"createdBy":"user","creationSource":"desktop"}', NULL),
    ('agent', 'thread-codex', 'user', '2026-11-01T00:00:00Z', '{"createdBy":"agent","creationSource":"web"}', NULL),
    ('notification', 'thread-codex', 'user', '2026-11-01T00:00:00Z', '{"createdBy":"user","creationSource":"desktop","notification":{}}', NULL),
    ('null-notification', 'thread-codex', 'user', '2026-11-01T00:00:00Z', '{"createdBy":"user","creationSource":"desktop","notification":null}', NULL),
    ('missing-creator', 'thread-codex', 'user', '2026-11-01T00:00:00Z', '{"creationSource":"web"}', NULL),
    ('mcp', 'thread-codex', 'user', '2026-11-01T00:00:00Z', '{"createdBy":"user","creationSource":"mcp"}', NULL),
    ('assistant', 'thread-codex', 'assistant', '2026-11-01T00:00:00Z', '{"createdBy":"user","creationSource":"web"}', NULL);

INSERT INTO orchestration_v2_projection_messages VALUES
    ('wb-task', 'thread-codex', 'user', '2026-12-01T08:00:00Z', '{"createdBy":"agent","senderThreadId":"sql-sender","linkedSender":{"threadId":"linked-sender"},"text":"[T3 Code: the agent in T3 thread \"preamble-sender\" sent this message, not the user.]\n\nPRIVATE_FIXTURE_BODY ETA: 2026-12-01T08:40Z (in 20m)\n\n-- WB_MSG kind=task id=wb:1 from=env/footer-sender sent=2026-12-01T08:00Z eta=2026-12-01T08:40Z goal=weekly-1"}', NULL),
    ('wb-result', 'thread-codex', 'user', '2026-12-01T09:00:00Z', '{"linkedSender":{"threadId":"linked-sender"}}', 'PRIVATE_FIXTURE_BODY' || char(10) || '-- WB_MSG kind=result id=wb:2 re=wb:1 goal=ignored'),
    ('wb-notification', 'thread-codex', 'user', '2026-12-01T09:02:00Z', '{"notification":{},"text":"PRIVATE_FIXTURE_BODY\n-- WB_MSG kind=status id=wb:3"}', NULL),
    ('wb-delegated', 'thread-codex', 'user', '2026-12-01T09:03:00Z', '{"delegatedCompletion":{},"text":"PRIVATE_FIXTURE_BODY\n-- WB_MSG kind=status id=wb:4"}', NULL),
    ('wb-fenced', 'thread-codex', 'user', '2026-12-01T09:04:00Z', '{"text":"```text\nPRIVATE_FIXTURE_BODY\n-- WB_MSG kind=task id=wb:5"}', NULL);

INSERT INTO orchestration_v2_projection_runtime_requests VALUES
    ('input-answered', 'thread-codex', 'node-a', 'turn-codex', 'user_input', 'resolved', '2026-11-30T23:50:00Z', '2026-12-01T01:15:00Z', '{"questions":[{"text":"PRIVATE_FIXTURE_BODY"}],"answers":{"q":"PRIVATE_FIXTURE_BODY"}}'),
    ('input-expired', 'thread-codex', 'node-b', NULL, 'user_input', 'expired', '2026-12-01T00:10:00Z', '2026-12-01T00:20:00Z', '{"answers":{}}'),
    ('input-pending', 'thread-codex', 'node-c', NULL, 'user_input', 'pending', '2026-12-01T01:40:00Z', NULL, '{}'),
    ('input-array', 'thread-codex', 'node-d', NULL, 'user_input', 'resolved', '2026-12-01T00:18:00Z', '2026-12-01T02:00:00Z', '{"answers":["PRIVATE_FIXTURE_BODY"]}'),
    ('input-empty-object', 'thread-codex', 'node-e', NULL, 'user_input', 'resolved', '2026-12-01T00:31:00Z', '2026-12-01T02:01:00Z', '{"answers":{}}'),
    ('approval', 'thread-claude', 'node-f', 'turn-claude-first', 'command', 'resolved', '2026-11-30T23:10:00Z', '2026-11-30T23:11:00.250Z', '{"feedback":"PRIVATE_FIXTURE_BODY"}'),
    ('other', 'thread-ag', 'node-g', NULL, 'dynamic_tool_call', 'future_status', '2026-12-01T01:45:00Z', NULL, '{}'),
    ('permission', 'thread-ag', 'node-h', 'turn-codex', 'permission', 'cancelled', '2026-12-01T02:45:00Z', '2026-12-01T02:44:00Z', '{}');

INSERT INTO orchestration_v2_projection_turn_items VALUES
    ('saved', 'secret_request', '{"startedAt":"2026-12-01T00:55:00Z","completedAt":"2026-12-01T02:02:00.456Z","secretStatus":"saved","value":"PRIVATE_FIXTURE_BODY"}'),
    ('dismissed', 'secret_request', '{"startedAt":"2026-12-01T01:50:00Z","completedAt":"2026-12-01T02:10:00Z","secretStatus":"dismissed"}'),
    ('pending', 'secret_request', '{"startedAt":"2026-12-01T02:20:00.789Z"}'),
    ('other', 'tool_call', '{"startedAt":"2026-11-01T00:00:00Z","completedAt":"2026-11-01T00:00:00Z","secretStatus":"saved"}');

INSERT INTO orchestration_v2_projection_provider_threads VALUES
    ('provider-codex', 'thread-codex', 'local-codex-instance', 'codex', '{"nativeThreadRef":{"driver":"codex","strength":"strong","nativeId":"00000000-0000-4000-8000-000000000002"}}'),
    ('provider-claude', 'thread-claude', 'local-claude-instance', 'claude', '{"nativeThreadRef":{"driver":"claude","strength":"strong","nativeId":"claude-id"}}'),
    ('provider-claude-agent', 'thread-claude', 'fixture-claude-agent', 'claudeAgent', '{"nativeThreadRef":{"driver":"claudeAgent","strength":"strong","nativeId":"00000000-0000-4000-8000-000000000003"}}'),
    ('provider-ag', 'thread-ag', 'local-ag-instance', 'antigravity', '{"nativeThreadRef":{"driver":"antigravity","strength":"strong","nativeId":"mutable-id"}}'),
    ('provider-weak', 'thread-codex', 'local-codex-instance', 'claudeAgent', '{"nativeThreadRef":{"driver":"claudeAgent","strength":"weak","nativeId":"weak-id"}}'),
    ('provider-mismatch', 'thread-codex', 'local-codex-instance', 'claudeAgent', '{"nativeThreadRef":{"driver":"claude","strength":"strong","nativeId":"mismatch-id"}}'),
    ('provider-empty', 'thread-codex', 'local-codex-instance', 'claudeAgent', '{"nativeThreadRef":{"driver":"claudeAgent","strength":"strong","nativeId":""}}'),
    ('provider-whitespace', 'thread-codex', 'local-codex-instance', 'claudeAgent', '{"nativeThreadRef":{"driver":"claudeAgent","strength":"strong","nativeId":" \t\r\n"}}'),
    ('provider-number', 'thread-codex', 'local-codex-instance', 'claudeAgent', '{"nativeThreadRef":{"driver":"claudeAgent","strength":"strong","nativeId":12}}'),
    ('provider-object', 'thread-codex', 'local-codex-instance', 'codex', '{"nativeThreadRef":{"driver":"codex","strength":"strong","nativeId":{}}}'),
    ('provider-null', 'thread-codex', 'local-codex-instance', 'codex', '{"nativeThreadRef":{"driver":"codex","strength":"strong","nativeId":null}}'),
    ('provider-invalid', 'thread-codex', 'local-codex-instance', 'codex', '{invalid');

INSERT INTO orchestration_v2_projection_runs VALUES
    ('run-codex', 'thread-codex', 1, 'local-codex-instance', 'provider-codex', 'local-codex-instance', 'completed', '2026-11-30T22:45:00Z', '2026-11-30T22:50:03.456Z', '{"startedAt":"2026-11-30T22:50:00.123Z","modelSelection":{"model":"fixture-codex-selected"},"output":{"value":"PRIVATE_FIXTURE_BODY"}}'),
    ('run-claude', 'thread-claude', 3, 'local-claude-instance', 'provider-claude', 'local-claude-instance', 'failed', '2026-11-30T23:00:00Z', '2026-11-30T23:15:00Z', '{"startedAt":"2026-11-30T23:01:00Z"}'),
    ('run-claude-agent', 'thread-claude', 4, 'fixture-claude-agent', 'provider-claude-agent', 'fixture-claude-agent', 'completed', '2026-11-30T23:16:00Z', '2026-11-30T23:19:00Z', '{}'),
    ('run-claude-queued', 'thread-claude', 5, 'claudeAgent', NULL, NULL, 'queued', '2026-11-30T23:20:00Z', NULL, '{}'),
    ('run-ag', 'thread-ag', 1, 'local-ag-instance', 'provider-ag', 'local-ag-instance', 'waiting', '2026-12-01T00:22:00Z', NULL, '{}'),
    ('run-queued', 'thread-codex', 2, 'codex', NULL, NULL, 'queued', '2026-12-01T01:22:00Z', NULL, '{}'),
    ('run-custom', 'thread-custom', 1, 'local-custom-instance', NULL, 'local-custom-instance', 'cancelled', '2026-12-01T02:30:00.789Z', NULL, '{}');

INSERT INTO orchestration_v2_projection_runs VALUES
    ('run-weak', 'thread-codex', 3, 'local-codex-instance', 'provider-weak', 'local-codex-instance', 'completed', '2026-12-01T02:31:00Z', NULL, '{}'),
    ('run-mismatch', 'thread-codex', 4, 'local-codex-instance', 'provider-mismatch', 'local-codex-instance', 'completed', '2026-12-01T02:32:00Z', NULL, '{}'),
    ('run-empty', 'thread-codex', 5, 'local-codex-instance', 'provider-empty', 'local-codex-instance', 'completed', '2026-12-01T02:33:00Z', NULL, '{}'),
    ('run-whitespace', 'thread-codex', 6, 'local-codex-instance', 'provider-whitespace', 'local-codex-instance', 'completed', '2026-12-01T02:34:00Z', NULL, '{}'),
    ('run-number', 'thread-codex', 7, 'local-codex-instance', 'provider-number', 'local-codex-instance', 'completed', '2026-12-01T02:35:00Z', NULL, '{}'),
    ('run-object', 'thread-codex', 8, 'local-codex-instance', 'provider-object', 'local-codex-instance', 'completed', '2026-12-01T02:36:00Z', NULL, '{}'),
    ('run-null', 'thread-codex', 9, 'local-codex-instance', 'provider-null', 'local-codex-instance', 'completed', '2026-12-01T02:37:00Z', NULL, '{}'),
    ('run-invalid', 'thread-codex', 10, 'local-codex-instance', 'provider-invalid', 'local-codex-instance', 'completed', '2026-12-01T02:38:00Z', NULL, '{}');

INSERT INTO orchestration_v2_projection_run_attempts VALUES
    ('attempt-codex', 'thread-codex', 'run-codex', 'provider-codex', 'local-codex-instance', 'turn-codex'),
    ('attempt-claude-first', 'thread-claude', 'run-claude', 'provider-claude', 'local-claude-instance', 'turn-claude-first'),
    ('attempt-claude-second', 'thread-claude', 'run-claude', 'provider-claude', 'local-claude-instance', 'turn-claude-second'),
    ('attempt-ag', 'thread-ag', 'run-ag', 'provider-ag', 'local-ag-instance', 'different-turn');

INSERT INTO orchestration_v2_projection_provider_turns VALUES
    ('turn-codex', 'thread-codex', 'provider-codex', 'attempt-codex', '{"model":"fixture-codex-executed","prompt":"PRIVATE_FIXTURE_BODY"}'),
    ('turn-claude-first', 'thread-claude', 'provider-claude', 'attempt-claude-first', '{"model":"fixture-claude"}'),
    ('turn-claude-second', 'thread-claude', 'provider-claude', 'attempt-claude-second', '{"model":"fixture-claude"}'),
    ('turn-ag', 'thread-ag', 'provider-ag', 'attempt-ag', '{"model":"fixture-inconsistent-turn"}'),
    ('wrong-owner', 'thread-claude', 'provider-codex', 'attempt-codex', '{"model":"fixture-wrong-owner"}'),
    ('dropped', 'thread-codex', 'provider-codex', 'attempt-codex', '{"model":"fixture-dropped","promptDropped":true}');
