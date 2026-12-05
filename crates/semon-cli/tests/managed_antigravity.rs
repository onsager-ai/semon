#![cfg(feature = "asi-query")]

#[path = "../../../tests/support/native_home_cli.rs"]
mod fixture;

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use rusqlite::{Connection, params};
use serde_json::{Value, json};

const MANIFEST: &str =
    include_str!("../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/manifest.json");
const PROJECTIONS: &str = include_str!(
    "../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/t3-projections.jsonl"
);
const CASCADE: &str = include_str!(
    "../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/conversations/fixture-cascade+.db.sql"
);
const NEXT: &str = include_str!(
    "../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/conversations/fixture-next.db.sql"
);
const SCORECARD: &str = include_str!("../../../docs/examples/peirce-antigravity.sql");
const TRANSCRIPT: &str = include_str!(
    "../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/native-transcript.jsonl"
);
const TRANSCRIPT_USAGE: &str =
    include_str!("../../../docs/examples/antigravity-transcript-usage.sql");
const PRIVATE: &str = "synthetic-private-content-must-stay-in-source";

#[test]
fn native_transcript_adds_scoped_usage_to_a_populated_v6_store() {
    let home = fixture::Fixture::new();
    let local = &home.root;
    let default_materialize = || {
        let output = home
            .command(env!("CARGO_BIN_EXE_semon"))
            .env("SEMON_PRICING_REFRESH", "off")
            .args(["analytics", "materialize", "--all", "--proc-root"])
            .arg(local.join("empty-proc"))
            .arg("--cache")
            .arg(local.join("state/index.json"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    default_materialize();
    let (db, _native) = sources(local, "fixture east");
    db.execute_batch(
        "UPDATE orchestration_v2_projection_provider_turns
         SET completed_at = '2026-11-29T00:11:11Z', started_at = '2026-11-29T00:11:10Z',
             payload_json = json_set(payload_json, '$.turnTokenUsage',
                 json('{\"usageScope\":\"main_agent\",\"usageStatus\":\"complete\",\"inputTokens\":38789,\"outputTokens\":469,\"cachedInputTokens\":0}'))
         WHERE provider_turn_id = 'fixture-turn-3';
         INSERT INTO orchestration_v2_projection_threads VALUES
            ('unrelated-thread', NULL, NULL, '{}');
         INSERT INTO orchestration_v2_projection_provider_threads VALUES
            ('unrelated-provider', 'unrelated-thread', 'antigravity', 'unrelated-instance',
             '{\"nativeThreadRef\":{\"driver\":\"antigravity\",\"strength\":\"strong\",\"nativeId\":\"fixture-cascade+\"}}');",
    ).unwrap();
    let managed_command = || {
        let mut command = materialize_command(local, false);
        command.args(["--t3-provider-instance", "unrelated-instance"]);
        command
    };
    let output = managed_command().output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let origin = semon_sessions::read_analytics_namespace(&local.join("state"))
        .unwrap()
        .unwrap();
    let public_rows = |table: &semon_asi::schema::Table, order| {
        let columns = table
            .columns
            .iter()
            .map(|column| column.name)
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT {columns} FROM {} ORDER BY {order}", table.name);
        query(local, &sql, "[]")["rows"].clone()
    };
    let baseline = || {
        use semon_asi::schema::{DIM_SESSION, FACT_ANTIGRAVITY_RUN, FACT_TURN};
        [
            public_rows(&FACT_TURN, "turn_uid"),
            public_rows(&FACT_ANTIGRAVITY_RUN, "run_id"),
            public_rows(&DIM_SESSION, "session_uid"),
            query(
                local,
                "SELECT * FROM cost_by_day ORDER BY model_key, date_key, repo_key, price_version",
                "[]",
            )["rows"]
                .clone(),
        ]
    };
    let before = baseline();
    assert!(before[2].as_array().unwrap().len() > 2);
    assert_eq!(
        query(
            local,
            "SELECT thread_id FROM dim_session WHERE provider_instance_id = 'unrelated-instance'",
            "[]"
        )["rows"],
        json!([["unrelated-thread"]])
    );
    assert_eq!(
        query(
            local,
            "SELECT input_tokens FROM fact_turn WHERE provider_turn_id = 'fixture-turn-3'",
            "[]"
        )["rows"],
        json!([[38789]])
    );
    let empty = query(
        local,
        "SELECT step_index, observed_at FROM fact_antigravity_transcript_step",
        "[]",
    );
    assert_eq!(
        empty["asi_schema_version"],
        semon_asi::schema::ASI_SCHEMA_VERSION
    );
    assert_eq!(empty["rows"], json!([]));
    assert_eq!(empty["columns"][0]["type"], "BIGINT");
    assert_eq!(empty["columns"][1]["type"], "TIMESTAMP WITH TIME ZONE");

    let account = "userdata/providers/antigravity/fixture-account";
    let log_dir = format!("{account}/antigravity-acp/brain/fixture-next/.system_generated/logs");
    let transcript = format!("{log_dir}/transcript.jsonl");
    home.write(&transcript, TRANSCRIPT.as_bytes());
    home.write(
        &format!("{log_dir}/transcript_full.jsonl"),
        b"unsupported alternative",
    );
    let publish = || {
        managed_command()
            .arg("--antigravity-transcript-account")
            .arg(local.join(account))
            .args(["--antigravity-transcript-conversation", "fixture-next"])
            .output()
            .unwrap()
    };
    let result = publish();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let uid = format!("{origin}/antigravity/fixture-next");
    let sql = "SELECT t.session_uid, t.step_index, step_kind, executed_model, input_tokens, cache_read_tokens, output_tokens, cache_write_tokens, reasoning_tokens, p.usd_est FROM fact_antigravity_transcript_step t JOIN v_transcript_step_cost p USING (dt, session_uid, step_index) ORDER BY t.step_index";
    let expected = json!([
        [
            uid,
            4,
            "planner_response",
            "gemini-4-neon-high",
            38789,
            0,
            469,
            null,
            null,
            null
        ],
        [
            uid,
            8,
            "planner_response",
            "gemini-4-neon-high",
            0,
            null,
            30,
            null,
            null,
            null
        ],
        [
            uid,
            9,
            "checkpoint",
            null,
            7423,
            506435,
            5458,
            null,
            null,
            null
        ]
    ]);
    assert_eq!(query(local, sql, "[]")["rows"], expected);
    let params = json!([uid, "2026-11-29T00:11:11Z", "2026-11-29T02:30:18Z"]);
    assert_eq!(
        query(local, TRANSCRIPT_USAGE, &params.to_string())["rows"],
        json!([["gemini-4-neon-high", 2, 2, 38789, 1, 0, 2, 499, 0, null]])
    );
    for conversation in [
        format!("{origin}/antigravity/fixture-cascade%2B"),
        "different-origin/antigravity/fixture-next".into(),
    ] {
        let mut params = params.clone();
        params[0] = json!(conversation);
        assert_eq!(
            query(local, TRANSCRIPT_USAGE, &params.to_string())["rows"],
            json!([])
        );
    }

    let result = publish();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    default_materialize();
    assert_eq!(baseline(), before);
    assert_eq!(query(local, sql, "[]")["rows"], expected);
    assert_eq!(
        semon_sessions::read_analytics_namespace(&local.join("state"))
            .unwrap()
            .unwrap(),
        origin
    );

    let export = local.join("custody-export");
    let result = Command::new(env!("CARGO_BIN_EXE_semon"))
        .args(["analytics", "export"])
        .arg(&export)
        .arg("--cache")
        .arg(local.join("state/index.json"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let receipt = semon_asi::export::verify_export(&export).unwrap();
    assert!(receipt.files.iter().any(|file| {
        file.path
            .starts_with("analytics/fact_antigravity_transcript_step/")
    }));
    assert!(
        receipt
            .files
            .iter()
            .all(|file| !file.path.contains("transcript.jsonl")
                && !file.path.contains("fixture-account"))
    );

    db.execute_batch(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES
            ('competing-provider', 'other-thread', 'antigravity', 'other-instance',
             '{\"nativeThreadRef\":{\"driver\":\"antigravity\",\"strength\":\"strong\",\"nativeId\":\"fixture-next\"}}');",
    ).unwrap();
    let result = publish();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("one strong binding"));
    db.execute_batch("DELETE FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id = 'competing-provider'").unwrap();
    db.execute_batch(
        "UPDATE orchestration_v2_projection_provider_threads
         SET payload_json = json_set(payload_json, '$.nativeThreadRef.nativeId', 'fixture-cascade+')
         WHERE provider_thread_id = 'fixture-provider-native';",
    )
    .unwrap();
    let result = publish();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("one strong binding"));
    db.execute_batch(
        "UPDATE orchestration_v2_projection_provider_threads
         SET payload_json = json_set(payload_json, '$.nativeThreadRef.nativeId', 'fixture-next')
         WHERE provider_thread_id = 'fixture-provider-native';",
    )
    .unwrap();
    home.write(
        &transcript,
        format!("{TRANSCRIPT}{}", TRANSCRIPT.lines().last().unwrap()).as_bytes(),
    );
    let result = publish();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("incomplete or oversized record"));
    for (case, step_index) in [
        ("adjacent duplicate", 9),
        ("non-adjacent duplicate", 4),
        ("negative index", -1),
    ] {
        // Even records excluded from analytics must have valid indices.
        let invalid_step = json!({
            "step_index": step_index,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "ERROR",
            "created_at": "2026-11-29T02:30:18Z",
            "error": PRIVATE,
        });
        home.write(
            &transcript,
            format!("{TRANSCRIPT}{invalid_step}\n").as_bytes(),
        );
        let result = publish();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success(), "accepted {case}");
        assert!(
            stderr.contains("step indices must be non-negative and unique"),
            "{case}: {stderr}"
        );
        assert_eq!(query(local, sql, "[]")["rows"], expected);
    }
    assert_eq!(baseline(), before);
}

#[test]
fn batch_transcripts_skip_missing_files_and_ambiguous_bindings() {
    let home = fixture::Fixture::new();
    let local = &home.root;
    let (db, native) = sources(local, "fixture east");
    drop(native);

    for conversation in ["fixture-missing", "fixture-ambiguous"] {
        let path = local.join(format!("conversations/{conversation}.db"));
        fs::copy(local.join("conversations/fixture-next.db"), &path).unwrap();
        Connection::open(path)
            .unwrap()
            .execute("UPDATE trajectory_meta SET cascade_id = ?1", [conversation])
            .unwrap();
    }
    db.execute_batch(
        r#"INSERT INTO orchestration_v2_projection_threads VALUES
            ('cascade-thread', NULL, NULL, '{}'),
            ('missing-thread', NULL, NULL, '{}'),
            ('ambiguous-thread', NULL, NULL, '{}'),
            ('competing-thread', NULL, NULL, '{}');
         INSERT INTO orchestration_v2_projection_provider_threads VALUES
            ('cascade-provider', 'cascade-thread', 'antigravity', 'antigravity',
             '{"nativeThreadRef":{"driver":"antigravity","strength":"strong","nativeId":"fixture-cascade+"}}'),
            ('missing-provider', 'missing-thread', 'antigravity', 'antigravity',
             '{"nativeThreadRef":{"driver":"antigravity","strength":"strong","nativeId":"fixture-missing"}}'),
            ('ambiguous-provider', 'ambiguous-thread', 'antigravity', 'antigravity',
             '{"nativeThreadRef":{"driver":"antigravity","strength":"strong","nativeId":"fixture-ambiguous"}}'),
            ('competing-provider', 'competing-thread', 'antigravity', 'antigravity',
             '{"nativeThreadRef":{"driver":"antigravity","strength":"strong","nativeId":"fixture-ambiguous"}}');
         WITH missing_runs(run_id) AS (
            VALUES ('missing-run-1'), ('missing-run-2'), ('missing-run-3'), ('missing-run-4')
         )
         INSERT INTO orchestration_v2_projection_runs
         SELECT run_id, 'missing-thread', 'missing-provider', 'antigravity', 'completed',
                '{"startedAt":"2026-11-01T00:10:00Z","completedAt":"2026-11-01T00:10:20Z"}'
         FROM missing_runs;
         INSERT INTO orchestration_v2_projection_run_attempts
         SELECT run_id || '-attempt-1', thread_id, run_id, provider_thread_id,
                provider_instance_id, 1, 'completed', NULL, '{"nativeThreadId":"fixture-missing"}'
         FROM orchestration_v2_projection_runs
         WHERE provider_thread_id = 'missing-provider';
         INSERT INTO orchestration_v2_projection_runs VALUES
            ('ambiguous-run', 'ambiguous-thread', 'ambiguous-provider', 'antigravity', 'completed', '{}');
         INSERT INTO orchestration_v2_projection_run_attempts VALUES
            ('ambiguous-attempt', 'ambiguous-thread', 'ambiguous-run', 'ambiguous-provider',
             'antigravity', 1, 'completed', NULL, '{"nativeThreadId":"fixture-ambiguous"}');"#,
    )
    .unwrap();

    let account = local.join("userdata/providers/antigravity/fixture-account");
    for conversation in ["fixture-ambiguous", "fixture-next", "fixture-cascade+"] {
        home.write(
            account
                .join(format!(
                    "antigravity-acp/brain/{conversation}/.system_generated/logs/transcript.jsonl"
                ))
                .to_str()
                .unwrap(),
            TRANSCRIPT.as_bytes(),
        );
    }
    let result = materialize_command(local, false)
        .arg("--antigravity-transcript-account")
        .arg(&account)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );

    let origin = semon_sessions::read_analytics_namespace(&local.join("state"))
        .unwrap()
        .unwrap();
    let rows = query(
        local,
        "SELECT session_uid, step_index FROM fact_antigravity_transcript_step ORDER BY session_uid, step_index",
        "[]",
    )["rows"]
        .clone();
    assert_eq!(rows.as_array().unwrap().len(), 6);
    let sessions = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[0].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.contains(format!("{origin}/antigravity/fixture-next").as_str()));
    assert!(sessions.contains(format!("{origin}/antigravity/fixture-cascade%2B").as_str()));
    assert_eq!(
        query(
            local,
            "SELECT count(*) FROM fact_antigravity_run WHERE session_uid LIKE '%/fixture-missing'",
            "[]"
        )["rows"],
        json!([[4]])
    );
    assert_eq!(
        query(
            local,
            "SELECT run_id FROM fact_antigravity_run WHERE session_uid = ?",
            &json!([format!("{origin}/antigravity/fixture-ambiguous")]).to_string(),
        )["rows"],
        json!([["ambiguous-run"]])
    );

    let result = materialize_command(local, false)
        .arg("--antigravity-transcript-account")
        .arg(&account)
        .args(["--antigravity-transcript-conversation", "fixture-ambiguous"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains(
        "transcript requires one strong binding to the authorized Antigravity provider instance"
    ));
}

#[test]
fn transcript_conversation_requires_account() {
    let output = Command::new(env!("CARGO_BIN_EXE_semon"))
        .args([
            "analytics",
            "materialize",
            "--antigravity-transcript-conversation",
            "fixture-next",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("requires --antigravity-transcript-account DIR")
    );
}

#[test]
fn transcript_account_requires_conversations() {
    let output = Command::new(env!("CARGO_BIN_EXE_semon"))
        .args([
            "analytics",
            "materialize",
            "--antigravity-transcript-account",
            "/missing/account",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("requires --antigravity-conversations DIR")
    );
}

#[test]
fn transcript_account_directory_must_exist() {
    let home = fixture::Fixture::new();
    let local = &home.root;
    let (_db, _native) = sources(local, "fixture east");
    let account = local.join("missing-account");
    let output = materialize_command(local, false)
        .arg("--antigravity-transcript-account")
        .arg(account)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("could not open Antigravity transcript account")
    );
}

#[test]
fn antigravity_wal_sources_reach_peirce_through_materialize_and_sql() {
    let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    let east = tempfile::tempdir().unwrap();
    let west = tempfile::tempdir().unwrap();
    let mut session_cascades = Vec::new();
    let mut timing_population = (0, 0);
    for (fixture_origin, local) in [("fixture east", east.path()), ("fixture/west", west.path())] {
        let (db, native) = sources(local, fixture_origin);
        let origin = materialize(local, false);
        let before = query(local, SCORECARD, &bounds());
        assert_eq!(
            before["asi_schema_version"],
            semon_asi::schema::ASI_SCHEMA_VERSION
        );
        let scorecard = keyed(&before, "native_session_id");
        session_cascades.extend(
            scorecard
                .values()
                .map(|row| row["session_uid"].as_str().unwrap().to_owned()),
        );
        let cascade = &scorecard["fixture-cascade+"];
        assert_eq!(
            cascade["session_uid"],
            format!("{origin}/antigravity/fixture-cascade%2B")
        );
        assert_eq!(cascade["trajectory_id"], "fixture-trajectory");
        assert_eq!(cascade["observed_input_tokens"], 12);
        assert!(cascade["observed_estimated_usd"].is_null());
        let runs = query(
            local,
            "SELECT * FROM fact_antigravity_run ORDER BY run_id",
            "[]",
        );
        let turns = query(local, "SELECT * FROM fact_turn ORDER BY turn_uid", "[]");
        let sessions = query(
            local,
            "SELECT * FROM dim_session WHERE harness_key = 'antigravity'",
            "[]",
        );
        let current = sessions["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| !row[index(&sessions, "thread_id")].is_null())
            .unwrap();
        let current_expected = &manifest["expected"]["current_thread"][fixture_origin];
        assert_eq!(
            current[index(&sessions, "session_uid")],
            fixture_uid(current_expected[0].as_str().unwrap(), &origin)
        );
        assert!(current[index(&sessions, "started_at")].is_null());
        assert_eq!(
            current[index(&sessions, "thread_selected_model")],
            current_expected[3]
        );
        assert!(!current[index(&sessions, "thread_created_at")].is_null());
        assert!(!current[index(&sessions, "thread_updated_at")].is_null());

        let expected_runs = manifest["expected"]["runs"][fixture_origin]
            .as_object()
            .unwrap();
        let run_rows = keyed(&runs, "run_id");
        assert_eq!(run_rows.len(), expected_runs.len());
        for (id, expected) in expected_runs {
            let actual = &run_rows[id.as_str()];
            assert_eq!(
                actual["session_uid"],
                fixture_uid(expected[0].as_str().unwrap(), &origin)
            );
            assert_eq!(actual["duration_ms"], expected[1]);
            assert_eq!(actual["selected_model"], expected[2]);
            assert_eq!(actual["thread_id"], "fixture-thread");
            assert_eq!(actual["provider_instance_id"], "antigravity");
            timing_population.0 += usize::from(!actual["duration_ms"].is_null());
        }
        let turn_rows = keyed(&turns, "turn_uid");
        let expected_turns = manifest["expected"]["turns"].as_object().unwrap();
        let fixture_prefix = if fixture_origin == "fixture east" {
            "fixture%20east/"
        } else {
            "fixture%2Fwest/"
        };
        assert_eq!(
            turn_rows.len(),
            expected_turns
                .keys()
                .filter(|id| id.starts_with(fixture_prefix))
                .count()
        );
        for (id, expected) in expected_turns
            .iter()
            .filter(|(id, _)| id.starts_with(fixture_prefix))
        {
            let uid = fixture_uid(id, &origin);
            let actual = &turn_rows[uid.as_str()];
            assert_eq!(actual["duration_ms"], expected[0]);
            assert_eq!(actual["selected_model"], expected[1]);
            assert_eq!(actual["usage_status"], expected[3]);
            assert!(actual["executed_model"].is_null());
            assert!(actual.get("usd_est").is_none());
            timing_population.1 += usize::from(!actual["duration_ms"].is_null());
        }

        if fixture_origin == "fixture east" {
            let zero = &turn_rows
                [format!("{origin}/antigravity/fixture-cascade%2B/t/fixture-turn-2").as_str()];
            assert_eq!(zero["input_tokens"], 0);
            assert_eq!(zero["output_tokens"], 0);
            assert_eq!(zero["has_subagents"], true);
            assert!(zero["cache_creation_tokens"].is_null());
            assert!(run_rows["fixture-run-7"]["turn_uid"].is_null());
            assert_eq!(cascade["timed_runs"], 1);
            assert_eq!(cascade["timed_turns"], 2);
            assert_eq!(cascade["selected_model_switches"], 1);
            assert_eq!(cascade["input_observed_turns"], 2);
            assert_eq!(cascade["creation_observed_turns"], 1);
            let next = &scorecard["fixture-next"];
            assert_eq!(next["completed_runs"], 4);
            assert_eq!(next["completed_turns"], 3);
            assert_eq!(next["timed_turns"], 0);
            assert_eq!(next["comparable_selection_pairs"], 1);
            assert!(next["observed_input_tokens"].is_null());
            let bounded = query(
                local,
                SCORECARD,
                r#"["2026-11-01T00:01:15Z","2026-11-01T00:02:15Z",null,null,null,null]"#,
            );
            let bounded = keyed(&bounded, "native_session_id");
            assert_eq!(bounded["fixture-cascade+"]["completed_runs"], 1);
            assert_eq!(bounded["fixture-cascade+"]["completed_turns"], 1);

            // Replay order and duplication do not change published observations.
            // The reviewed later-writer fixture explicitly qualifies its model path.
            db.execute_batch("DELETE FROM orchestration_v2_projection_provider_turns")
                .unwrap();
            insert_projections(&db, fixture_origin, true, Some("provider_turns"));
            assert_eq!(materialize(local, true), origin);
            let turn_result = query(local, "SELECT * FROM fact_turn ORDER BY turn_uid", "[]");
            let actual_turns = keyed(&turn_result, "turn_uid");
            for (id, expected) in expected_turns
                .iter()
                .filter(|(id, _)| id.starts_with(fixture_prefix))
            {
                let uid = fixture_uid(id, &origin);
                assert_eq!(actual_turns[uid.as_str()]["executed_model"], expected[2]);
                for key in ["duration_ms", "selected_model", "usage_status"] {
                    assert_eq!(
                        actual_turns[uid.as_str()][key],
                        turn_rows[uid.as_str()][key]
                    );
                }
            }
            let qualified = &actual_turns
                [format!("{origin}/antigravity/fixture-next/t/fixture-turn-3").as_str()];
            assert_eq!(qualified["usage_scope"], "main_agent");
            assert_eq!(qualified["has_subagents"], false);
            assert!(qualified["input_tokens"].is_null());
            assert!(qualified.get("usd_est").is_none());

            // A refused native identity supplies no replacement generation.
            native[0]
                .execute("UPDATE trajectory_meta SET cascade_id = 'wrong'", [])
                .unwrap();
            let output = materialize_command(local, false).output().unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("matching cascade"));
            assert_eq!(
                query(local, "SELECT * FROM fact_turn ORDER BY turn_uid", "[]")["rows"],
                turn_result["rows"]
            );
        }
        assert_eq!(
            query(local, "SELECT count(*) FROM fact_step", "[]")["rows"],
            json!([[0]])
        );
    }
    assert_eq!(session_cascades.len(), 3);
    assert_ne!(session_cascades[0], session_cascades[2]);
    assert_eq!(
        timing_population,
        (
            manifest["expected"]["timing_populations"]["runs"]
                .as_u64()
                .unwrap() as usize,
            manifest["expected"]["timing_populations"]["turns"]
                .as_u64()
                .unwrap() as usize,
        )
    );
}

#[test]
fn antigravity_prices_turns_using_the_executed_model_or_run_selection() {
    let home = tempfile::tempdir().unwrap();
    let local = home.path();
    let (db, _native) = sources(local, "fixture east");
    db.execute_batch(
        "UPDATE orchestration_v2_projection_runs
         SET payload_json = json_set(payload_json, '$.modelSelection.model', 'google/gemini-4-neon')
         WHERE run_id IN ('fixture-run-1', 'fixture-run-3');
         UPDATE orchestration_v2_projection_provider_turns
         SET started_at = '2026-11-29T00:03:05Z', completed_at = '2026-11-29T00:03:15Z',
             payload_json = json_set(payload_json, '$.turnTokenUsage',
                 json('{\"usageScope\":\"main_agent\",\"usageStatus\":\"complete\",\"inputTokens\":12,\"outputTokens\":4,\"cachedInputTokens\":3,\"reasoningTokens\":2}'))
         WHERE provider_turn_id IN ('fixture-turn/1', 'fixture-turn-3');
         UPDATE orchestration_v2_projection_provider_turns
         SET payload_json = json_set(payload_json, '$.model', 'google/gemini-4-hydrogen')
         WHERE provider_turn_id = 'fixture-turn-3';",
    )
    .unwrap();

    materialize(local, true);
    let turns = query(local, "SELECT * FROM v_turn_cost", "[]");
    let turns = keyed(&turns, "provider_turn_id");
    let selected = &turns["fixture-turn/1"];
    assert_eq!(selected["selected_model"], "google/gemini-4-neon");
    assert!(selected["executed_model"].is_null());
    let latest = &turns["fixture-turn-3"];
    assert_eq!(latest["selected_model"], "google/gemini-4-neon");
    assert_eq!(latest["executed_model"], "google/gemini-4-hydrogen");
    for (turn, expected) in [(selected, 87.45), (latest, 43.725)] {
        assert_eq!(turn["duration_ms"], 10_000);
        assert_eq!(turn["usage_status"], "complete");
        assert_eq!(turn["input_tokens"], 12);
        assert!((turn["usd_est"].as_f64().unwrap() - expected / 1_000_000.0).abs() < 1e-15);
    }
    let rates = query(
        local,
        "SELECT model, count(*), count(DISTINCT price_version) FROM dim_price
         WHERE provider = 'google' AND service_tier = 'standard'
           AND model IN ('gemini-4-hydrogen', 'gemini-4-neon')
           AND valid_from <= TIMESTAMPTZ '2026-11-29 00:03:15+00'
           AND (valid_to IS NULL OR valid_to > TIMESTAMPTZ '2026-11-29 00:03:15+00')
         GROUP BY model ORDER BY model",
        "[]",
    );
    assert_eq!(
        rates["rows"],
        json!([["gemini-4-hydrogen", 3, 1], ["gemini-4-neon", 3, 1]])
    );
}

#[test]
fn antigravity_scorecard_scopes_attempt_turns_and_placed_runs_to_the_neon_cohort() {
    let home = tempfile::tempdir().unwrap();
    let local = home.path();
    let (db, _native) = sources(local, "fixture east");
    db.execute_batch(
        r#"
        INSERT INTO orchestration_v2_projection_provider_threads VALUES
            ('fixture-unbound', NULL, 'antigravity', 'antigravity',
             '{"nativeThreadRef":{"driver":"antigravity","strength":"strong","nativeId":"fixture-next"}}'),
            ('fixture-other-thread-provider', 'fixture-other-thread', 'antigravity', 'antigravity', '{}'),
            ('fixture-other-instance-provider', 'fixture-thread', 'antigravity', 'fixture-other-instance', '{}');
        INSERT INTO orchestration_v2_projection_threads VALUES
            ('fixture-other-thread', '2026-11-01T00:00:00Z', '2026-11-01T00:12:00Z', '{}');
        INSERT INTO orchestration_v2_projection_runs VALUES
            ('fixture-unplaced', 'fixture-thread', 'fixture-provider-native', 'antigravity', 'completed',
             '{"startedAt":"2026-10-31T00:00:00Z","modelSelection":{"instanceId":"antigravity","model":"fixture-neon"}}'),
            ('fixture-other-thread-run', 'fixture-other-thread', 'fixture-other-thread-provider', 'antigravity', 'completed',
             '{"startedAt":"2026-11-01T00:06:00Z","completedAt":"2026-11-01T00:06:01Z","modelSelection":{"instanceId":"antigravity","model":"fixture-neon"}}'),
            ('fixture-other-instance-run', 'fixture-thread', 'fixture-other-instance-provider', 'fixture-other-instance', 'completed',
             '{"startedAt":"2026-11-01T00:06:00Z","completedAt":"2026-11-01T00:06:01Z","modelSelection":{"instanceId":"fixture-other-instance","model":"fixture-neon"}}');
        INSERT INTO orchestration_v2_projection_run_attempts VALUES
            ('fixture-unplaced-attempt', 'fixture-thread', 'fixture-unplaced', 'fixture-provider-native', 'antigravity',
             1, 'completed', NULL, '{"nativeThreadId":"fixture-cascade+"}'),
            ('fixture-other-thread-attempt', 'fixture-other-thread', 'fixture-other-thread-run', 'fixture-other-thread-provider', 'antigravity',
             1, 'completed', NULL, '{"nativeThreadId":"fixture-next"}'),
            ('fixture-other-instance-attempt', 'fixture-thread', 'fixture-other-instance-run', 'fixture-other-instance-provider', 'fixture-other-instance',
             1, 'completed', NULL, '{"nativeThreadId":"fixture-next"}'),
            ('fixture-attempt-3-second', 'fixture-thread', 'fixture-run-3', 'fixture-provider-native', 'antigravity',
             2, 'completed', 'fixture-turn-3-second', '{"nativeThreadId":"fixture-next"}'),
            ('fixture-attempt-3-bad', 'fixture-thread', 'fixture-run-3', 'fixture-provider-native', 'antigravity',
             3, 'completed', 'fixture-wrong-forward-pointer', '{"nativeThreadId":"fixture-next"}');
        INSERT INTO orchestration_v2_projection_provider_turns VALUES
            ('fixture-turn-3-second', 'fixture-thread', 'fixture-provider-native', 'fixture-attempt-3-second',
             'completed', '2026-11-01T00:03:16Z', '2026-11-01T00:03:22Z',
             '{"model":"fixture-second-executed","turnTokenUsage":{"usageScope":"main_agent","usageStatus":"complete","inputTokens":32,"outputTokens":0}}'),
            ('fixture-turn-3-bad', 'fixture-thread', 'fixture-provider-native', 'fixture-attempt-3-bad',
             'completed', '2026-11-01T00:03:23Z', '2026-11-01T00:03:24Z', '{}'),
            ('fixture-other-thread-turn', 'fixture-other-thread', 'fixture-other-thread-provider', 'fixture-other-thread-attempt',
             'completed', '2026-11-01T00:06:00Z', '2026-11-01T00:06:01Z', '{}'),
            ('fixture-other-instance-turn', 'fixture-thread', 'fixture-other-instance-provider', 'fixture-other-instance-attempt',
             'completed', '2026-11-01T00:06:00Z', '2026-11-01T00:06:01Z', '{}');
        "#,
    )
    .unwrap();
    let store = local.join("state/analytics-store");
    let publish = || {
        let output = materialize_command(local, true)
            .args(["--t3-provider-instance", "fixture-other-instance"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
        let generations: BTreeMap<_, _> = semon_asi::provenance::read(&store, &manifest)
            .unwrap()
            .into_iter()
            .map(|(uid, (_, record))| {
                (
                    uid,
                    (
                        record.source_witness.generation,
                        record.derivation.activity_generation,
                    ),
                )
            })
            .collect();
        (manifest.generation, generations)
    };
    let (generation, witnesses) = publish();
    let origin = semon_sessions::read_analytics_namespace(&local.join("state"))
        .unwrap()
        .unwrap();

    let runs = query(local, "SELECT * FROM fact_antigravity_run", "[]");
    let runs = keyed(&runs, "run_id");
    assert!(runs["fixture-run-3"]["turn_uid"].is_null());
    assert!(runs["fixture-run-3"]["executed_model"].is_null());
    assert!(runs.contains_key("fixture-other-thread-run"));
    assert!(runs.contains_key("fixture-other-instance-run"));
    let turns = query(local, "SELECT * FROM fact_turn", "[]");
    let turns = keyed(&turns, "provider_turn_id");
    for (id, model) in [
        ("fixture-turn-3", "fixture-executed"),
        ("fixture-turn-3-second", "fixture-second-executed"),
    ] {
        assert_eq!(turns[id]["run_id"], "fixture-run-3");
        assert_eq!(turns[id]["selected_model"], "fixture-neon");
        assert_eq!(turns[id]["executed_model"], model);
    }
    assert!(!turns.contains_key("fixture-turn-3-bad"));

    let params = |from: &str, until: &str, origin: &str| {
        json!([
            from,
            until,
            origin,
            "fixture-thread",
            "antigravity",
            "fixture-neon"
        ])
        .to_string()
    };
    let from = "2026-11-01T00:00:00Z";
    let until = "2026-11-02T00:00:00Z";
    let result = query(local, SCORECARD, &params(from, until, &origin));
    let result = keyed(&result, "native_session_id");
    let original = &result["fixture-cascade+"];
    assert!(original["thread_id"].is_null());
    assert_eq!(original["completed_runs"], 1);
    assert_eq!(original["unplaced_runs"], 1);
    assert_eq!(
        original["first_run_start"],
        runs["fixture-run-1"]["started_at"]
    );
    assert_eq!(original["completed_turns"], 1);
    assert_eq!(original["observed_input_tokens"], 12);
    let next = &result["fixture-next"];
    assert_eq!(next["completed_runs"], 3);
    assert_eq!(next["timed_runs"], 1);
    assert_eq!(next["completed_turns"], 3);
    assert_eq!(next["timed_turns"], 1);
    assert_eq!(next["comparable_selection_pairs"], 2);
    assert_eq!(next["selected_model_switches"], 1);
    assert_eq!(next["executed_model_turns"], 2);
    assert_eq!(next["input_observed_turns"], 1);
    assert_eq!(next["observed_input_tokens"], 32);
    assert_eq!(next["observed_output_tokens"], 0);

    let empty = query(
        local,
        SCORECARD,
        &params(until, "2026-11-03T00:00:00Z", &origin),
    );
    let empty = keyed(&empty, "native_session_id");
    assert_eq!(empty.len(), 1);
    assert_eq!(empty["fixture-cascade+"]["completed_runs"], 0);
    assert_eq!(empty["fixture-cascade+"]["unplaced_runs"], 1);
    assert!(empty["fixture-cascade+"]["first_run_start"].is_null());
    assert_eq!(
        query(
            local,
            SCORECARD,
            &params(from, until, "fixture-wrong-origin")
        )["rows"],
        json!([])
    );

    db.execute_batch(
        "CREATE TEMP TABLE reversed_attempts AS
             SELECT * FROM orchestration_v2_projection_run_attempts
             WHERE run_id = 'fixture-run-3' AND status = 'completed'
             ORDER BY rowid DESC;
         DELETE FROM orchestration_v2_projection_run_attempts
             WHERE run_id = 'fixture-run-3' AND status = 'completed';
         INSERT INTO orchestration_v2_projection_run_attempts
             SELECT * FROM reversed_attempts ORDER BY rowid;
         DROP TABLE reversed_attempts;",
    )
    .unwrap();
    let (replay_generation, replay_witnesses) = publish();
    assert!(replay_generation > generation);
    assert_eq!(replay_witnesses, witnesses);
    assert_eq!(
        keyed(
            &query(local, SCORECARD, &params(from, until, &origin)),
            "native_session_id"
        ),
        result
    );
}

fn fixture_uid(uid: &str, origin: &str) -> String {
    format!("{origin}/{}", uid.split_once('/').unwrap().1)
}

fn sources(root: &Path, origin: &str) -> (Connection, Vec<Connection>) {
    let conversations = root.join("conversations");
    fs::create_dir(&conversations).unwrap();
    let mut native = Vec::new();
    for (id, sql) in [("fixture-cascade+", CASCADE), ("fixture-next", NEXT)] {
        if id == "fixture-next" && origin != "fixture east" {
            continue;
        }
        let db = wal_db(&conversations.join(format!("{id}.db")));
        db.execute_batch(sql).unwrap();
        db.execute_batch("CREATE TABLE private_source_body (value TEXT)")
            .unwrap();
        db.execute("INSERT INTO private_source_body VALUES (?1)", [PRIVATE])
            .unwrap();
        native.push(db);
    }
    let db = wal_db(&root.join("t3.sqlite3"));
    db.execute_batch(
        "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT, created_at TEXT, updated_at TEXT, payload_json TEXT);
         CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id TEXT, thread_id TEXT, driver TEXT, provider_instance_id TEXT, payload_json TEXT);
         CREATE TABLE orchestration_v2_projection_runs (run_id TEXT, thread_id TEXT, provider_thread_id TEXT, provider_instance_id TEXT, status TEXT, payload_json TEXT);
         CREATE TABLE orchestration_v2_projection_run_attempts (attempt_id TEXT, thread_id TEXT, run_id TEXT, provider_thread_id TEXT, provider_instance_id TEXT, attempt_ordinal INTEGER, status TEXT, provider_turn_id TEXT, payload_json TEXT);
         CREATE TABLE orchestration_v2_projection_provider_turns (provider_turn_id TEXT, thread_id TEXT, provider_thread_id TEXT, run_attempt_id TEXT, status TEXT, started_at TEXT, completed_at TEXT, payload_json TEXT);
         CREATE INDEX thread_key ON orchestration_v2_projection_threads(thread_id);
         CREATE INDEX provider_key ON orchestration_v2_projection_provider_threads(provider_thread_id);
         CREATE INDEX provider_instance ON orchestration_v2_projection_provider_threads(provider_instance_id);
         CREATE INDEX run_key ON orchestration_v2_projection_runs(run_id);
         CREATE INDEX run_provider ON orchestration_v2_projection_runs(provider_thread_id);
         CREATE INDEX attempt_key ON orchestration_v2_projection_run_attempts(attempt_id);
         CREATE INDEX attempt_run ON orchestration_v2_projection_run_attempts(run_id);
         CREATE INDEX turn_key ON orchestration_v2_projection_provider_turns(provider_turn_id);
         CREATE INDEX turn_attempt ON orchestration_v2_projection_provider_turns(run_attempt_id);",
    )
    .unwrap();
    insert_projections(&db, origin, false, None);
    (db, native)
}

fn wal_db(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0")
        .unwrap();
    db
}

fn insert_projections(db: &Connection, origin: &str, reverse: bool, only: Option<&str>) {
    let mut rows = PROJECTIONS.lines().collect::<Vec<_>>();
    if reverse {
        rows.reverse();
    }
    for line in rows {
        let row: Value = serde_json::from_str(line).unwrap();
        if row["origin"] != origin {
            continue;
        }
        let get = |key: &str| row[key].as_str();
        let full_table = get("table").unwrap();
        let table = full_table
            .strip_prefix("orchestration_v2_projection_")
            .unwrap();
        if only.is_some_and(|only| only != table) {
            continue;
        }
        let mut payload = row["payload_json"].clone();
        payload["private_body"] = json!(PRIVATE);
        let payload = payload.to_string();
        let thread = get("thread_id");
        let provider = get("provider_thread_id");
        let instance = get("provider_instance_id");
        let status = get("status");
        match table {
            "threads" => db.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES (?,?,?,?)",
                params![thread, get("created_at"), get("updated_at"), payload],
            ),
            "provider_threads" => db.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?,?,?,?,?)",
                params![provider, thread, get("driver"), instance, payload],
            ),
            "runs" => db.execute(
                "INSERT INTO orchestration_v2_projection_runs VALUES (?,?,?,?,?,?)",
                params![get("run_id"), thread, provider, instance, status, payload],
            ),
            "run_attempts" => db.execute(
                "INSERT INTO orchestration_v2_projection_run_attempts VALUES (?,?,?,?,?,?,?,?,?)",
                params![
                    get("attempt_id"),
                    thread,
                    get("run_id"),
                    provider,
                    instance,
                    row["attempt_ordinal"].as_i64(),
                    status,
                    get("provider_turn_id"),
                    payload,
                ],
            ),
            "provider_turns" => db.execute(
                "INSERT INTO orchestration_v2_projection_provider_turns VALUES (?,?,?,?,?,?,?,?)",
                params![
                    get("provider_turn_id"),
                    thread,
                    provider,
                    get("run_attempt_id"),
                    status,
                    get("started_at"),
                    get("completed_at"),
                    payload,
                ],
            ),
            _ => panic!("unexpected synthetic source table"),
        }
        .unwrap();
    }
}

fn materialize_command(root: &Path, qualified: bool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_semon"));
    command
        .args(["analytics", "materialize", "--antigravity-conversations"])
        .arg(root.join("conversations"))
        .arg("--t3-db")
        .arg(root.join("t3.sqlite3"))
        .args(["--t3-provider-instance", "antigravity", "--cache"])
        .arg(root.join("state/index.json"));
    if qualified {
        command.args([
            "--t3-executed-model-writer",
            semon_sessions::EXECUTED_MODEL_WRITER,
        ]);
    }
    command
}

fn materialize(root: &Path, qualified: bool) -> String {
    let output = materialize_command(root, qualified).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    semon_sessions::read_analytics_namespace(&root.join("state"))
        .unwrap()
        .unwrap()
}

fn bounds() -> String {
    r#"["2026-11-01T00:00:00Z","2026-11-02T00:00:00Z",null,null,null,null]"#.to_owned()
}

fn query(root: &Path, sql: &str, parameters: &str) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_semon"))
        .args([
            "query",
            "sql",
            "--query",
            sql,
            "--params",
            parameters,
            "--timeout-ms",
            "10000",
            "--cache",
        ])
        .arg(root.join("state/index.json"))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stdout.contains(PRIVATE));
    serde_json::from_str(&stdout).unwrap()
}

fn index(query: &Value, key: &str) -> usize {
    query["columns"]
        .as_array()
        .unwrap()
        .iter()
        .position(|column| column["name"] == key)
        .unwrap()
}

fn keyed<'a>(query: &'a Value, key: &str) -> BTreeMap<&'a str, BTreeMap<&'a str, Value>> {
    let columns = query["columns"].as_array().unwrap();
    let index = index(query, key);
    query["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let values = row.as_array().unwrap();
            (
                values[index].as_str().unwrap(),
                columns
                    .iter()
                    .zip(values)
                    .map(|(column, value)| (column["name"].as_str().unwrap(), value.clone()))
                    .collect(),
            )
        })
        .collect()
}
