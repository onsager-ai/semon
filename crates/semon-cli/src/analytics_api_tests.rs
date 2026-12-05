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

fn fixture_request(spend: bool, manifest: &Manifest) -> Request {
    report_request(
        NOW_MS,
        spend,
        &json!({"origin":"HOST"}),
        &json!({"projects":{"host:/work/repo":"project"}, "repos":{"managed":"repo"}}),
        None,
        manifest,
    )
}

fn run_report(db: &Connection, spend: bool) -> Value {
    run_fixture_report(db, spend, fixture_request(spend, &Manifest::empty()))
}

fn run_fixture_report(db: &Connection, spend: bool, request: Request) -> Value {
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

/// The writer tests verify persistence and dirty-day replacement independently.
/// Here the same report executes against raw SQL and known daily input buckets.
#[test]
fn daily_report_matches_raw_at_boundaries_and_after_price_publications() {
    use semon_asi::read_pricing::{V_PRICE_WIDE_SQL, V_STEP_COST_SQL, V_USAGE_DAILY_COST_SQL};
    use semon_asi::store::{FileEntry, PartitionRef};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "DROP VIEW v_step_cost;
         INSERT INTO fact_step
         SELECT f.* REPLACE (id AS step_uid, CAST(stamp AS TIMESTAMP) AS ts, left(stamp, 10) AS dt, quantity AS input_tokens)
         FROM fact_step f CROSS JOIN (VALUES
            ('before-90d', '2026-09-05 23:59:59.999', 3),
            ('90d',        '2026-09-06 00:00:00.000', 5),
            ('after-30d',  '2026-11-03 12:00:00.001', 7),
            ('low',        '2026-11-15 11:59:59.999', 9),
            ('high',       '2026-11-15 12:00:00.000', 11),
            ('interior',   '2026-11-19 12:00:00.000', 13),
            ('custody',    '2026-11-20 12:00:00.000', 17),
            ('prev-start', '2026-11-26 00:00:00.000', 19),
            ('after-7d',   '2026-11-26 12:00:00.001', 21),
            ('prev-end',   '2026-12-02 23:59:59.999', 23),
            ('prev-before','2026-11-25 23:59:59.999', 25),
            ('hour',       '2026-12-01 13:00:00.000', 27))
         bounds_data(id, stamp, quantity) WHERE step_uid = '30d';
         UPDATE fact_step SET model_key = 'custody-model' WHERE step_uid = 'custody';
         ALTER TABLE fact_step ADD COLUMN model_alias VARCHAR;
         UPDATE fact_step SET model_alias = model_key;
         ALTER TABLE fact_step ADD COLUMN provider VARCHAR DEFAULT 'openai';
         ALTER TABLE fact_step ADD COLUMN date_key BIGINT;
         ALTER TABLE fact_step ADD COLUMN speed VARCHAR;
         ALTER TABLE fact_step ADD COLUMN service_tier VARCHAR;
         ALTER TABLE fact_step ADD COLUMN context_tokens BIGINT;
         ALTER TABLE fact_step ADD COLUMN reasoning_tokens BIGINT;
         ALTER TABLE fact_step ADD COLUMN prompt_size_tokens BIGINT DEFAULT 100;
         UPDATE fact_step SET prompt_size_tokens = 300 WHERE step_uid = 'high';
         ALTER TABLE fact_step ADD COLUMN split_unknown BOOLEAN DEFAULT false;
         ALTER TABLE fact_step ADD COLUMN evidence_sha256 VARCHAR DEFAULT 'fixture-evidence';
         ALTER TABLE fact_step ADD COLUMN web_search_requests BIGINT DEFAULT 0;
         CREATE TABLE dim_price_override AS
         SELECT 'custody' AS step_uid, 'fixture-evidence' AS evidence_sha256, 0.125 AS usd_est,
                NULL::DOUBLE AS input_usd, NULL::DOUBLE AS cache_read_usd, NULL::DOUBLE AS cache_write_usd,
                NULL::DOUBLE AS output_usd, 'custody' AS override_version;
         CREATE TABLE dim_price AS
         SELECT 'openai' AS provider, 'codex-model' AS model, 'codex-model' AS model_alias,
                false AS is_proxy, NULL::VARCHAR AS service_tier, 'fixture' AS price_version,
                NULL::VARCHAR AS speed, NULL::VARCHAR AS tier, 'input' AS rate_kind, 'available' AS rate_status,
                500000.0::DOUBLE AS usd_per_unit, NULL::BIGINT AS threshold_tokens,
                'standard' AS fast_mode, NULL::DOUBLE AS fast_multiplier,
                TIMESTAMP '1970-01-01' AS valid_from, NULL::TIMESTAMP AS valid_to;
         CREATE VIEW _asi_active_price AS SELECT * FROM dim_price;
         CREATE TABLE agg_usage_daily AS
         SELECT f.dt, false AS is_turn, f.provider, f.model_key, f.model_alias, f.speed, f.service_tier,
                f.split_unknown, f.cache_unknown, true AS usage_known, CAST(f.dt AS TIMESTAMP) AS as_of,
                NULL::VARCHAR AS eligible_google_id, bool_or(o.usd_est IS NOT NULL) AS has_override,
                min(prompt_size_tokens) AS min_prompt_tokens, sum(o.usd_est) AS override_usd,
                sum(f.input_tokens) AS input_tokens, sum(f.output_tokens) AS output_tokens,
                sum(f.cache_read_tokens) AS cache_read_tokens, sum(f.cache_write_5m_tokens) AS cache_write_5m_tokens,
                sum(f.cache_write_1h_tokens) AS cache_write_1h_tokens, sum(f.web_search_requests) AS web_search_requests,
                sum(f.input_tokens) AS tokens, count(*)::BIGINT AS row_count
         FROM fact_step f LEFT JOIN dim_price_override o USING (step_uid, evidence_sha256)
         WHERE usage_owner = 'exclusive' GROUP BY ALL;
         CREATE TABLE agg_activity_daily AS
         SELECT dt, 'origin' AS machine_key,
                CASE WHEN s.harness_key = 'claude' AND f.cache_unknown THEN 'kiro' ELSE s.harness_key END AS provider,
                max(ts) FILTER (WHERE usage_owner = 'exclusive') AS last_step,
                NULL::TIMESTAMP AS last_turn, max(ts) AS last_ingest
         FROM fact_step f JOIN dim_session s USING (session_uid) GROUP BY ALL;",
    ).unwrap();
    for (name, sql) in [
        ("v_price_wide", V_PRICE_WIDE_SQL),
        ("v_step_cost", V_STEP_COST_SQL),
        ("v_usage_daily_cost", V_USAGE_DAILY_COST_SQL),
    ] {
        db.execute_batch(&format!("CREATE VIEW {name} AS {sql}"))
            .unwrap();
    }
    let mut manifest = Manifest::empty();
    manifest.generation = 1;
    manifest.price_prompt_thresholds = Some(vec![]);
    for table in ["agg_usage_daily", "agg_activity_daily"] {
        manifest.global_files.push(FileEntry {
            table: table.into(),
            path: format!("{table}/g1.parquet"),
            level: 0,
            generation: 1,
            min_row_gen: 1,
            max_row_gen: 1,
            rows: 0,
            bytes: 0,
            memory: 0,
            dead: None,
        });
    }
    let mut dates = db
        .prepare("SELECT dt FROM fact_step UNION SELECT dt FROM fact_turn")
        .unwrap();
    for date in dates.query_map([], |row| row.get::<_, String>(0)).unwrap() {
        let dt = date.unwrap();
        manifest.partitions.insert(
            dt.clone(),
            PartitionRef {
                partition_version: 1,
                live_map: format!("live/dt={dt}/g1.parquet"),
                manifest_path: format!("manifests/dt={dt}/v1.json"),
            },
        );
        manifest.rollup_days.insert(
            dt,
            semon_asi::RollupDay {
                source_generation: 1,
                rollup_prompt_thresholds: vec![],
                latest_turn_ms: None,
            },
        );
    }
    let compare = |manifest: &Manifest| {
        for spend in [true, false] {
            let expected = run_report(&db, spend);
            let actual = run_fixture_report(&db, spend, fixture_request(spend, manifest));
            assert_report_close(&expected, &actual, "$");
        }
    };

    let routes_midday_to_raw = |manifest: &Manifest| {
        let request = fixture_request(true, manifest);
        assert!(
            request
                .query
                .contains("FROM v_usage_daily_cost WHERE dt IN")
        );
        assert!(request.query.contains("FROM priced_facts WHERE dt <> $9"));
        !request.params.iter().any(|param| param == "2026-11-15")
    };
    assert!(!routes_midday_to_raw(&manifest));
    compare(&manifest);

    db.execute_batch(
        "UPDATE dim_price SET valid_to = TIMESTAMP '2026-11-15 12:00:00';
         INSERT INTO dim_price SELECT * REPLACE (TIMESTAMP '2026-11-15 12:00:00' AS valid_from,
             NULL::TIMESTAMP AS valid_to, 700000.0 AS usd_per_unit) FROM dim_price;",
    )
    .unwrap();
    manifest.midday_price_dts = vec!["2026-11-15".into()];
    assert!(routes_midday_to_raw(&manifest));
    compare(&manifest);

    db.execute_batch(
        "INSERT INTO dim_price SELECT * REPLACE ('long_context' AS tier, 200 AS threshold_tokens,
             1200000.0 AS usd_per_unit) FROM dim_price WHERE valid_to IS NULL;",
    )
    .unwrap();
    manifest.price_prompt_thresholds = Some(vec![200]);
    // This day was rebuilt under the new threshold and still uses its bucket.
    manifest
        .rollup_days
        .get_mut("2026-11-19")
        .unwrap()
        .rollup_prompt_thresholds = vec![200];
    manifest
        .rollup_days
        .get_mut("2026-11-20")
        .unwrap()
        .rollup_prompt_thresholds = vec![200];
    compare(&manifest);

    db.execute_batch(
        "UPDATE dim_price_override SET usd_est = 0.25;
         UPDATE agg_usage_daily SET override_usd = 0.25 WHERE has_override;",
    )
    .unwrap();
    compare(&manifest);
    db.execute_batch(
        "INSERT INTO dim_price SELECT * REPLACE ('custody-model' AS model, 'custody-model' AS model_alias,
             TIMESTAMP '1970-01-01' AS valid_from, 900000.0 AS usd_per_unit)
         FROM dim_price WHERE tier IS NULL AND valid_to IS NULL;",
    ).unwrap();
    // The aggregate still has the custody sum. The catalog takes precedence.
    compare(&manifest);

    // Even a complete 90-day catalog fits the worker's SQL cap.
    let safe_day = manifest.rollup_days["2026-11-19"].clone();
    for offset in 0..90 {
        let dt = semon_asi::schema::dt_from_ms(Some(NOW_MS - offset * 86_400_000));
        manifest.partitions.insert(
            dt.clone(),
            PartitionRef {
                partition_version: 1,
                live_map: format!("live/dt={dt}/g1.parquet"),
                manifest_path: format!("manifests/dt={dt}/v1.json"),
            },
        );
        manifest.rollup_days.insert(dt, safe_day.clone());
    }
    let request = fixture_request(true, &manifest);
    assert!(request.params.len() > 80);
    assert!(request.query.len() <= query::MAX_SQL_BYTES);
}

fn assert_report_close(expected: &Value, actual: &Value, path: &str) {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            assert_eq!(expected.len(), actual.len(), "{path}");
            for (key, value) in expected {
                assert_report_close(value, &actual[key], &format!("{path}.{key}"));
            }
        }
        (Value::Array(expected), Value::Array(actual)) => {
            assert_eq!(expected.len(), actual.len(), "{path}");
            for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
                assert_report_close(expected, actual, &format!("{path}[{index}]"));
            }
        }
        (Value::Number(expected), Value::Number(actual)) => {
            assert!(
                (expected.as_f64().unwrap() - actual.as_f64().unwrap()).abs() <= 1e-9,
                "{path}: expected {expected}, got {actual}"
            );
        }
        _ => assert_eq!(expected, actual, "{path}"),
    }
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
