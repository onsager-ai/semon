#[path = "../../../tests/support/native_home_cli.rs"]
mod fixture;

use std::path::Path;

use rusqlite::Connection;
use serde_json::{Value, json};

const SCHEMA: &str = include_str!("../../../tests/fixtures/compatibility/t3-telemetry.sql");
const PRIVATE: &str = "PRIVATE_FIXTURE_BODY";
#[cfg(feature = "asi-query")]
const FACTORY_SQL: &str = include_str!("../../../docs/reference/factory-metrics-sql.md");

fn materialize(home: &fixture::Fixture, t3_db: Option<&Path>) {
    let mut command = home.command(env!("CARGO_BIN_EXE_semon"));
    command
        .env("SEMON_PRICING_REFRESH", "off")
        .env("AGENT_WORKBENCH_STATE_HOME", home.root.join("awb-state"))
        .args(["analytics", "materialize", "--all", "--proc-root"])
        .arg(home.root.join("empty-proc"))
        .arg("--cache")
        .arg(home.root.join("state/index.json"));
    if let Some(path) = t3_db {
        command.arg("--t3-db").arg(path);
    }
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(!stdout.contains(PRIVATE) && !stderr.contains(PRIVATE));
}

#[cfg(feature = "asi-query")]
fn query(home: &fixture::Fixture, sql: &str) -> Value {
    query_with_params(home, sql, &json!([]))
}

#[cfg(feature = "asi-query")]
fn query_with_params(home: &fixture::Fixture, sql: &str, params: &Value) -> Value {
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args([
            "query",
            "sql",
            "--query",
            sql,
            "--params",
            &params.to_string(),
            "--timeout-ms",
            "10000",
            "--cache",
        ])
        .arg(home.root.join("state/index.json"))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stdout.contains(PRIVATE));
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["asi_schema_version"], 11);
    report["rows"].clone()
}

#[cfg(feature = "asi-query")]
fn verify_factory_queries(home: &fixture::Fixture) {
    let results: Vec<_> = FACTORY_SQL
        .split("```sql\n")
        .skip(1)
        .enumerate()
        .map(|(index, block)| {
            let sql = block.split_once("\n```").unwrap().0;
            if index == 2 {
                // Anchor the activity window to 2026-12-01 04:00 UTC.
                return query(
                    home,
                    &sql.replace("epoch_ms(s.materialized_at)", "1796097600000"),
                );
            }
            query(home, sql)
        })
        .collect();
    let [touches, lane_touches, lane_hours, waits, worker_runs] = results.as_slice() else {
        panic!("expected five factory digest queries");
    };
    assert_eq!(
        *touches,
        json!([[20261201, 6, 3, 2, 1, 4, 3], [20261130, 0, 0, 0, 0, 1, 0]])
    );
    assert_eq!(
        *lane_touches,
        json!([[20261201, "host-b", "thread-codex", "unknown", 2]])
    );
    let [codex, custom] = lane_hours.as_array().unwrap().as_slice() else {
        panic!("expected two root-thread lanes");
    };
    assert_eq!(
        json!(&codex.as_array().unwrap()[..4]),
        json!(["host-b", "thread-codex", "Fixture project", "unknown"])
    );
    assert!((codex[4].as_f64().unwrap() - 843_333.0 / 3_600_000.0).abs() < 1e-9);
    assert!((codex[5].as_f64().unwrap() - 18_056_667.0 / 3_600_000.0).abs() < 1e-9);
    assert_eq!(codex[6], 4.75);
    assert_eq!(
        *custom,
        json!(["host-b", "thread-custom", null, "unknown", 0.0, 1.5, 1.5])
    );
    assert!(waits.as_array().unwrap().iter().any(|row| {
        row[1] == "thread-codex" && row[3] == "user_input" && row[4] == "resolved" && row[5] == 3
    }));
    assert_eq!(
        *worker_runs,
        json!([[
            "host-b",
            "thread-codex",
            "unknown",
            "subagent",
            null,
            1,
            14.0,
            14.0
        ]])
    );
}

#[cfg(feature = "asi-query")]
#[test]
fn standalone_t3_materialization_publishes_and_replaces_only_its_machine() {
    let home = fixture::Fixture::new();
    let claude_transcript = include_str!(
        "../../../tests/fixtures/compatibility/claude-2.1.288/initial-transcript.jsonl"
    )
    .replace(
        "native-claude-compat",
        "00000000-0000-4000-8000-000000000003",
    );
    home.write(
        "configured-claude/projects/fixture/00000000-0000-4000-8000-000000000003.jsonl",
        claude_transcript.as_bytes(),
    );
    let hostname = "empty-proc/sys/kernel/hostname";
    home.write(hostname, b"host-b\n");
    let store = home.root.join("state/analytics-store");
    let path = home.root.join("native-t3.sqlite");
    let sqlite = Connection::open(&path).unwrap();
    sqlite.execute_batch(SCHEMA).unwrap();

    materialize(&home, None);
    let normal = semon_asi::read_manifest(&store).unwrap().unwrap();
    let normal_live = semon_asi::read_live_map(&store, &normal).unwrap();
    assert!(!normal_live.is_empty());
    assert_eq!(
        query(
            &home,
            "SELECT
        (SELECT count(*) FROM dim_t3_source),
        (SELECT count(*) FROM dim_t3_thread),
        (SELECT count(*) FROM fact_t3_owner_interaction_hour),
        (SELECT count(*) FROM fact_t3_wait),
        (SELECT count(*) FROM fact_t3_run)"
        ),
        json!([[0, 0, 0, 0, 0]])
    );

    materialize(&home, Some(&path));
    let first = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(first.partitions, normal.partitions);
    assert_eq!(
        semon_asi::read_live_map(&store, &first).unwrap(),
        normal_live
    );
    for table in [
        "dim_session",
        "fact_antigravity_run",
        "fact_antigravity_transcript_step",
    ] {
        assert_eq!(
            first
                .files_of(table)
                .map(|file| &file.path)
                .collect::<Vec<_>>(),
            normal
                .files_of(table)
                .map(|file| &file.path)
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        query(
            &home,
            "SELECT thread_id, project_id, parent_thread_id, root_thread_id, relationship_to_parent,
        thread_role, repo_key, project_title, workspace_root, updated_at > created_at
        FROM dim_t3_thread ORDER BY thread_id"
        ),
        json!([
            ["thread-ag", "project-fixture", "thread-claude", "thread-codex", null,
             "subagent", "unknown", "Fixture project", "/fixture/workspace", true],
            ["thread-claude", "project-fixture", "thread-codex", "thread-codex", "subagent",
             "subagent", "unknown", "Fixture project", "/fixture/workspace", true],
            ["thread-codex", "project-fixture", null, "thread-codex", null,
             "top_level", "unknown", "Fixture project", "/fixture/workspace", true],
            ["thread-custom", "removed-project", null, "thread-custom", null,
             "top_level", "unknown", null, null, true],
            ["thread-cycle-a", "project-fixture", "thread-cycle-b", null, null,
             "subagent", "unknown", "Fixture project", "/fixture/workspace", true],
            ["thread-cycle-b", "project-fixture", "thread-cycle-a", null, null,
             "subagent", "unknown", "Fixture project", "/fixture/workspace", true],
            ["thread-missing-parent", "project-fixture", "removed-thread", null, null,
             "subagent", "unknown", "Fixture project", "/fixture/workspace", true],
            ["thread-role-only", "project-fixture", null, null, "subagent",
             "subagent", "unknown", "Fixture project", "/fixture/workspace", true]
        ])
    );
    assert_eq!(
        query(
            &home,
            "SELECT machine_key, epoch_ms(coverage_start_at),
        epoch_ms(latest_interaction_at), epoch_ms(latest_run_at), materialized_at IS NOT NULL
        FROM dim_t3_source"
        ),
        json!([[
            "host-b",
            1796078700000_i64,
            1796091600789_i64,
            1796092680000_i64,
            true
        ]])
    );

    let hours = "SELECT hour_start IS NOT NULL, epoch_ms(hour_start), date_key, typed_messages,
        user_input_issued, user_input_answered, secret_prompts, secret_saved
        FROM fact_t3_owner_interaction_hour ORDER BY hour_start";
    let expected_hours = json!([
        [true, 1796079600000_i64, 20261130, 0, 1, 0, 0, 0],
        [true, 1796083200000_i64, 20261201, 2, 3, 0, 1, 0],
        [true, 1796086800000_i64, 20261201, 1, 1, 1, 1, 0],
        [true, 1796090400000_i64, 20261201, 0, 0, 1, 1, 1]
    ]);
    assert_eq!(query(&home, hours), expected_hours);
    assert_eq!(
        query(
            &home,
            "SELECT machine_key, date_key, sum(typed_messages),
        sum(user_input_issued), sum(user_input_answered), sum(secret_prompts), sum(secret_saved)
        FROM fact_t3_owner_interaction_hour GROUP BY machine_key, date_key ORDER BY date_key"
        ),
        json!([
            ["host-b", 20261130, 0, 1, 0, 0, 0],
            ["host-b", 20261201, 3, 4, 2, 3, 1]
        ])
    );

    assert_eq!(
        query(
            &home,
            "SELECT request_id, thread_id, run_id, kind, status, has_answers,
        issued_at IS NOT NULL, resolved_at IS NOT NULL, duration_ms
        FROM fact_t3_wait ORDER BY request_id"
        ),
        json!([
            [
                "approval",
                "thread-claude",
                "run-claude",
                "approval",
                "resolved",
                false,
                true,
                true,
                60250
            ],
            [
                "input-answered",
                "thread-codex",
                "run-codex",
                "user_input",
                "resolved",
                true,
                true,
                true,
                5100000
            ],
            [
                "input-array",
                "thread-codex",
                null,
                "user_input",
                "resolved",
                false,
                true,
                true,
                6120000
            ],
            [
                "input-empty-object",
                "thread-codex",
                null,
                "user_input",
                "resolved",
                true,
                true,
                true,
                5400000
            ],
            [
                "input-expired",
                "thread-codex",
                null,
                "user_input",
                "expired",
                true,
                true,
                true,
                600000
            ],
            [
                "input-pending",
                "thread-codex",
                null,
                "user_input",
                "pending",
                false,
                true,
                false,
                null
            ],
            [
                "other",
                "thread-ag",
                null,
                "unknown",
                "unknown",
                false,
                true,
                false,
                null
            ],
            [
                "permission",
                "thread-ag",
                null,
                "approval",
                "cancelled",
                false,
                true,
                true,
                null
            ]
        ])
    );
    assert_eq!(
        query(
            &home,
        "SELECT run_id, thread_id, ordinal, provider, provider_instance_id, native_session_id,
        status, selected_model, executed_model, requested_at IS NOT NULL,
        started_at IS NOT NULL, completed_at IS NOT NULL, duration_ms, failed
        FROM fact_t3_run WHERE run_id IN ('run-ag', 'run-claude', 'run-codex', 'run-custom', 'run-queued') ORDER BY run_id"
        ),
        json!([
            [
                "run-ag",
                "thread-ag",
                1,
                "antigravity",
                "local-ag-instance",
                null,
                "waiting",
                null,
                null,
                true,
                false,
                false,
                null,
                false
            ],
            [
                "run-claude",
                "thread-claude",
                3,
                "claude",
                "local-claude-instance",
                "claude-id",
                "failed",
                null,
                null,
                true,
                true,
                true,
                840000,
                true
            ],
            [
                "run-codex",
                "thread-codex",
                1,
                "codex",
                "local-codex-instance",
                "00000000-0000-4000-8000-000000000002",
                "completed",
                "fixture-codex-selected",
                "fixture-codex-executed",
                true,
                true,
                true,
                3333,
                false
            ],
            [
                "run-custom",
                "thread-custom",
                1,
                "unknown",
                "local-custom-instance",
                null,
                "cancelled",
                null,
                null,
                true,
                false,
                false,
                null,
                false
            ],
            [
                "run-queued",
                "thread-codex",
                2,
                "codex",
                null,
                null,
                "queued",
                null,
                null,
                true,
                false,
                false,
                null,
                false
            ]
        ])
    );
    assert_eq!(
        query(
            &home,
            "SELECT run_id, provider, native_session_id FROM fact_t3_run
             WHERE run_id LIKE 'run-%' ORDER BY run_id"
        ),
        json!([
            ["run-ag", "antigravity", null],
            ["run-claude", "claude", "claude-id"],
            [
                "run-claude-agent",
                "claudeAgent",
                "00000000-0000-4000-8000-000000000003"
            ],
            ["run-claude-queued", "claudeAgent", null],
            ["run-codex", "codex", "00000000-0000-4000-8000-000000000002"],
            ["run-custom", "unknown", null],
            ["run-empty", "claudeAgent", null],
            ["run-invalid", "codex", null],
            ["run-mismatch", "claudeAgent", null],
            ["run-null", "codex", null],
            ["run-number", "claudeAgent", null],
            ["run-object", "codex", null],
            ["run-queued", "codex", null],
            ["run-weak", "claudeAgent", null],
            ["run-whitespace", "claudeAgent", null]
        ])
    );
    assert_eq!(
        query(
            &home,
            "SELECT r.run_id, t.thread_id, d.native_session_id FROM fact_t3_run r
             JOIN dim_session d ON d.harness_key = IF(r.provider = 'claudeAgent', 'claude', r.provider)
                               AND d.native_session_id = r.native_session_id
             JOIN dim_t3_thread t ON t.machine_key = r.machine_key AND t.thread_id = r.thread_id
             WHERE r.run_id IN ('run-codex', 'run-claude-agent') ORDER BY r.run_id"
        ),
        json!([
            ["run-claude-agent", "thread-claude", "00000000-0000-4000-8000-000000000003"],
            ["run-codex", "thread-codex", "00000000-0000-4000-8000-000000000002"]
        ])
    );

    materialize(&home, Some(&path));
    assert_eq!(query(&home, hours), expected_hours);
    verify_factory_queries(&home);
    home.write(hostname, b"host-c\n");
    materialize(&home, Some(&path));
    home.write(hostname, b"host-b\n");
    sqlite
        .execute_batch(
            "DELETE FROM orchestration_v2_projection_messages;
        DELETE FROM orchestration_v2_projection_runtime_requests;
        DELETE FROM orchestration_v2_projection_turn_items;
        DELETE FROM orchestration_v2_projection_runs;
        DELETE FROM orchestration_v2_projection_threads",
        )
        .unwrap();
    materialize(&home, Some(&path));
    materialize(&home, None);
    assert_eq!(
        query(
            &home,
            "SELECT s.machine_key, s.coverage_start_at IS NOT NULL,
        s.latest_interaction_at IS NOT NULL, s.latest_run_at IS NOT NULL,
        (SELECT count(*) FROM fact_t3_owner_interaction_hour h WHERE h.machine_key = s.machine_key),
        (SELECT count(*) FROM fact_t3_wait w WHERE w.machine_key = s.machine_key),
        (SELECT count(*) FROM fact_t3_run r WHERE r.machine_key = s.machine_key),
        (SELECT count(*) FROM dim_t3_thread t WHERE t.machine_key = s.machine_key)
        FROM dim_t3_source s ORDER BY s.machine_key"
        ),
        json!([
            ["host-b", false, false, false, 0, 0, 0, 0],
            ["host-c", true, true, true, 4, 8, 15, 8]
        ])
    );
}

#[cfg(feature = "asi-query")]
#[test]
fn t3_materialization_combines_three_hosts_and_only_replaces_changed_snapshots() {
    use semon_push::{
        receiver::T3_TELEMETRY_FILE,
        wire::{T3_TELEMETRY_VERSION, T3TelemetryPush},
    };

    let home = fixture::Fixture::new();
    home.write("empty-proc/sys/kernel/hostname", b"host-b\n");
    home.write("machine-id", b"11111111111111111111111111111111\n");
    let machine_id_path = home.root.join("machine-id");
    let store = home.root.join("state/analytics-store");
    let local_db = home.root.join("local.sqlite");
    Connection::open(&local_db)
        .unwrap()
        .execute_batch(SCHEMA)
        .unwrap();
    let snapshot = semon_sessions::read_t3_telemetry(&local_db, None, false).unwrap();
    let host_a = "machine-aaaaaaaaaaaaaaaa";
    let host_c = "machine-bbbbbbbbbbbbbbbb";
    let local_mirror = "machine-cccccccccccccccc";
    home.write(
        "received/enrollment/registry.json",
        json!({
            "format": semon_sessions::received_registry::RECEIVER_FORMAT,
            "machines": [
                {"id":host_a, "directory":host_a, "owner_name":"host-a"},
                {"id":host_c, "directory":host_c, "owner_name":null},
                {"id":local_mirror, "directory":local_mirror, "owner_name":"Local mirror"}
            ]
        })
        .to_string()
        .as_bytes(),
    );
    let write_snapshot = |id, payload: &T3TelemetryPush| {
        home.write(
            &format!("received/machines/{id}/{T3_TELEMETRY_FILE}"),
            &serde_json::to_vec(payload).unwrap(),
        );
    };
    let mut updated = T3TelemetryPush {
        version: T3_TELEMETRY_VERSION,
        observed_at_ms: 1,
        snapshot,
    };
    for (id, hostname, host_id) in [
        (host_a, "remote-host", "a".repeat(64)),
        (host_c, "host-c", "b".repeat(64)),
        (
            local_mirror,
            "host-b",
            "36e593bd7b71bfcd0d3796c23b8e5cf47b9366f55925f9ed2678324efdeda747".into(),
        ),
    ] {
        home.write(
            &format!("received/machines/{id}/facts.json"),
            &serde_json::to_vec(&semon_sessions::Facts {
                version: semon_sessions::FACTS_VERSION,
                hostname: hostname.into(),
                host_id: Some(format!("host-id:{host_id}")),
                ..Default::default()
            })
            .unwrap(),
        );
        write_snapshot(id, &updated);
    }
    let materialize = || {
        let output = home
            .command(env!("CARGO_BIN_EXE_semon"))
            .env("SEMON_HOST_ID_PATH", &machine_id_path)
            .env("SEMON_PRICING_REFRESH", "off")
            .args(["analytics", "materialize", "--all", "--proc-root"])
            .arg(home.root.join("empty-proc"))
            .arg("--cache")
            .arg(home.root.join("state/index.json"))
            .arg("--t3-db")
            .arg(&local_db)
            .arg("--machines")
            .arg(home.root.join("received"))
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert!(
            stderr.contains("its stable identity matches the local machine"),
            "{stderr}"
        );
        semon_asi::read_manifest(&store).unwrap().unwrap()
    };
    let first = materialize();
    assert_eq!(first.schema_version, 11);
    assert_eq!(first.files_of("fact_t3_owner_interaction_hour").count(), 6);
    assert_eq!(
        query(
            &home,
            "SELECT machine_key FROM dim_t3_source ORDER BY machine_key"
        ),
        json!([["host-a"], ["host-b"], ["host-c"]])
    );
    let hours = "SELECT machine_key, count(*), sum(typed_messages)
        FROM fact_t3_owner_interaction_hour GROUP BY machine_key ORDER BY machine_key";
    assert_eq!(
        query(&home, hours),
        json!([["host-a", 4, 3], ["host-b", 4, 3], ["host-c", 4, 3]])
    );
    let identical = materialize();
    assert_eq!(identical.generation, first.generation);
    assert_eq!(identical.global_files, first.global_files);

    updated.observed_at_ms += 1;
    updated.snapshot.interactions.clear();
    updated
        .snapshot
        .interactions
        .push(semon_asi::projection::t3::InteractionHour {
            hour_start: 1796083200000,
            first_at: 1796083200000,
            latest_at: 1796083200000,
            typed_messages: 1,
            user_input_issued: 0,
            user_input_answered: 0,
            secret_prompts: 0,
            secret_saved: 0,
        });
    write_snapshot(host_a, &updated);
    let replaced = materialize();
    assert_eq!(replaced.generation, first.generation + 1);
    for table in ["dim_t3_thread", "fact_t3_wait", "fact_t3_run"] {
        assert_eq!(
            replaced.files_of(table).collect::<Vec<_>>(),
            first.files_of(table).collect::<Vec<_>>(),
        );
    }
    assert_eq!(
        query(&home, hours),
        json!([["host-a", 1, 1], ["host-b", 4, 3], ["host-c", 4, 3]])
    );
    updated.observed_at_ms += 1;
    write_snapshot(host_a, &updated);
    assert_eq!(materialize().generation, replaced.generation);
}

#[test]
fn standalone_t3_materialization_updates_private_sidecar_without_parquet_churn() {
    let home = fixture::Fixture::new();
    home.write("empty-proc/sys/kernel/hostname", b"local-fixture\n");
    let db = home.root.join("source.sqlite");
    let sqlite = Connection::open(&db).unwrap();
    sqlite.execute_batch(SCHEMA).unwrap();
    materialize(&home, Some(&db));

    let root = home.root.join("state/analytics-store");
    let file = root.join("local-t3-telemetry.json");
    let first = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert_eq!(semon_asi::schema::ASI_SCHEMA_VERSION, 11);
    assert_eq!(first.schema_version, 11);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let cursor = root.join("local-t3-cursor.json.zst");
        assert_eq!(
            cursor.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let read = || {
        let body = std::fs::read_to_string(&file).unwrap();
        assert!(body.len() <= 4_500_000);
        assert!(!body.contains(PRIVATE));
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let initial = read();
    assert_eq!(initial["threads"], json!([]));
    assert_eq!(initial["interactions"], json!([]));
    assert_eq!(initial["waits"], json!([]));
    assert_eq!(initial["runs"], json!([]));
    assert_eq!(initial["wb_messages"][1]["goal_id"], "weekly-1");
    assert_eq!(initial["eta_extracts"][0]["mismatch_minutes"], 20);
    sqlite
        .execute(
            "UPDATE orchestration_v2_projection_messages
            SET payload_json = replace(payload_json, 'goal=weekly-1', 'goal=weekly-2')
          WHERE message_id = 'wb-task'",
            [],
        )
        .unwrap();
    materialize(&home, Some(&db));
    assert_eq!(read()["wb_messages"][1]["goal_id"], "weekly-2");
    let observed = initial["wb_messages"][1]["observed_at"].as_i64().unwrap();
    let window =
        semon_sessions::t3_sidecar::load_local_t3_sidecar_window(&root, observed, observed)
            .unwrap()
            .unwrap();
    assert_eq!(window.wb_messages[1].goal_id.as_deref(), Some("weekly-2"));
    let updated = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert_eq!(updated.generation, first.generation);
    assert_eq!(updated.t3_snapshots, first.t3_snapshots);
}

#[test]
fn eval_extractor_returns_only_structured_predictions_in_default_builds() {
    let home = fixture::Fixture::new();
    let db = home.root.join("source.sqlite");
    Connection::open(&db)
        .unwrap()
        .execute_batch(SCHEMA)
        .unwrap();
    // Force multiple SQL batches while keeping the result order deterministic.
    let ids = std::iter::once("# fixture IDs\n\nwb-task\nwb-result".to_owned())
        .chain((0..201).map(|index| format!("missing-{index}")))
        .chain(std::iter::once("web".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
    home.write("ids.txt", ids.as_bytes());
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args([
            "analytics",
            "eval-extractor",
            "--extractor",
            "eta",
            "--t3-db",
        ])
        .arg(&db)
        .arg("--ids")
        .arg(home.root.join("ids.txt"))
        .arg("--json")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(!stdout.contains(PRIVATE) && !stderr.contains(PRIVATE));
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(result["schema"], "semon-eval-extractor/v1");
    assert_eq!(result["version"], "eta-v1");
    assert_eq!(result["predictions"][0]["messageId"], "wb-task");
    assert_eq!(
        result["predictions"][0]["prediction"]["method"],
        "absolute_preferred_mismatch"
    );
    assert_eq!(
        result["predictions"][1],
        json!({"messageId":"wb-result","prediction":null})
    );
    assert_eq!(
        result["predictions"][2],
        json!({"messageId":"web","prediction":null})
    );
    assert_eq!(result["missingIds"].as_array().unwrap().len(), 201);
    assert_eq!(result["missingIds"][0], "missing-0");
    assert_eq!(result["missingIds"][200], "missing-200");
}

#[cfg(feature = "asi-query")]
#[test]
fn t3_delegation_keeps_exact_dispatch_and_retry_keys_in_published_rows() {
    let home = fixture::Fixture::new();
    home.write("empty-proc/sys/kernel/hostname", b"host-b\n");
    let path = home.root.join("native-t3.sqlite");
    let source = Connection::open(&path).unwrap();
    source.execute_batch(SCHEMA).unwrap();
    materialize(&home, Some(&path));
    assert_eq!(
        query(&home, "SELECT lineage_coverage FROM dim_t3_lineage_source"),
        json!([["unsupported"]])
    );

    source
        .execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-delegation.sql"
        ))
        .unwrap();
    let snapshot = semon_sessions::read_t3_telemetry(&path, None, false).unwrap();
    assert!(
        !serde_json::to_string(&snapshot.lineage)
            .unwrap()
            .contains(PRIVATE)
    );
    let payload = semon_push::wire::T3TelemetryPush {
        version: semon_push::wire::T3_TELEMETRY_VERSION,
        observed_at_ms: 1,
        snapshot,
    };
    let mut wire: semon_push::wire::T3TelemetryPush =
        serde_json::from_slice(&serde_json::to_vec(&payload).unwrap()).unwrap();
    assert!(wire.validate().is_ok());
    use semon_asi::projection::t3::{LineageCoverage, Snapshot};
    use semon_sessions::t3_sidecar::trim_snapshot_to_bytes;

    // The nested dispatch has a single observation. Other dispatches' verified
    // observations cannot satisfy it, even while all base rows are present.
    wire.snapshot
        .lineage
        .child_runs
        .retain(|run| run.delegate_id.as_deref() != Some("delegate-nested"));
    assert_eq!(wire.validate(), Err("invalid T3 delegation lineage"));
    let missing_observation = wire.snapshot.clone();

    wire.snapshot = payload.snapshot.clone();
    wire.snapshot
        .lineage
        .child_runs
        .retain(|run| run.child_run_id != "run-claude-retry");
    assert!(wire.validate().is_ok());

    wire.snapshot = payload.snapshot.clone();
    let duplicate = wire.snapshot.lineage.child_runs[0].clone();
    wire.snapshot.lineage.child_runs.push(duplicate);
    assert_eq!(wire.validate(), Err("invalid T3 delegation lineage"));

    let mut nested = payload.snapshot.clone();
    nested
        .lineage
        .dispatches
        .retain(|dispatch| dispatch.delegate_id == "delegate-nested");
    nested
        .lineage
        .child_runs
        .retain(|run| run.delegate_id.as_deref() == Some("delegate-nested"));
    wire.snapshot = nested.clone();
    assert!(wire.validate().is_ok());

    for thread_id in ["thread-claude", "thread-ag"] {
        wire.snapshot = nested.clone();
        wire.snapshot
            .threads
            .retain(|row| row.thread_id != thread_id);
        assert_eq!(
            wire.validate(),
            Err("invalid T3 delegation lineage"),
            "{thread_id}"
        );
    }
    for run_id in ["run-claude-retry", "run-ag"] {
        wire.snapshot = nested.clone();
        wire.snapshot.runs.retain(|row| row.run_id != run_id);
        assert_eq!(
            wire.validate(),
            Err("invalid T3 delegation lineage"),
            "{run_id}"
        );

        wire.snapshot = nested.clone();
        wire.snapshot
            .runs
            .iter_mut()
            .find(|row| row.run_id == run_id)
            .unwrap()
            .thread_id = "thread-codex".into();
        assert_eq!(
            wire.validate(),
            Err("invalid T3 delegation lineage"),
            "{run_id}"
        );
    }
    wire.snapshot = nested;
    let observation = &mut wire.snapshot.lineage.child_runs[0];
    observation.child_thread_id = "thread-codex".into();
    observation.child_run_id = "run-codex".into();
    assert_eq!(wire.validate(), Err("invalid T3 delegation lineage"));

    let base = Snapshot {
        lineage: Default::default(),
        ..payload.snapshot.clone()
    };
    let budget = serde_json::to_vec(&base).unwrap().len() + 128;
    assert!(serde_json::to_vec(&payload.snapshot).unwrap().len() > budget);
    let trimmed = trim_snapshot_to_bytes(payload.snapshot.clone(), budget).unwrap();
    assert!(serde_json::to_vec(&trimmed).unwrap().len() <= budget);
    assert_eq!(trimmed.lineage.coverage, LineageCoverage::OmittedForSize);
    assert!(trimmed.lineage.dispatches.is_empty());
    assert!(trimmed.lineage.child_runs.is_empty());
    assert_eq!(trimmed.threads.len(), base.threads.len());
    assert_eq!(trimmed.runs.len(), base.runs.len());
    assert!(!trimmed.runs_truncated);
    wire.snapshot = trimmed;
    assert!(wire.validate().is_ok());

    let budget = serde_json::to_vec(&payload.snapshot).unwrap().len() + 128;
    let mut padded = payload.snapshot.clone();
    padded
        .threads
        .iter_mut()
        .find(|row| row.thread_id == "thread-ag")
        .unwrap()
        .project_title = Some("x".repeat(budget));
    wire.snapshot = trim_snapshot_to_bytes(padded, budget).unwrap();
    assert_eq!(
        wire.snapshot.lineage.coverage,
        LineageCoverage::OmittedForSize
    );
    assert_eq!(wire.snapshot.threads.len(), base.threads.len() - 1);
    assert_eq!(wire.snapshot.runs.len(), base.runs.len());
    assert!(!wire.snapshot.runs_truncated);
    assert!(wire.validate().is_ok());

    let mut padded = payload.snapshot.clone();
    let mut unrelated = padded.runs[0].clone();
    unrelated.run_id = "oversized-unrelated-run".into();
    let budget = serde_json::to_vec(&padded).unwrap().len() + 128;
    unrelated.selected_model = Some("x".repeat(budget));
    padded.runs.push(unrelated);
    let trimmed = trim_snapshot_to_bytes(padded, budget).unwrap();
    assert!(serde_json::to_vec(&trimmed).unwrap().len() <= budget);
    assert_eq!(trimmed.lineage, payload.snapshot.lineage);
    assert!(trimmed.runs_truncated);
    wire.snapshot = trimmed;
    assert!(wire.validate().is_ok());

    materialize(&home, Some(&path));
    {
        let root = home.root.join("state/analytics-store");
        let mut store = semon_asi::Store::open(&root).unwrap();
        let last_good = store.manifest().clone();
        let enrollment = last_good.t3_snapshots["host-b"].enrollment_id.as_deref();
        let mut missing_endpoint = payload.snapshot.clone();
        missing_endpoint.runs.retain(|run| run.run_id != "run-ag");
        for snapshot in [missing_observation, missing_endpoint] {
            let error = semon_asi::publish::publish_t3_snapshot(
                &mut store,
                "host-b",
                enrollment,
                snapshot,
                Default::default(),
            )
            .unwrap_err();
            assert!(matches!(
                error,
                semon_asi::Error::Invalid(message) if message == "invalid T3 delegation lineage"
            ));
            assert_eq!(store.manifest(), &last_good);
            assert_eq!(
                semon_asi::read_manifest(&root).unwrap(),
                Some(last_good.clone())
            );
        }
    }
    assert_eq!(
        query(&home, "SELECT lineage_coverage FROM dim_t3_lineage_source"),
        json!([["supported"]])
    );
    assert_eq!(
        query(
            &home,
            "SELECT delegate_id, parent_run_id, parent_node_id, ambiguity_reason
             FROM fact_t3_delegation WHERE machine_key = 'host-b' ORDER BY delegate_id"
        ),
        json!([
            [
                "delegate-ambiguous",
                "run-codex",
                "root-codex",
                "child_run_unmatched"
            ],
            ["delegate-first", "run-codex", "root-codex", null],
            [
                "delegate-missing",
                "run-claude",
                "wrong-node",
                "parent_run_unmatched"
            ],
            [
                "delegate-nested",
                "run-claude-retry",
                "root-claude-retry",
                null
            ],
            [
                "delegate-remote",
                "run-codex",
                "root-codex",
                "remote_origin_unmapped"
            ],
            [
                "delegate-remote-old",
                "run-codex",
                "root-codex",
                "remote_run_missing"
            ]
        ])
    );
    assert_eq!(
        query(
            &home,
            "SELECT delegate_id, child_run_id, evidence, ambiguity_reason
             FROM fact_t3_delegation_run WHERE machine_key = 'host-b' ORDER BY child_run_id"
        ),
        json!([
            ["delegate-nested", "run-ag", "delegated_task_id", null],
            ["delegate-first", "run-claude", "spawn_transfer", null],
            ["delegate-first", "run-claude-retry", "continuation", null],
            [null, "run-cycle-one", null, "cyclic_run_continuation"],
            [null, "run-cycle-two", null, "cyclic_run_continuation"],
            [null, "run-orphan", null, "delegate_unmatched"]
        ])
    );
    assert_eq!(
        query(
            &home,
            "SELECT remote_environment_id, remote_thread_id, remote_run_id
             FROM fact_t3_delegation WHERE delegate_id = 'delegate-remote'"
        ),
        json!([["env-fixture", "thread-custom", "run-custom"]])
    );

    let remote_query = include_str!("../../../docs/reference/t3-delegation.md")
        .split_once("```sql\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let remote = |machine| {
        query_with_params(
            &home,
            remote_query,
            &json!(["host-b", "env-fixture", machine]),
        )
    };
    assert_eq!(remote("host-b")[0][1], Value::Null);
    assert_eq!(remote("host-b")[0][5], "remote_origin_unmapped");
    assert_eq!(
        remote("host-remote")[0][5],
        "remote_run_coverage_incomplete"
    );

    let mut other = payload.snapshot;
    other.lineage = Default::default();
    let publish_destination = |snapshot: Snapshot| {
        let mut store = semon_asi::Store::open(&home.root.join("state/analytics-store")).unwrap();
        semon_asi::publish::publish_t3_snapshot(
            &mut store,
            "host-remote",
            None,
            snapshot,
            Default::default(),
        )
        .unwrap();
    };
    let budget = serde_json::to_vec(&other).unwrap().len() + 128;
    for (omit_thread, omit_run, reason) in [
        (true, false, "remote_thread_coverage_incomplete"),
        (true, true, "remote_thread_coverage_incomplete"),
        (false, true, "remote_run_coverage_incomplete"),
    ] {
        let mut destination = other.clone();
        if omit_thread {
            destination
                .threads
                .iter_mut()
                .find(|row| row.thread_id == "thread-custom")
                .unwrap()
                .project_title = Some("x".repeat(budget));
        }
        if omit_run {
            destination
                .runs
                .iter_mut()
                .find(|row| row.run_id == "run-custom")
                .unwrap()
                .selected_model = Some("x".repeat(budget));
        }
        let trimmed = trim_snapshot_to_bytes(destination, budget).unwrap();
        assert_eq!(
            trimmed.threads.len(),
            other.threads.len() - usize::from(omit_thread)
        );
        assert_eq!(trimmed.runs.len(), other.runs.len() - usize::from(omit_run));
        assert_eq!(trimmed.runs_truncated, omit_run);
        publish_destination(trimmed);
        let mapped = remote("host-remote");
        assert_eq!(mapped[0][1], Value::Null);
        assert_eq!(mapped[0][5], reason);
    }

    for (thread_id, run_id) in [
        ("thread-codex", "run-custom"),
        ("thread-custom", "different-run"),
    ] {
        let mut destination = other.clone();
        let run = destination
            .runs
            .iter_mut()
            .find(|run| run.run_id == "run-custom")
            .unwrap();
        run.thread_id = thread_id.into();
        run.run_id = run_id.into();
        publish_destination(destination);
        let mapped = remote("host-remote");
        assert_eq!(mapped[0][1], Value::Null);
        assert_eq!(mapped[0][5], "remote_run_unmatched");
    }

    other.runs_truncated = true;
    publish_destination(other);
    let mapped = remote("host-remote");
    assert_eq!(mapped[0][0], "delegate-remote");
    assert_eq!(mapped[0][1], "host-remote");
    assert_eq!(mapped[0][5], Value::Null);
    assert_eq!(mapped[1][1], Value::Null);
    assert_eq!(mapped[1][5], "remote_run_missing");

    for params in [
        json!(["host-b", "wrong-environment", "host-remote"]),
        json!(["host-b", null, "host-remote"]),
        json!(["host-b", "env-fixture", null]),
    ] {
        let mapped = query_with_params(&home, remote_query, &params);
        assert_eq!(mapped[0][1], Value::Null);
        assert_eq!(mapped[0][5], "remote_origin_unmapped");
    }

    // A change only in the native subagent table must invalidate the publish digest.
    source
        .execute_batch(
            "UPDATE orchestration_v2_projection_subagents
                SET status = 'completed', completed_at = '2026-12-01T03:00:00Z'
              WHERE subagent_id = 'delegate-remote'",
        )
        .unwrap();
    materialize(&home, Some(&path));
    assert_eq!(
        query(
            &home,
            "SELECT status FROM fact_t3_delegation WHERE delegate_id = 'delegate-remote'"
        ),
        json!([["completed"]])
    );
}
