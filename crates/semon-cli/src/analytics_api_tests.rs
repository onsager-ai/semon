use semon_asi::read_pricing::Connection;

use super::*;

const NOW_MS: i64 = 1_796_299_200_000;

const FIXTURE: &str = "
    CREATE TABLE dim_machine AS SELECT 'origin' AS machine_key, 'fallback' AS display_name;
    CREATE TABLE dim_session AS SELECT 'origin' AS machine_key, *
        FROM (VALUES ('c', 'native', 'codex', 'org/repo'),
                     ('k', 'kiro', 'claude', 'org/kiro'),
                     ('s', 'shared', 'claude', 'org/shared'),
                     ('a', 'managed', 'antigravity', 'org/managed'))
        s(session_uid, native_session_id, harness_key, repo_key);
    CREATE TABLE fact_step AS
        SELECT id AS step_uid, session_uid, CAST(ts AS TIMESTAMP) AS ts, left(ts, 10) AS dt,
               CASE WHEN id = 'shared' THEN 'shared' ELSE 'exclusive' END AS usage_owner,
               session_uid = 'k' AS cache_unknown,
               CASE WHEN session_uid = 'c' THEN 'codex-model' ELSE 'claude-model' END AS model_key,
               CASE WHEN session_uid = 'c' THEN 'org/repo' ELSE 'org/kiro' END AS repo_key,
               CAST(tokens AS BIGINT) AS input_tokens, 0 AS output_tokens, 0 AS cache_read_tokens,
               0 AS cache_write_5m_tokens, 0 AS cache_write_1h_tokens,
               CAST(exact AS DOUBLE) AS exact_usd, CAST(proxy AS DOUBLE) AS proxy_usd
        FROM (VALUES
            ('old',       'c', '2026-11-03 11:59:59.999',    1,   0.5, NULL),
            ('30d',       'c', '2026-11-03 12:00:00.000',    2,   1.0, NULL),
            ('before-7d', 'c', '2026-11-26 11:59:59.999',    4,   2.0, NULL),
            ('7d',        'c', '2026-11-26 12:00:00.000',    8,   4.0, NULL),
            ('before-24h','c', '2026-12-02 11:59:59.999',   16,   8.0, NULL),
            ('24h',       'c', '2026-12-02 12:00:00.000',   32,  16.0, NULL),
            ('after-24h', 'c', '2026-12-02 12:00:00.001',   64,  32.0, NULL),
            ('midnight',  'c', '2026-12-03 00:00:00.000',  128,  64.0, NULL),
            ('proxy',     'c', '2026-12-03 10:00:00.000',  256,  NULL, 128.0),
            ('unpriced',  'k', '2026-12-03 11:00:00.000',  512,  NULL, NULL),
            ('shared',    's', '2026-12-03 11:30:00.000', 1024, 512.0, NULL),
            ('future',    'c', '2026-12-03 12:00:00.001', 2048,1024.0, NULL)
        ) f(id, session_uid, ts, tokens, exact, proxy);
    CREATE VIEW v_step_cost AS SELECT * FROM fact_step;
    CREATE TABLE fact_turn AS
        SELECT id AS turn_uid, 'a' AS session_uid, 'agy' AS thread_id, run_id,
               CAST(ts AS TIMESTAMP) AS started_at, left(ts, 10) AS dt,
               NULL::VARCHAR AS executed_model, 'gemini' AS selected_model,
               input_tokens, 2 AS cached_input_tokens, NULL::BIGINT AS cache_creation_tokens,
               2 AS output_tokens, CAST(usd AS DOUBLE) AS usd_est
        FROM (VALUES ('boundary', 'r1', '2026-12-03 06:45:00.000', 6, NULL),
                     ('managed',  'r2', '2026-12-03 11:45:00.000', 12, 2.0),
                     ('unmanaged',NULL, '2026-12-03 11:59:00.000', 12, 4.0),
                     ('future',   'r3', '2026-12-03 12:01:00.000', 12, 8.0))
        t(id, run_id, ts, input_tokens, usd);
    CREATE VIEW v_turn_cost AS SELECT * FROM fact_turn WHERE run_id IS NOT NULL;
    CREATE TABLE dim_t3_thread AS
        SELECT 'host' AS machine_key, 'codex' AS thread_id, NULL::VARCHAR AS root_thread_id,
               TIMESTAMP '2026-12-03 10:00:00' AS updated_at,
               '/work/repo' AS workspace_root, 'org/repo' AS repo_key;
    CREATE TABLE fact_t3_run AS
        SELECT 'host' AS machine_key, 'codex' AS thread_id, *,
               TIMESTAMP '2026-12-03 10:00:00' AS requested_at
        FROM (VALUES ('c-run', 'codex', 'native'), ('s-run', 'claude', NULL))
        r(run_id, provider, native_session_id);
    CREATE TABLE dim_t3_source AS
        SELECT 'host' AS machine_key,
               TIMESTAMP '2026-12-02 00:00:00' AS coverage_start_at,
               TIMESTAMP '2026-12-03 10:00:00' AS latest_interaction_at,
               TIMESTAMP '2026-12-03 10:00:00' AS latest_run_at,
               TIMESTAMP '2026-12-03 11:00:00' AS materialized_at;
";

fn run_report(db: &Connection, spend: bool) -> Value {
    let request = report_request(
        NOW_MS,
        spend,
        &json!({"origin":"HOST"}),
        &json!({"projects":{"host:/work/repo":"project"}, "repos":{"managed":"repo"}}),
        None,
    );
    assert!(request.query.len() <= query::MAX_SQL_BYTES);
    let mut statement = db.prepare(&request.query).unwrap();
    for (index, param) in request.params.iter().enumerate() {
        match param {
            Value::String(value) => statement.raw_bind_parameter(index + 1, value.as_str()),
            Value::Number(value) => {
                statement.raw_bind_parameter(index + 1, value.as_i64().unwrap())
            }
            Value::Null => statement.raw_bind_parameter(index + 1, None::<&str>),
            _ => panic!("unexpected report parameter"),
        }
        .unwrap();
    }
    statement.raw_execute().unwrap();
    let mut cursor = statement.raw_query();
    let mut rows = Vec::new();
    while let Some(row) = cursor.next().unwrap() {
        rows.push(vec![
            json!(row.get::<_, String>(0).unwrap()),
            json!(row.get::<_, String>(1).unwrap()),
        ]);
    }
    render_report(
        QueryResult {
            asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
            snapshot: "1".into(),
            columns: Vec::new(),
            row_count: rows.len(),
            rows,
            truncated: false,
            elapsed_ms: 0,
            data_notice: String::new(),
        },
        spend,
        None,
    )
    .unwrap()
}

#[test]
fn report_rollups_keep_period_edges_lane_prices_and_completeness() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();

    let spend = run_report(&db, true);
    let totals = &spend["totals"];
    for (period, exact, metered, list, tokens, unpriced, priced_steps, unpriced_steps) in [
        ("today", 64.0, 192.0, 2.0, 918, 520, 2, 1),
        ("24h", 112.0, 240.0, 2.0, 1_014, 520, 4, 1),
        ("7d", 124.0, 252.0, 2.0, 1_038, 520, 6, 1),
        ("30d", 127.0, 255.0, 2.0, 1_044, 520, 8, 1),
        ("same_time_yesterday", 24.0, 24.0, 0.0, 48, 0, 2, 0),
    ] {
        assert_eq!(
            totals[period],
            json!({
                "exact_usd": exact, "metered_exact_usd": exact, "metered_exact_plus_proxy_usd": metered,
                "antigravity_list_usd": list, "exact_plus_proxy_usd": metered + list,
                "total_tokens": tokens, "unpriced_tokens": unpriced,
                "priced_steps": priced_steps, "unpriced_steps": unpriced_steps,
            }),
            "{period}"
        );
    }
    assert_eq!(spend["pricing_coverage"]["prev_7d"]["total_tokens"], 124);
    assert_eq!(spend["buckets"]["daily_90d"][0]["total_tokens"], 3);
    assert_eq!(spend["buckets"]["hourly_48h"].as_array().unwrap().len(), 6);
    assert_eq!(spend["by_lane"][0]["lane"], "project");
    assert_eq!(spend["by_lane"][0]["metered_exact_plus_proxy_usd"], 192.0);
    assert_eq!(spend["by_lane"][1]["lane"], "repo");
    assert_eq!(spend["by_lane"][1]["antigravity_list_usd"], 2.0);
    assert_eq!(spend["by_lane"][2]["lane"], "unattributed");
    assert_eq!(spend["by_lane"][2]["unpriced_tokens"], 512);
    assert_eq!(spend["by_harness_model"][0]["model"], "gemini");
    assert_eq!(spend["by_harness_model"][0]["total_tokens"], 22);
    assert_eq!(
        spend["freshness"]["latest_step_utc"],
        "2026-12-03T11:00:00.000Z"
    );
    assert_eq!(
        spend["freshness"]["latest_turn_utc"],
        "2026-12-03T11:45:00.000Z"
    );
    assert_eq!(
        spend["freshness"]["latest_activity_utc"],
        spend["freshness"]["latest_turn_utc"]
    );
    assert_eq!(spend["antigravity_quota"]["burn_proxy_5h_turns"], 1);
    assert_eq!(spend["antigravity_quota"]["burn_proxy_5h_tokens"], 14);
    assert_eq!(spend["antigravity_quota"]["burn_proxy_7d_tokens"], 22);

    let complete = run_report(&db, false);
    assert_eq!(spend["completeness"], complete);
    for (source, timestamp, lag) in [
        ("codex", "2026-12-03T12:00:00.001Z", 0.0),
        ("antigravity", "2026-12-03T12:01:00.000Z", 0.0),
        ("claude", "2026-12-03T11:30:00.000Z", 30.0),
        ("kiro", "2026-12-03T11:00:00.000Z", 60.0),
        ("t3", "2026-12-03T11:00:00.000Z", 60.0),
    ] {
        assert_eq!(
            complete["sources"][source],
            json!({"last_ingest_utc": timestamp, "lag_minutes": lag})
        );
    }
    let activity = complete["by_host_provider"].as_array().unwrap();
    let provider = |name: &str| activity.iter().find(|row| row["provider"] == name).unwrap();
    assert_eq!(provider("codex")["host"], "host");
    assert_eq!(provider("codex")["semon_sessions_24h"], 1);
    assert_eq!(provider("codex")["semon_sessions_7d"], 1);
    assert_eq!(provider("codex")["semon_steps_24h"], 4);
    assert_eq!(provider("codex")["semon_steps_7d"], 6);
    assert_eq!(
        provider("codex")["semon_last_seen_utc"],
        "2026-12-03T10:00:00.000Z"
    );
    assert_eq!(provider("antigravity")["semon_turns_24h"], 2);
    assert_eq!(provider("claude")["semon_last_seen_utc"], Value::Null);
    assert_eq!(provider("claude")["silent_over_24h_with_t3_runs"], true);
    assert_eq!(
        complete["pricing_24h"],
        json!({
            "total_tokens": 1_014, "priced_tokens": 494, "unpriced_tokens": 520,
            "unpriced_pct": 100.0 * 520.0 / 1_014.0, "priced_steps": 4, "unpriced_steps": 1
        })
    );
}

#[test]
fn admission_cache_rechecks_the_manifest_namespace_entries_and_published_files() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().canonicalize().unwrap();
    let index = state.join("sessions-index.sqlite3");
    let root = state.join("analytics-store");
    let analytics = root.join("analytics");
    let received = root.join("received-indexes");
    fs::create_dir_all(analytics.join("dim_price")).unwrap();
    fs::create_dir(&received).unwrap();

    let identity = json!({
        "format": "semon-producer-1",
        "namespace": format!("origin-{}", "a".repeat(64)),
        "origin_incarnation": format!("producer-{}", "b".repeat(64)),
    });
    let namespace = state.join(ANALYTICS_NAMESPACE_FILE);
    fs::write(&namespace, identity.to_string()).unwrap();
    let manifest_path = analytics.join("manifest.json");
    let data = analytics.join("dim_price/g1.parquet");
    fs::write(&data, b"data").unwrap();

    let mut manifest = Manifest::empty();
    manifest.generation = 1;
    manifest.global_files.push(semon_asi::store::FileEntry {
        table: "dim_price".into(),
        path: "dim_price/g1.parquet".into(),
        level: 0,
        generation: 1,
        min_row_gen: 1,
        max_row_gen: 1,
        rows: 1,
        bytes: 4,
        memory: 4,
        dead: None,
    });
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let cache = ManifestCache::default();
    let first = cache.load(&index, &root).unwrap();
    assert!(Arc::ptr_eq(&first, &cache.load(&index, &root).unwrap()));
    manifest.generation = 2;
    let stage = analytics.join("next.json");
    fs::write(&stage, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::rename(&stage, &manifest_path).unwrap();
    let next = cache.load(&index, &root).unwrap();
    assert_eq!(next.generation, 2);
    assert!(!Arc::ptr_eq(&first, &next));

    // Even an empty enrolled state changes the exact entry set.
    let machine = received.join("machine-1234567890abcdef");
    fs::create_dir(&machine).unwrap();
    let with_machine = cache.load(&index, &root).unwrap();
    assert!(!Arc::ptr_eq(&next, &with_machine));
    let machine_namespace = machine.join(ANALYTICS_NAMESPACE_FILE);
    fs::write(&machine_namespace, identity.to_string()).unwrap();
    assert!(cache.load(&index, &root).is_err(), "duplicate namespace");
    fs::remove_file(&machine_namespace).unwrap();
    cache.load(&index, &root).unwrap();

    symlink(&namespace, &machine_namespace).unwrap();
    assert!(cache.load(&index, &root).is_err(), "symlinked namespace");
    fs::remove_file(&machine_namespace).unwrap();
    fs::remove_dir(&machine).unwrap();
    cache.load(&index, &root).unwrap();

    fs::rename(&manifest_path, &stage).unwrap();
    symlink(&stage, &manifest_path).unwrap();
    assert!(cache.load(&index, &root).is_err(), "symlinked manifest");
    fs::rename(&stage, &manifest_path).unwrap();
    cache.load(&index, &root).unwrap();

    fs::write(&data, b"changed size").unwrap();
    assert!(cache.load(&index, &root).is_err(), "corrupt published file");
    fs::write(&data, b"data").unwrap();
    cache.load(&index, &root).unwrap();
    let moved = analytics.join("backup.parquet");
    fs::rename(&data, &moved).unwrap();
    symlink(&moved, &data).unwrap();
    assert!(
        cache.load(&index, &root).is_err(),
        "symlinked published file"
    );
}
