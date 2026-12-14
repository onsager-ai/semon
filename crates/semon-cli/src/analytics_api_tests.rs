use std::{sync::Barrier, thread, time::Duration};

use chrono::DateTime;
use semon_asi::read_pricing::Connection;
use semon_asi::store::{FileEntry, PartitionRef};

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
               session_uid = 'k' AS cache_unknown, 100::BIGINT AS prompt_size_tokens,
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
    ALTER TABLE fact_step ADD COLUMN split_unknown BOOLEAN DEFAULT false;
    ALTER TABLE fact_step ADD COLUMN cache_rates DOUBLE[];
    ALTER TABLE fact_step ADD COLUMN cache_observed_usd DOUBLE[] DEFAULT [NULL, 0, 0, 0, 0];
    ALTER TABLE fact_step ADD COLUMN cache_digest_eligible BOOLEAN DEFAULT true;
    ALTER TABLE fact_step ADD COLUMN web_search_requests BIGINT DEFAULT 0;
    CREATE VIEW v_step_cost AS SELECT * FROM fact_step;
    CREATE TABLE fact_turn AS
        SELECT id AS turn_uid, 'a' AS session_uid, 'agy' AS thread_id, run_id,
               CAST(ts AS TIMESTAMP) AS started_at, left(ts, 10) AS dt,
               NULL::VARCHAR AS executed_model, 'gemini' AS selected_model,
               input_tokens, 2 AS cached_input_tokens, NULL::BIGINT AS cache_creation_tokens,
               2 AS output_tokens, CAST(usd AS DOUBLE) AS usd_est, 'google' AS provider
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
               TIMESTAMP '2026-12-03 10:00:00' AS requested_at,
               TIMESTAMP '2026-12-03 10:00:00' AS completed_at
        FROM (VALUES ('c-run', 'codex', 'native'), ('s-run', 'claudeAgent', NULL))
        r(run_id, provider, native_session_id);
    CREATE TABLE dim_t3_source AS
        SELECT 'host' AS machine_key,
               TIMESTAMP '2026-12-02 00:00:00' AS coverage_start_at,
               TIMESTAMP '2026-12-03 10:00:00' AS latest_interaction_at,
               TIMESTAMP '2026-12-03 10:00:00' AS latest_run_at,
               TIMESTAMP '2026-12-03 11:00:00' AS materialized_at;
";

#[test]
fn reports_min_query_timeout_is_opt_in() {
    let reports = Reports::new(AnalyticsSettings::default(), None).unwrap();
    let request = Request::new("SELECT 1");
    assert_eq!(reports.apply_min_query_timeout(&request).timeout_ms, 2_000);

    let reports = reports.with_min_query_timeout_ms(60_000);
    assert_eq!(reports.apply_min_query_timeout(&request).timeout_ms, 60_000);
}

fn register_fixture_spend(db: &Connection) {
    db.execute_batch(&semon_asi::read_pricing::spend_usage_cost_template())
        .unwrap();
}

fn fixture_request(spend: bool, manifest: &Manifest) -> Request {
    let hosts = json!({"origin":"HOST"});
    if spend {
        let inputs = SpendInputs {
            price_fingerprint: price_fingerprint(manifest),
            spend_fingerprint: spend_fingerprint(manifest),
            hosts,
            quota: None,
        };
        let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
        spend_request(NOW_MS, &inputs, manifest, &window)
    } else {
        completeness_request(NOW_MS, &hosts, manifest)
    }
}

fn run_report(db: &Connection, spend: bool) -> Value {
    run_fixture_report(db, spend, fixture_request(spend, &Manifest::empty()))
}

fn bind_report(statement: &mut semon_asi::read_pricing::DuckdbStatement<'_>, params: &[Value]) {
    for (index, param) in params.iter().enumerate() {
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
}

fn run_fixture_report(db: &Connection, spend: bool, request: Request) -> Value {
    let result = run_fixture_query(db, request);
    let report = if spend {
        SpendResult::from_query(result).unwrap().query
    } else {
        result
    };
    render_report(report, spend, None).unwrap()
}

fn run_fixture_query(db: &Connection, request: Request) -> QueryResult {
    if request.query.contains("report_activity_raw(") {
        db.execute_batch(
            &query::REPORT_ACTIVITY_RAW_SQL.replace("CREATE MACRO", "CREATE OR REPLACE MACRO"),
        )
        .unwrap();
    }
    assert!(request.query.len() <= query::MAX_SQL_BYTES);
    let mut statement = db.prepare(&request.query).unwrap();
    assert_eq!(statement.parameter_count(), request.params.len());
    bind_report(&mut statement, &request.params);
    statement.raw_execute().unwrap();
    let mut cursor = statement.raw_query();
    let mut rows = Vec::new();
    while let Some(row) = cursor.next().unwrap() {
        rows.push(vec![
            json!(row.get::<_, String>(0).unwrap()),
            json!(row.get::<_, String>(1).unwrap()),
        ]);
    }
    QueryResult {
        asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
        snapshot: "1".into(),
        columns: Vec::new(),
        row_count: rows.len(),
        rows,
        truncated: false,
        elapsed_ms: 0,
        data_notice: String::new(),
    }
}

fn projected_report_fixture() -> (Connection, Manifest) {
    use semon_asi::read_pricing::{
        V_PRICE_WIDE_SQL, V_STEP_COST_SQL, V_TURN_COST_SQL, V_USAGE_DAILY_COST_SQL,
        spend_projected_usage_cost_macro, task_usage_cost_macro,
    };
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
            ('prev-after', '2026-11-26 00:00:00.001', 29),
            ('after-midnight', '2026-12-03 00:00:00.001', 31),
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
         UPDATE fact_step SET prompt_size_tokens = 300 WHERE step_uid = 'high';
         ALTER TABLE fact_step ADD COLUMN evidence_sha256 VARCHAR DEFAULT 'fixture-evidence';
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
                min(prompt_size_tokens) AS min_prompt_tokens, max(prompt_size_tokens) AS max_prompt_tokens, sum(o.usd_est) AS override_usd,
                sum(f.input_tokens) AS input_tokens, sum(f.output_tokens) AS output_tokens,
                sum(f.cache_read_tokens) AS cache_read_tokens, sum(f.cache_write_5m_tokens) AS cache_write_5m_tokens,
                sum(f.cache_write_1h_tokens) AS cache_write_1h_tokens, sum(f.web_search_requests) AS web_search_requests,
                sum(f.input_tokens) AS tokens, count(*)::BIGINT AS row_count
         FROM fact_step f LEFT JOIN dim_price_override o USING (step_uid, evidence_sha256)
         WHERE usage_owner = 'exclusive' GROUP BY ALL;
         DROP VIEW v_turn_cost;
         ALTER TABLE fact_turn ADD COLUMN initiator VARCHAR;
         ALTER TABLE fact_turn ADD COLUMN ended_at TIMESTAMP;
         ALTER TABLE fact_turn ADD COLUMN step_count BIGINT;
         ALTER TABLE fact_turn ADD COLUMN provider_turn_id VARCHAR;
         ALTER TABLE fact_turn ADD COLUMN provider_instance_id VARCHAR;
         ALTER TABLE fact_turn ADD COLUMN duration_ms BIGINT;
         ALTER TABLE fact_turn ADD COLUMN usage_scope VARCHAR;
         ALTER TABLE fact_turn ADD COLUMN usage_status VARCHAR DEFAULT 'complete';
         ALTER TABLE fact_turn ADD COLUMN reasoning_tokens BIGINT;
         ALTER TABLE fact_turn ADD COLUMN has_subagents BOOLEAN;
         ALTER TABLE fact_turn ADD COLUMN model_alias VARCHAR;
         ALTER TABLE fact_turn ADD COLUMN speed VARCHAR;
         ALTER TABLE fact_turn ADD COLUMN service_tier VARCHAR DEFAULT 'standard';
         ALTER TABLE fact_turn ADD COLUMN prompt_size_tokens BIGINT;
         ALTER TABLE fact_turn ADD COLUMN _gen BIGINT;
         INSERT INTO fact_turn SELECT * REPLACE ('orphan' AS turn_uid, 'missing' AS session_uid)
         FROM fact_turn WHERE turn_uid = 'boundary';
         UPDATE fact_turn SET executed_model = 'google/gemini-4-neon' WHERE turn_uid <> 'boundary';
         UPDATE fact_turn SET ended_at = started_at + INTERVAL '1 minute' WHERE turn_uid = 'managed';
         INSERT INTO dim_price SELECT dim_price.* REPLACE ('google' AS provider, 'gemini-4-neon' AS model,
                 'gemini-4-neon' AS model_alias, 'standard' AS service_tier, kind AS rate_kind)
         FROM dim_price CROSS JOIN (VALUES ('input'), ('cache_read'), ('output')) rates(kind)
         WHERE provider = 'openai';
         CREATE TABLE agg_task_usage AS
         SELECT f.dt, f.session_uid, s.machine_key, s.harness_key, s.native_session_id, NULL::VARCHAR AS thread_id,
                f.repo_key, f.ts AS attributed_at, f.ts AS as_of, false AS is_turn, NULL::VARCHAR AS eligible_google_id,
                f.model_key, f.model_alias, f.provider, f.speed, f.service_tier, f.split_unknown, f.cache_unknown,
                f.prompt_size_tokens, f.input_tokens, f.output_tokens, f.cache_read_tokens, f.cache_write_5m_tokens,
                f.cache_write_1h_tokens, f.web_search_requests,
                f.input_tokens + f.output_tokens + f.cache_read_tokens + f.cache_write_5m_tokens + f.cache_write_1h_tokens AS tokens,
                o.usd_est AS override_usd
         FROM fact_step f JOIN dim_session s USING (session_uid)
         LEFT JOIN dim_price_override o USING (step_uid, evidence_sha256)
         WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
         UNION ALL
         SELECT t.dt, t.session_uid, s.machine_key, s.harness_key, s.native_session_id, t.thread_id, s.repo_key,
                t.started_at, coalesce(t.ended_at, t.started_at), true,
                CASE WHEN t.executed_model = 'google/gemini-4-neon' THEN 'gemini-4-neon' END,
                coalesce(t.executed_model, t.selected_model), NULL, t.provider, t.speed, t.service_tier,
                false, false, t.prompt_size_tokens, t.input_tokens - t.cached_input_tokens,
                t.output_tokens, t.cached_input_tokens, 0, 0, 0, t.input_tokens + t.output_tokens, NULL
         FROM fact_turn t LEFT JOIN dim_session s USING (session_uid) WHERE run_id IS NOT NULL;
         CREATE TABLE agg_session_activity AS
         SELECT dt, machine_key, harness_key, provider, session_uid,
                count(*) FILTER (WHERE active AND NOT is_turn) > 0 AS has_step,
                count(*) FILTER (WHERE active AND is_turn) > 0 AS has_turn,
                count(*) FILTER (WHERE active AND NOT is_turn) AS exclusive_non_ag_step_count,
                count(*) FILTER (WHERE active AND is_turn) AS turn_count,
                min(ts) FILTER (WHERE active) AS min_ts, max(ts) FILTER (WHERE active) AS max_ts,
                coalesce(list(epoch_ms(ts) ORDER BY ts) FILTER (WHERE active), []::BIGINT[]) AS event_ms
         FROM (
             SELECT f.dt, s.machine_key, s.harness_key, s.session_uid,
                    CASE WHEN s.harness_key = 'claude' AND f.cache_unknown THEN 'kiro' ELSE s.harness_key END AS provider,
                    f.ts, f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity' AS active, false AS is_turn
             FROM fact_step f JOIN dim_session s USING (session_uid)
             UNION ALL
             SELECT t.dt, s.machine_key, s.harness_key, s.session_uid, 'antigravity', t.started_at, true, true
             FROM fact_turn t JOIN dim_session s USING (session_uid) WHERE t.run_id IS NOT NULL
         ) observations GROUP BY ALL;
         CREATE TABLE agg_activity_daily AS
         SELECT dt, machine_key, provider, max(last_step) AS last_step,
                max(last_turn) AS last_turn, max(last_ingest) AS last_ingest
         FROM (
             SELECT f.dt, s.machine_key,
                    CASE WHEN s.harness_key = 'claude' AND f.cache_unknown THEN 'kiro' ELSE s.harness_key END AS provider,
                    f.ts AS last_ingest, CASE WHEN usage_owner = 'exclusive' THEN ts END AS last_step,
                    NULL::TIMESTAMP AS last_turn
             FROM fact_step f JOIN dim_session s USING (session_uid)
             UNION ALL
             SELECT t.dt, s.machine_key, 'antigravity', t.started_at, NULL, t.started_at
             FROM fact_turn t JOIN dim_session s USING (session_uid) WHERE t.run_id IS NOT NULL
         ) observations GROUP BY ALL;",
    ).unwrap();
    for (name, sql) in [
        ("v_price_wide", V_PRICE_WIDE_SQL),
        ("v_step_cost", V_STEP_COST_SQL),
        ("v_turn_cost", V_TURN_COST_SQL),
        ("v_usage_daily_cost", V_USAGE_DAILY_COST_SQL),
    ] {
        db.execute_batch(&format!("CREATE VIEW {name} AS {sql}"))
            .unwrap();
    }
    db.execute_batch(&semon_asi::read_pricing::spend_usage_cost_macro())
        .unwrap();
    db.execute_batch(query::REPORT_ACTIVITY_SQL).unwrap();
    db.execute_batch(&task_usage_cost_macro()).unwrap();
    db.execute_batch("CREATE VIEW _asi_spend_turn_cost AS SELECT * FROM v_turn_cost;")
        .unwrap();
    db.execute_batch(&spend_projected_usage_cost_macro())
        .unwrap();
    let mut manifest = Manifest::empty();
    manifest.generation = 1;
    manifest.price_prompt_thresholds = Some(vec![]);
    for table in [
        "agg_usage_daily",
        "agg_activity_daily",
        "agg_session_activity",
    ] {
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
    let dates: Vec<String> = db
        .prepare("SELECT dt FROM fact_step UNION SELECT dt FROM fact_turn")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for dt in dates {
        manifest.partitions.insert(
            dt.clone(),
            PartitionRef {
                partition_version: 1,
                live_map: format!("live/dt={dt}/g1.parquet"),
                manifest_path: format!("manifests/dt={dt}/v1.json"),
            },
        );
        manifest.global_files.push(FileEntry {
            table: "agg_task_usage".into(),
            path: format!("agg_task_usage/dt={dt}/g1.parquet"),
            ..manifest.global_files[0].clone()
        });
        manifest.rollup_days.insert(
            dt,
            semon_asi::RollupDay {
                source_generation: 1,
                rollup_prompt_thresholds: vec![],
                price_boundaries: vec![],
                latest_turn_ms: None,
            },
        );
    }
    (db, manifest)
}

/// The writer tests verify persistence and dirty-day replacement independently.
/// Here the same report executes against raw SQL and known daily input buckets.
#[test]
fn daily_report_matches_raw_at_boundaries_and_after_price_publications() {
    let (db, mut manifest) = projected_report_fixture();
    let compare = |manifest: &Manifest| {
        for spend in [true, false] {
            let expected = run_report(&db, spend);
            let actual = run_fixture_report(&db, spend, fixture_request(spend, manifest));
            assert_report_close(&expected, &actual, "$");
        }
    };

    let uses_exact = |manifest: &Manifest, dt: &str| {
        let request = fixture_request(true, manifest);
        assert!(request.query.contains("FROM v_usage_daily_cost"));
        let dates: Value = serde_json::from_str(request.params[6].as_str().unwrap()).unwrap();
        dates["exact"]
            .as_array()
            .unwrap()
            .iter()
            .any(|date| date == dt)
    };
    // Exercise the cache in a quiet interval and at the next window boundary.
    let inputs = || SpendInputs {
        price_fingerprint: price_fingerprint(&manifest),
        spend_fingerprint: spend_fingerprint(&manifest),
        hosts: json!({"origin": "HOST"}),
        quota: None,
    };
    let run_at = |now: i64, inputs: &SpendInputs| {
        let window = Window::parse(&BTreeMap::new(), now).unwrap();
        run_fixture_query(&db, spend_request(now, inputs, &manifest, &window))
    };
    let params = inputs();
    let evaluated_ms = NOW_MS + 2;
    let result = run_at(evaluated_ms, &params);
    let window = Window::parse(&BTreeMap::new(), evaluated_ms).unwrap();
    let next_boundary_ms = spend_calendar_boundary(&window, evaluated_ms);
    assert!(next_boundary_ms > evaluated_ms + 100);
    let cache = CachedSpend {
        inputs: params,
        started: Instant::now(),
        evaluated_ms,
        expiry_ms: next_boundary_ms,
        boundary_ms: next_boundary_ms,
        result: SpendResult::from_query(result).unwrap(),
        rendered: Mutex::default(),
    };
    let now = evaluated_ms + 100;
    assert!(cache.valid(&inputs(), now));
    assert!(!cache.valid(&inputs(), evaluated_ms - 1));
    assert!(!cache.valid(&inputs(), next_boundary_ms));
    let mut changed = inputs();
    changed.spend_fingerprint += 1;
    assert!(!cache.valid(&changed, now));
    let mut changed = inputs();
    changed.hosts = json!({"origin": "renamed"});
    assert!(!cache.valid(&changed, now));

    assert!(!uses_exact(&manifest, "2026-11-15"));
    compare(&manifest);

    db.execute_batch(
        "UPDATE dim_price SET valid_to = TIMESTAMP '2026-11-15 12:00:00' WHERE provider = 'openai';
         INSERT INTO dim_price SELECT * REPLACE (TIMESTAMP '2026-11-15 12:00:00' AS valid_from,
             NULL::TIMESTAMP AS valid_to, 700000.0 AS usd_per_unit) FROM dim_price
         WHERE provider = 'openai';",
    )
    .unwrap();
    manifest.midday_price_dts = vec!["2026-11-15".into()];
    let boundary = 1_794_744_000_000;
    manifest
        .midday_price_boundaries
        .insert("2026-11-15".into(), vec![boundary]);
    assert!(uses_exact(&manifest, "2026-11-15"));
    compare(&manifest);

    db.execute_batch(
        "DELETE FROM agg_usage_daily WHERE dt = '2026-11-15';
         INSERT INTO agg_usage_daily
         SELECT dt, is_turn, provider, model_key, model_alias, speed, service_tier, split_unknown,
             cache_unknown, true,
             CASE WHEN attributed_at < TIMESTAMP '2026-11-15 12:00:00'
                  THEN TIMESTAMP '2026-11-15' ELSE TIMESTAMP '2026-11-15 12:00:00' END,
             eligible_google_id, override_usd IS NOT NULL, prompt_size_tokens, prompt_size_tokens, override_usd, input_tokens,
             output_tokens, cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
             web_search_requests, tokens, 1
         FROM agg_task_usage WHERE dt = '2026-11-15';"
    ).unwrap();
    manifest
        .rollup_days
        .get_mut("2026-11-15")
        .unwrap()
        .price_boundaries = vec![boundary];
    assert!(!uses_exact(&manifest, "2026-11-15"));
    compare(&manifest);

    db.execute_batch(
        "INSERT INTO dim_price SELECT * REPLACE ('long_context' AS tier, 200 AS threshold_tokens,
             1200000.0 AS usd_per_unit) FROM dim_price WHERE provider = 'openai' AND valid_to IS NULL;",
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
         UPDATE agg_usage_daily SET override_usd = 0.25 WHERE has_override;
         UPDATE agg_task_usage SET override_usd = 0.25 WHERE override_usd IS NOT NULL;",
    )
    .unwrap();
    compare(&manifest);
    db.execute_batch(
        "INSERT INTO dim_price SELECT * REPLACE ('custody-model' AS model, 'custody-model' AS model_alias,
             TIMESTAMP '1970-01-01' AS valid_from, 900000.0 AS usd_per_unit)
         FROM dim_price WHERE provider = 'openai' AND tier IS NULL AND valid_to IS NULL;",
    ).unwrap();
    // The aggregate still has the custody sum. The catalog takes precedence.
    compare(&manifest);

    let expected = [run_report(&db, true), run_report(&db, false)];
    // DuckDB binds the route-only branch before pruning it from detail queries.
    db.execute_batch(
        "CREATE TABLE projected_turn_cost AS SELECT * FROM v_turn_cost;
         CREATE OR REPLACE VIEW _asi_spend_turn_cost AS SELECT * FROM projected_turn_cost;
         DROP VIEW v_step_cost; DROP VIEW v_turn_cost;
         DROP TABLE fact_turn; DROP TABLE dim_session;",
    )
    .unwrap();
    for (spend, expected) in [true, false].into_iter().zip(expected) {
        let request = fixture_request(spend, &manifest);
        let mut statement = db
            .prepare(&format!("EXPLAIN (FORMAT JSON) {}", request.query))
            .unwrap();
        bind_report(&mut statement, &request.params);
        statement.raw_execute().unwrap();
        let mut cursor = statement.raw_query();
        let plan: String = cursor.next().unwrap().unwrap().get(1).unwrap();
        assert!(plan.contains("agg_task_usage"));
        assert!(plan.contains("HASH_JOIN"));
        assert!(plan.contains("agg_session_activity"));
        for forbidden in [
            "fact_step",
            "fact_turn",
            "dim_session",
            "_asi_live",
            "dim_price_override",
        ] {
            assert!(!plan.contains(forbidden), "{forbidden}");
        }
        let actual = run_fixture_report(&db, spend, request);
        assert_report_close(&expected, &actual, "$");
    }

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
        if !manifest.rollup_days.contains_key(&dt) {
            manifest.global_files.push(FileEntry {
                table: "agg_task_usage".into(),
                path: format!("agg_task_usage/dt={dt}/g1.parquet"),
                ..manifest.global_files[0].clone()
            });
            manifest.rollup_days.insert(dt, safe_day.clone());
        }
    }
    let request = fixture_request(true, &manifest);
    assert!(request.params.len() < 25);
    assert!(request.query.len() <= query::MAX_SQL_BYTES);
    manifest.price_prompt_thresholds = Some(vec![1_000_000]);
    let exact = fixture_request(true, &manifest);
    let dates: Value = serde_json::from_str(exact.params[6].as_str().unwrap()).unwrap();
    assert_eq!(dates["exact"].as_array().unwrap().len(), 90);
    assert!(exact.query.len() <= query::MAX_SQL_BYTES);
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
fn publish_prices_accepts_an_explicit_custody_bundle() {
    let command = crate::parse_publish_prices_args(
        ["--custody-bundle", "/fixture/v5-export"]
            .into_iter()
            .map(str::to_owned),
    )
    .unwrap();
    let crate::Command::PublishPrices {
        custody: Some(bundle),
        ..
    } = command
    else {
        panic!("missing custody bundle");
    };
    assert_eq!(bundle, PathBuf::from("/fixture/v5-export"));
}

#[test]
fn report_rollups_keep_period_edges_prices_and_completeness() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();

    register_fixture_spend(&db);
    let result = run_fixture_query(&db, fixture_request(true, &Manifest::empty()));
    let result = SpendResult::from_query(result).unwrap();
    let base = render_report(result.query.clone(), true, None).unwrap();
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let spend = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let totals = &base["totals"];
    for (period, exact, metered, list, tokens, unpriced, priced_steps, unpriced_steps) in [
        ("today", 64.0, 192.0, 2.0, 918, 520, 2, 1),
        ("24h", 112.0, 240.0, 2.0, 1_014, 520, 4, 1),
        ("7d", 124.0, 252.0, 2.0, 1_038, 520, 6, 1),
        ("30d", 127.0, 255.0, 2.0, 1_044, 520, 8, 1),
        ("same_time_yesterday", 8.0, 8.0, 0.0, 16, 0, 1, 0),
    ] {
        let mut expected = json!({
            "exact_usd": exact, "metered_exact_usd": exact, "metered_exact_plus_proxy_usd": metered,
            "antigravity_list_usd": list, "exact_plus_proxy_usd": metered + list,
            "total_tokens": tokens, "unpriced_tokens": unpriced,
            "priced_steps": priced_steps, "unpriced_steps": unpriced_steps,
            "cache_unknown_usd_range": null, "cache_unknown_tokens": 512 * unpriced_steps,
            "cache_unknown_steps": unpriced_steps,
        });
        if unpriced_steps > 0 {
            for key in [
                "cache_estimated_steps",
                "cache_estimated_tokens",
                "cache_range_only_steps",
                "cache_range_only_tokens",
            ] {
                expected[key] = json!(0);
            }
        }
        assert_eq!(totals[period], expected, "{period}");
    }
    assert_eq!(base["pricing_coverage"]["prev_7d"]["total_tokens"], 124);
    assert_eq!(spend["buckets"]["daily_90d"][0]["total_tokens"], 3);
    assert_eq!(spend["buckets"]["hourly_48h"].as_array().unwrap().len(), 6);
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
    // The 06:45 turn is exactly five hours before the 11:45 turn.
    assert_eq!(spend["antigravity_quota"]["burn_proxy_5h_turns"], 2);
    assert_eq!(spend["antigravity_quota"]["burn_proxy_5h_tokens"], 22);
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
    fs::create_dir_all(analytics.join("agg_session_activity")).unwrap();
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
    let activity_data = analytics.join("agg_session_activity/g1.parquet");
    fs::write(&data, b"data").unwrap();
    fs::write(&activity_data, b"data").unwrap();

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
    manifest.global_files.push(semon_asi::store::FileEntry {
        table: "agg_session_activity".into(),
        path: "agg_session_activity/g1.parquet".into(),
        ..manifest.global_files[0].clone()
    });
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let cache = ManifestCache::default();
    let first = cache.load(&index, &root, None).unwrap();
    assert!(Arc::ptr_eq(
        &first,
        &cache.load(&index, &root, None).unwrap()
    ));
    let stage = analytics.join("next.json");
    let mut attempted = Vec::new();
    let next = with_snapshot_retry(
        |stale| cache.load(&index, &root, stale),
        |pinned| {
            attempted.push(pinned.generation);
            if attempted.len() == 1 {
                manifest.generation = 2;
                fs::write(&stage, serde_json::to_vec(&manifest).unwrap()).unwrap();
                fs::rename(&stage, &manifest_path).unwrap();
            }
            validate_snapshot(pinned, snapshot_result(2, false))
        },
    )
    .unwrap();
    assert_eq!(attempted, [1, 2]);
    assert_eq!(next.snapshot, "2");
    let next = cache.load(&index, &root, None).unwrap();
    assert_eq!(next.generation, 2);
    assert!(!Arc::ptr_eq(&first, &next));

    fs::remove_file(&activity_data).unwrap();
    assert!(
        cache.load(&index, &root, None).is_err(),
        "missing session activity projection"
    );
    fs::write(&activity_data, b"data").unwrap();
    cache.load(&index, &root, None).unwrap();

    // Even an empty enrolled state changes the exact entry set.
    let machine = received.join("machine-1234567890abcdef");
    fs::create_dir(&machine).unwrap();
    let with_machine = cache.load(&index, &root, None).unwrap();
    assert!(!Arc::ptr_eq(&next, &with_machine));
    let machine_namespace = machine.join(ANALYTICS_NAMESPACE_FILE);
    fs::write(&machine_namespace, identity.to_string()).unwrap();
    assert!(
        cache.load(&index, &root, None).is_err(),
        "duplicate namespace"
    );
    fs::remove_file(&machine_namespace).unwrap();
    cache.load(&index, &root, None).unwrap();

    symlink(&namespace, &machine_namespace).unwrap();
    assert!(
        cache.load(&index, &root, None).is_err(),
        "symlinked namespace"
    );
    fs::remove_file(&machine_namespace).unwrap();
    fs::remove_dir(&machine).unwrap();
    cache.load(&index, &root, None).unwrap();

    fs::rename(&manifest_path, &stage).unwrap();
    symlink(&stage, &manifest_path).unwrap();
    assert!(
        cache.load(&index, &root, None).is_err(),
        "symlinked manifest"
    );
    fs::rename(&stage, &manifest_path).unwrap();
    cache.load(&index, &root, None).unwrap();

    fs::write(&data, b"changed size").unwrap();
    assert!(
        cache.load(&index, &root, None).is_err(),
        "corrupt published file"
    );
    fs::write(&data, b"data").unwrap();
    cache.load(&index, &root, None).unwrap();
    let moved = analytics.join("backup.parquet");
    fs::rename(&data, &moved).unwrap();
    symlink(&moved, &data).unwrap();
    assert!(
        cache.load(&index, &root, None).is_err(),
        "symlinked published file"
    );
}

#[test]
fn v2_spend_excludes_synthetic_native_and_projected_money_rows() {
    for projected in [false, true] {
        let (db, manifest) = if projected {
            projected_report_fixture()
        } else {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(FIXTURE).unwrap();
            register_fixture_spend(&db);
            (db, Manifest::empty())
        };
        let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
        let render = || {
            let result =
                SpendResult::from_query(run_fixture_query(&db, fixture_request(true, &manifest)))
                    .unwrap();
            render_spend(
                &result,
                &window,
                NOW_MS,
                None,
                &analytics_magpie::Billing::default(),
            )
            .unwrap()
        };
        let baseline = render();
        db.execute_batch(
            "INSERT INTO fact_step SELECT * REPLACE ('synthetic' AS step_uid,
                '<synthetic>' AS model_key, 0 AS input_tokens, 0 AS output_tokens,
                0 AS cache_read_tokens, 0 AS cache_write_5m_tokens, 0 AS cache_write_1h_tokens,
                NULL AS exact_usd, NULL AS proxy_usd)
             FROM fact_step WHERE step_uid = 'unpriced';
             INSERT INTO fact_turn SELECT * REPLACE ('synthetic' AS turn_uid,
                '<synthetic>' AS selected_model, '<synthetic>' AS executed_model,
                0 AS input_tokens, 0 AS cached_input_tokens, 0 AS output_tokens, NULL AS usd_est)
             FROM fact_turn WHERE turn_uid = 'managed';",
        )
        .unwrap();
        if projected {
            db.execute_batch(
                "INSERT INTO agg_task_usage SELECT * REPLACE ('<synthetic>' AS model_key, 0 AS tokens)
                 FROM agg_task_usage WHERE NOT is_turn LIMIT 1;
                 INSERT INTO agg_usage_daily SELECT * REPLACE ('<synthetic>' AS model_key, 0 AS tokens)
                 FROM agg_usage_daily WHERE NOT is_turn LIMIT 1;",
            ).unwrap();
        }
        let report = render();
        for key in [
            "by_harness_model",
            "by_scope_model",
            "by_scope",
            "pricing_coverage",
            "totals",
        ] {
            assert_eq!(report[key], baseline[key], "{projected}: {key}");
        }
        assert_eq!(report["window"]["current"], baseline["window"]["current"]);
        for key in ["by_harness_model", "by_scope_model"] {
            assert!(!report[key].to_string().contains("<synthetic>"));
        }
        for table in ["fact_step", "fact_turn"] {
            let id = if table == "fact_step" {
                "step_uid"
            } else {
                "turn_uid"
            };
            let count: i64 = db
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE {id} = 'synthetic'"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
    }
}

#[test]
fn v2_spend_carbon_fallback_does_not_change_metered_cash() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    register_fixture_spend(&db);
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let render = || {
        let result = SpendResult::from_query(run_fixture_query(
            &db,
            fixture_request(true, &Manifest::empty()),
        ))
        .unwrap();
        render_spend(
            &result,
            &window,
            NOW_MS,
            None,
            &analytics_magpie::Billing::default(),
        )
        .unwrap()
    };
    let baseline = render();
    db.execute_batch("UPDATE fact_turn SET selected_model = 'gemini-4-carbon', usd_est = NULL WHERE turn_uid = 'managed'").unwrap();
    let report = render();
    let carbon = report["by_harness_model"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == "gemini-4-carbon")
        .unwrap();
    assert!((carbon["usd_est"].as_f64().unwrap() - 0.0000804).abs() < 1e-12);
    assert_eq!(
        report["totals"]["today"]["metered_exact_plus_proxy_usd"],
        baseline["totals"]["today"]["metered_exact_plus_proxy_usd"]
    );
    assert_eq!(
        report["billing_headline"]["metered_cash"],
        baseline["billing_headline"]["metered_cash"]
    );
}

#[test]
fn v2_spend_uses_the_same_priced_rows_for_legacy_and_local_windows() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "UPDATE fact_turn SET selected_model = 'invalid/model' WHERE turn_uid = 'managed';
         INSERT INTO fact_turn SELECT * REPLACE ('non-antigravity' AS turn_uid, 'c' AS session_uid)
         FROM fact_turn WHERE turn_uid = 'managed';",
    )
    .unwrap();
    register_fixture_spend(&db);
    let manifest = Manifest::empty();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin":"HOST"}),
        quota: None,
    };
    let now = NOW_MS + 1;
    let run = |params: &[(&str, &str)]| {
        let params = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let window = Window::parse(&params, now).unwrap();
        let result = run_fixture_query(&db, spend_request(now, &inputs, &manifest, &window));
        render_spend(
            &SpendResult::from_query(result).unwrap(),
            &window,
            now,
            None,
            &analytics_magpie::Billing::default(),
        )
        .unwrap()
    };
    let utc = run(&[]);
    let shanghai = run(&[("tz", "Asia/Shanghai"), ("granularity", "hour")]);
    assert_eq!(utc["schema"], "semon-analytics-spend/v2");
    assert!(utc.get("by_lane").is_none());
    assert!(utc["window"].get("by_lane").is_none());
    assert!(utc.get("top_drivers_today").is_none());
    assert!(utc["by_route"].is_array());
    assert_eq!(utc["quota_headroom"], json!([]));
    assert!(
        utc["digest"]["markdown_lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line
                .as_str()
                .is_some_and(|line| line.starts_with("Top drivers: org/repo / codex/codex-model")))
    );
    assert_eq!(utc["totals"], shanghai["totals"]);
    assert_eq!(utc["totals"]["today"]["total_tokens"], 918);
    assert_eq!(utc["window"]["current"]["total_tokens"], 918);
    assert_eq!(
        utc["pricing_coverage"]["today"]["by_method"]["proxy:unknown"]["usd_est"],
        2.0
    );
    assert_eq!(shanghai["window"]["current"]["exact_usd"], 64.0);
    assert_eq!(
        shanghai["window"]["buckets"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["bucket"],
        "2026-12-03T20:00+08:00"
    );
    assert_eq!(
        shanghai["window"]["buckets"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["partial"],
        true
    );
    assert_eq!(
        shanghai["window"]["by_scope"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["repo"] == "org/repo")
            .unwrap()["exact_usd"],
        64.0
    );
    assert_eq!(
        utc["billing_headline"]["metered_cash"]["today_usd"],
        Value::Null
    );
    assert!(!utc["digest"].to_string().contains("cash-burn"));
    for key in ["by_scope", "by_harness_model"] {
        assert!(utc[key][0].get("prior_exact_usd").is_none());
        assert!(utc["window"][key][0].get("prior_exact_usd").is_some());
    }
}

#[test]
fn v2_spend_compacts_facts_without_crossing_subhour_or_utc_boundaries() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "INSERT INTO fact_step
         SELECT f.* REPLACE (concat('fixture/native/', s.id) AS step_uid,
             CAST(s.stamp AS TIMESTAMP) AS ts, left(s.stamp, 10) AS dt,
             s.tokens AS input_tokens, s.exact AS exact_usd,
             'onsager/codex/gpt-6.2-sol' AS model_key)
         FROM fact_step f CROSS JOIN (VALUES
            ('prior',   '2026-12-02 11:59:59.999', 64,  4.0),
            ('cutoff',  '2026-12-02 12:00:00.000', 512, 32.0),
            ('late',    '2026-12-02 18:29:59.999', 1024, 64.0),
            ('day',     '2026-12-02 18:30:00.000', 128, 8.0),
            ('before',  '2026-12-03 06:29:59.999', 2,   0.125),
            ('at',      '2026-12-03 06:30:00.000', 4,   0.25),
            ('after',   '2026-12-03 06:30:00.001', 8,   0.5),
            ('now',     '2026-12-03 12:00:00.000', 16,  1.0),
            ('future',  '2026-12-03 12:00:00.001', 32,  2.0)
         ) s(id, stamp, tokens, exact) WHERE f.step_uid = 'midnight';
         DELETE FROM fact_step WHERE NOT starts_with(step_uid, 'fixture/');
         DELETE FROM fact_turn;",
    )
    .unwrap();
    register_fixture_spend(&db);
    let window = Window::parse(&BTreeMap::from([("tz".into(), "+05:30".into())]), NOW_MS).unwrap();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin":"HOST"}),
        quota: None,
    };
    let request = spend_request(NOW_MS, &inputs, &Manifest::empty(), &window);
    assert_eq!(request.timeout_ms, 20_000);
    let query = run_fixture_query(&db, request);
    let request = spend_routes_request(NOW_MS, &inputs, &Manifest::empty());
    assert_eq!(request.timeout_ms, 20_000);
    let routes = run_fixture_query(&db, request);
    let route: Value = serde_json::from_str(routes.rows[0][1].as_str().unwrap()).unwrap();
    assert_eq!(route["step_count"], 3);
    let sessions = route["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0][0], "native");
    assert_eq!(sessions[0][1], "codex");
    let mut steps = sessions[0][2].as_array().unwrap().clone();
    steps.sort_unstable_by(|a, b| a[0].as_str().cmp(&b[0].as_str()));
    assert_eq!(
        steps,
        [
            json!(["after", "proxy:gpt-6.2-sol", 0.5, 8, null, null]),
            json!(["at", "proxy:gpt-6.2-sol", 0.25, 4, null, null]),
            json!(["before", "proxy:gpt-6.2-sol", 0.125, 2, null, null]),
        ]
    );

    let result = SpendResult::from_query(query).unwrap();
    let bucket = result
        .detail
        .iter()
        .find(|row| row.kind == "bucket" && row.label == "2026-12-03T12:00+05:30")
        .unwrap();
    assert_eq!(
        bucket.cost.latest_ms,
        Some(NOW_MS - 5 * 3_600_000 - 30 * 60_000 + 1)
    );
    assert_eq!(bucket.cost.calls, 2);
    assert_eq!(bucket.cost.exact_usd, Some(0.75));

    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let hours = report["hourly_attribution"].as_array().unwrap();
    assert_eq!(hours.len(), 12);
    assert_eq!(hours[11]["end"], "2026-12-03T12:00:00.000Z");
    assert_eq!(hours[11]["partial"], false);
    assert_eq!(report["totals"]["today"]["total_tokens"], 14);
    assert_eq!(report["window"]["current"]["total_tokens"], 142);
    assert_eq!(report["window"]["prior_comparable"]["total_tokens"], 64);
    assert_eq!(report["window"]["prior_comparable"]["exact_usd"], 4.0);
    assert_eq!(report["window"]["by_scope"][0]["prior_exact_usd"], 4.0);
    assert_eq!(report["window"]["by_scope"][0]["exact_usd"], 8.875);
    assert_eq!(report["window"]["buckets"][11]["total_tokens"], 2);
    assert_eq!(report["window"]["buckets"][12]["total_tokens"], 12);
    assert_eq!(report["window"]["buckets"][17]["total_tokens"], 0);
}

#[test]
fn v2_spend_declares_windows_and_ranks_elapsed_utc_hour_attribution() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "UPDATE fact_turn SET executed_model = 'gemini' WHERE turn_uid = 'managed';
         INSERT INTO fact_step
         SELECT f.* REPLACE (s.id AS step_uid, s.repo AS repo_key, s.model AS model_key,
             s.tokens AS input_tokens, s.exact AS exact_usd, s.proxy AS proxy_usd,
             s.id = 'band' AS cache_unknown, s.stamp AS ts, s.stamp::DATE::VARCHAR AS dt)
         FROM fact_step f CROSS JOIN (VALUES
             ('exact', 'org/exact', 'metered-model', 5, 10.0, NULL, TIMESTAMP '2026-12-03 06:00:00'),
             ('group', 'org/group', 'group/auto-gpt-6.1-sol', 7, NULL, 10.0, TIMESTAMP '2026-12-03 06:01:00'),
             ('auto', 'org/auto', 'onsager/auto/gpt-6.1-sol', 6, NULL, 8.0, TIMESTAMP '2026-12-03 06:02:00'),
             ('band', 'org/band', 'claude-opus-5-5', 1000000, NULL, NULL, TIMESTAMP '2026-12-03 06:03:00'),
             ('unpriced-a', 'org/a', 'unknown-model', 10, NULL, NULL, TIMESTAMP '2026-12-03 06:04:00'),
             ('unpriced-b', 'org/b', 'unknown-model', 10, NULL, NULL, TIMESTAMP '2026-12-03 06:05:00'),
             ('fallback', 'org/fallback', 'gpt-6.1-sol', 1000000, NULL, NULL, TIMESTAMP '2026-11-10 06:00:00')
         ) s(id, repo, model, tokens, exact, proxy, stamp) WHERE f.step_uid = 'midnight';",
    )
    .unwrap();
    register_fixture_spend(&db);
    let now = NOW_MS + HOUR_MS / 2;
    let window = Window::parse(&BTreeMap::from([("range".into(), "7d".into())]), now).unwrap();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin": "HOST"}),
        quota: None,
    };
    let query = run_fixture_query(
        &db,
        spend_request(now, &inputs, &Manifest::empty(), &window),
    );
    let entry = CachedSpend {
        inputs,
        started: Instant::now(),
        evaluated_ms: now,
        expiry_ms: now + 100,
        boundary_ms: now + 100,
        result: SpendResult::from_query(query).unwrap(),
        rendered: Mutex::default(),
    };
    let sample = chrono::DateTime::from_timestamp_millis(now - 1000).unwrap();
    let billing = Arc::new(analytics_magpie::Billing::default());
    let report = entry
        .render(
            &window,
            Arc::clone(&billing),
            analytics_magpie::Overlay::Applied(sample),
        )
        .unwrap();
    let as_of = "2026-12-03T12:30:00.000Z";
    assert_eq!(report["as_of"], as_of);
    assert_eq!(report["evaluated_at"], as_of);
    assert_eq!(report["generated_at_utc"], as_of);
    assert!(report["generated_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(report["served_from"], "live_query");
    assert_eq!(report["overlay_as_of"], "2026-12-03T12:29:59.000Z");
    assert!(report["overlay_reason"].is_null());
    assert_eq!(report["window"]["kind"], "calendar");
    assert_eq!(report["window"]["tz"], "UTC");
    assert_eq!(report["window"]["start"], "2026-11-27T00:00:00.000Z");
    assert_eq!(report["window"]["end"], as_of);
    assert_eq!(report["window"]["as_of"], as_of);

    let totals = &report["totals"];
    for (key, kind, start, end) in [
        ("today", "calendar", "2026-12-03T00:00:00.000Z", as_of),
        (
            "prev_7d",
            "calendar",
            "2026-11-26T00:00:00.000Z",
            "2026-12-03T00:00:00.000Z",
        ),
        ("24h", "rolling", "2026-12-02T12:30:00.000Z", as_of),
        ("7d", "rolling", "2026-11-26T12:30:00.000Z", as_of),
        ("30d", "rolling", "2026-11-03T12:30:00.000Z", as_of),
        (
            "same_time_yesterday",
            "calendar",
            "2026-12-02T00:00:00.000Z",
            "2026-12-02T12:30:00.000Z",
        ),
    ] {
        assert_eq!(
            totals[key]["window"],
            json!({"kind": kind, "tz": "UTC", "start": start, "end": end, "as_of": as_of})
        );
    }
    let today = &totals["today"];
    assert_eq!(today["verified_usd"], 1098.0);
    assert_eq!(
        today["estimate_components"],
        json!({"metered_proxy_usd": 146.0, "subscription_list_usd": 10.0})
    );
    assert_eq!(today["estimate_usd"], 156.0);
    assert_eq!(today["combined_usd"], 1254.0);
    let previous = &totals["prev_7d"];
    assert_eq!(previous["days"], 7);
    assert_eq!(previous["daily_avg"]["verified_usd"], 62.0 / 7.0);
    assert_eq!(previous["daily_avg"]["estimate_usd"], 0.0);
    assert_eq!(previous["daily_avg"]["combined_usd"], 62.0 / 7.0);
    assert_eq!(
        previous["daily_avg"]["metered_exact_plus_proxy_usd"],
        62.0 / 7.0
    );
    assert_eq!(previous["daily_avg"]["exact_plus_proxy_usd"], 62.0 / 7.0);
    assert_eq!(totals["7d"]["estimate_usd"], 156.0);
    assert_eq!(totals["30d"]["estimate_usd"], 158.0);
    let methods = &report["pricing_coverage"]["today"]["by_method"];
    assert_eq!(methods["proxy:gpt-6.1-sol"]["usd_est"], 18.0);
    assert_eq!(methods["exact"]["usd_est"], 1228.0);

    let hours = report["hourly_attribution"].as_array().unwrap();
    assert_eq!(hours.len(), 13);
    for (hour, row) in hours.iter().enumerate() {
        assert_eq!(row["bucket"], format!("2026-12-03T{hour:02}:00:00.000Z"));
        assert_eq!(row["bucket"], row["start"]);
        assert_eq!(row["partial"], hour == 12);
    }
    assert_eq!(hours[0]["verified_usd"], 64.0);
    assert_eq!(hours[1]["total_tokens"], 0);
    assert_eq!(hours[1]["top_scopes"], json!([]));
    assert_eq!(hours[12]["end"], as_of);
    assert_eq!(hours[6]["verified_usd"], 10.0);
    assert_eq!(hours[6]["estimate_usd"], 18.0);
    assert_eq!(hours[6]["unpriced_steps"], 3);
    assert_eq!(hours[6]["unpriced_tokens"], 1_000_028);
    let scopes = hours[6]["top_scopes"].as_array().unwrap();
    assert_eq!(
        scopes
            .iter()
            .map(|row| row["repo"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["org/group", "org/exact", "org/auto", "org/band", "org/a"]
    );
    assert_eq!(scopes[0]["model"], "group/auto-gpt-6.1-sol");
    assert_eq!(scopes[0]["host"], "host");
    assert_eq!(scopes[0]["thread_id"], "codex");
    assert_eq!(scopes[0]["workspace"], "/work/repo");
    assert_eq!(scopes[0]["harness"], "codex");
    assert!(scopes[3]["cache_unknown_usd_range"].is_array());

    let cached = entry
        .render(
            &window,
            billing,
            analytics_magpie::Overlay::Absent("refreshing"),
        )
        .unwrap();
    assert_eq!(cached["totals"], report["totals"]);
    assert_eq!(cached["generated_at"], report["generated_at"]);
    assert!(cached["overlay_as_of"].is_null());
    assert_eq!(cached["overlay_reason"], "refreshing");
}

#[test]
fn v2_spend_uses_daily_rollups_for_pricing_safe_detail_dates() {
    let (db, mut manifest) = projected_report_fixture();
    db.execute_batch(
        "INSERT INTO dim_price
         SELECT p.* REPLACE ('anthropic' AS provider, 'claude-opus-5-5' AS model,
             'claude-opus-5-5' AS model_alias, kind AS rate_kind, rate AS usd_per_unit)
         FROM dim_price p CROSS JOIN
             (VALUES ('input', 6.0), ('cache_read', 0.6), ('cache_write_5m', 7.5),
                     ('cache_write_1h', 12.0), ('output', 30.0)) r(kind, rate)
         WHERE p.model = 'codex-model';
         INSERT INTO fact_turn
         SELECT * REPLACE ('interior-turn' AS turn_uid, '2026-11-29' AS dt,
                           started_at - INTERVAL '4 days' AS started_at,
                           ended_at - INTERVAL '4 days' AS ended_at)
         FROM fact_turn WHERE turn_uid = 'managed';
         INSERT INTO fact_step
         SELECT f.* REPLACE (id AS step_uid, stamp AS ts, stamp::DATE::VARCHAR AS dt,
                             'claude-opus-5-5' AS model_key, 'anthropic' AS provider, 1000000 AS input_tokens)
         FROM fact_step f CROSS JOIN (VALUES
             ('cache-daily', TIMESTAMP '2026-11-29 10:00:00'),
             ('cache-exact', TIMESTAMP '2026-11-26 12:01:00'),
             ('cache-older-exact', TIMESTAMP '2026-11-03 12:01:00')
         ) d(id, stamp) WHERE f.step_uid = 'unpriced';
         INSERT INTO agg_task_usage
         SELECT a.* REPLACE (stamp::DATE::VARCHAR AS dt, stamp AS attributed_at,
                             stamp AS as_of, 'claude-opus-5-5' AS model_key, 'anthropic' AS provider,
                             1000000 AS input_tokens, 1000000 AS tokens)
         FROM agg_task_usage a CROSS JOIN (VALUES
             (TIMESTAMP '2026-11-29 10:00:00'), (TIMESTAMP '2026-11-26 12:01:00'),
             (TIMESTAMP '2026-11-03 12:01:00')
         ) d(stamp) WHERE cache_unknown AND NOT is_turn;
         INSERT INTO agg_usage_daily
         SELECT a.* REPLACE ('2026-11-29' AS dt, TIMESTAMP '2026-11-29' AS as_of,
                             'claude-opus-5-5' AS model_key, 'anthropic' AS provider,
                             1000000 AS input_tokens, 1000000 AS tokens)
         FROM agg_usage_daily a WHERE cache_unknown AND NOT is_turn;
         INSERT INTO agg_usage_daily
         SELECT '2026-11-29', is_turn, provider, model_key, model_alias, speed, service_tier, split_unknown,
                cache_unknown, true, as_of - INTERVAL '4 days', eligible_google_id, false,
                prompt_size_tokens, prompt_size_tokens, NULL, input_tokens, output_tokens, cache_read_tokens,
                cache_write_5m_tokens, cache_write_1h_tokens, web_search_requests, tokens, 1
         FROM agg_task_usage WHERE is_turn AND attributed_at = TIMESTAMP '2026-12-03 11:45:00';",
    )
    .unwrap();
    manifest.rollup_days.insert(
        "2026-11-29".into(),
        manifest.rollup_days["2026-11-19"].clone(),
    );
    assert!(has_usage_rollups(&manifest));
    assert!(!exact_spend_dates(NOW_MS, &manifest).is_empty());
    let inputs = SpendInputs {
        price_fingerprint: price_fingerprint(&manifest),
        spend_fingerprint: spend_fingerprint(&manifest),
        hosts: json!({"origin":"HOST"}),
        quota: None,
    };
    for (key, value) in [("range", "today"), ("range", "30d"), ("date", "2026-11-19")] {
        let window = Window::parse(
            &BTreeMap::from([(key.into(), value.into()), ("tz".into(), "+05:30".into())]),
            NOW_MS,
        )
        .unwrap();
        let projected = spend_request(NOW_MS, &inputs, &manifest, &window);
        assert!(projected.query.contains("FROM v_usage_daily_cost"));
        assert!(!projected.query.contains("FROM task_usage_cost"));
        assert!(
            projected.query.len() <= query::MAX_SQL_BYTES,
            "projected spend SQL is {} bytes",
            projected.query.len()
        );
        query::check_sql(&db, &projected.query).unwrap();
        let pricing_dates: Value =
            serde_json::from_str(projected.params[6].as_str().unwrap()).unwrap();
        assert_eq!(pricing_dates["outside_detail"], json!([]));
        let raw = spend_request(NOW_MS, &inputs, &Manifest::empty(), &window);
        let projected = run_fixture_query(&db, projected);
        let raw = run_fixture_query(&db, raw);
        let render = |query, manifest| {
            let mut result = SpendResult::from_query(query).unwrap();
            result.routes = spend_routes(&run_fixture_query(
                &db,
                spend_routes_request(NOW_MS, &inputs, manifest),
            ))
            .map(Arc::new);
            render_spend(
                &result,
                &window,
                NOW_MS,
                None,
                &analytics_magpie::Billing::default(),
            )
            .unwrap()
        };
        let projected = render(projected, &manifest);
        let raw = render(raw, &Manifest::empty());
        assert_eq!(
            projected["totals"]["7d"]["cache_unknown_usd_range"],
            json!([1.2, 24.0])
        );
        assert_eq!(projected["totals"]["7d"]["cache_unknown_steps"], 3);
        assert_eq!(projected["totals"]["7d"]["cache_estimated_steps"], 2);
        assert_eq!(
            projected["totals"]["7d"]["cache_estimated_tokens"],
            2_000_000
        );
        assert_eq!(
            projected["totals"]["7d"]["cache_estimated_usd"],
            1.867316884537
        );
        assert_eq!(projected["totals"]["7d"]["cache_unknown_tokens"], 2_000_512);
        assert_eq!(
            projected["totals"]["30d"]["cache_unknown_usd_range"],
            json!([1.8, 36.0])
        );
        assert_eq!(projected["totals"]["30d"]["cache_unknown_steps"], 4);
        assert_eq!(projected["totals"]["30d"]["cache_estimated_steps"], 3);
        assert_eq!(
            projected["totals"]["30d"]["cache_unknown_tokens"],
            3_000_512
        );
        assert_eq!(projected["antigravity_quota"]["burn_proxy_7d_tokens"], 36);
        for key in [
            "window",
            "totals",
            "buckets",
            "antigravity_quota",
            "by_scope",
            "by_scope_model",
            "by_route",
            "billing_headline",
        ] {
            assert_report_close(&raw[key], &projected[key], key);
        }
    }
}

fn assert_spend_sums(rows: &Value, totals: &Value, fields: &[&str]) {
    for field in fields {
        let expected = totals[field].as_f64().unwrap();
        let actual: f64 = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row[field].as_f64().unwrap())
            .sum();
        assert!(
            (expected - actual).abs() < 1e-8,
            "{field}: {actual} != {expected}"
        );
    }
}

#[test]
fn v2_spend_deduplicates_claude_provider_aliases_for_one_session() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "DELETE FROM fact_step WHERE session_uid <> 's';
         DELETE FROM fact_turn;
         UPDATE fact_step SET usage_owner = 'exclusive' WHERE session_uid = 's';
         UPDATE fact_t3_run SET native_session_id = 'shared', thread_id = 'claude-agent-thread',
             completed_at = TIMESTAMP '2026-12-03 10:00:00' WHERE run_id = 's-run';
         UPDATE dim_t3_thread SET thread_id = 'claude-agent-thread',
             workspace_root = '/work/claude-agent' WHERE thread_id = 'codex';
         INSERT INTO fact_t3_run
             SELECT * REPLACE ('claude' AS provider, 'claude-run' AS run_id,
                               'claude-thread' AS thread_id,
                               TIMESTAMP '2026-12-03 11:00:00' AS completed_at)
             FROM fact_t3_run WHERE run_id = 's-run';",
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO dim_t3_thread
         SELECT * REPLACE ('claude-thread' AS thread_id, '/work/claude' AS workspace_root)
         FROM dim_t3_thread WHERE thread_id = 'claude-agent-thread';",
    )
    .unwrap();
    register_fixture_spend(&db);

    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin": "HOST"}),
        quota: None,
    };
    let request = spend_request(NOW_MS, &inputs, &Manifest::empty(), &window);
    assert!(request.query.len() <= query::MAX_SQL_BYTES);
    let result = SpendResult::from_query(run_fixture_query(&db, request)).unwrap();
    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();

    assert_eq!(report["by_scope"].as_array().unwrap().len(), 1);
    assert_eq!(report["by_scope"][0]["thread_id"], "claude-thread");
    assert_eq!(report["totals"]["today"]["exact_usd"], 512.0);
    assert_eq!(report["totals"]["today"]["total_tokens"], 1024);
}

#[test]
fn v2_spend_breaks_out_scope_facts_and_comparisons() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "UPDATE dim_session SET repo_key = 'org/checkout' WHERE session_uid = 'c';
         UPDATE dim_session SET repo_key = 'unknown' WHERE session_uid = 'k';
         UPDATE fact_step SET repo_key = 'GitHub.com/Org/Repo' WHERE session_uid = 'c';
         UPDATE fact_step SET repo_key = 'unknown' WHERE session_uid = 'k';
         INSERT INTO dim_session
             SELECT * REPLACE ('child' AS session_uid, 'child-native' AS native_session_id)
             FROM dim_session WHERE session_uid = 'c';
         UPDATE fact_step SET session_uid = 'child' WHERE step_uid = 'proxy';
         INSERT INTO dim_t3_thread VALUES
             ('host', 'worker', 'codex', TIMESTAMP '2026-12-03', '/work/child', 'org/repo'),
             ('host', 'agy', 'codex', TIMESTAMP '2026-12-03', '/work/agy', 'org/managed'),
             ('host', 'collision', NULL, TIMESTAMP '2026-12-03', '/work/collision', 'org/other');
         INSERT INTO fact_t3_run
             SELECT * REPLACE ('worker' AS thread_id, 'child-native' AS native_session_id,
                               'worker-run' AS run_id)
             FROM fact_t3_run WHERE run_id = 'c-run';
         INSERT INTO fact_t3_run
             SELECT * REPLACE ('collision' AS thread_id, 'claude' AS provider,
                               'collision-run' AS run_id, completed_at + INTERVAL '1 hour' AS completed_at)
             FROM fact_t3_run WHERE run_id = 'c-run';",
    )
    .unwrap();
    register_fixture_spend(&db);
    let manifest = Manifest::empty();
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin": "HOST"}),
        quota: None,
    };
    let request = spend_request(NOW_MS, &inputs, &manifest, &window);
    let result = SpendResult::from_query(run_fixture_query(&db, request)).unwrap();
    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let scope_rows = report["by_scope"].as_array().unwrap();
    let codex = scope_rows
        .iter()
        .find(|row| row["thread_id"] == "codex")
        .unwrap();
    assert_report_close(
        &json!({
            "host": "host", "workspace": "/work/repo", "repo": "github.com/org/repo",
            "thread_id": "codex", "lane": null, "exact_usd": 64.0, "metered_exact_usd": 64.0,
            "metered_exact_plus_proxy_usd": 192.0, "antigravity_list_usd": 0.0,
            "exact_plus_proxy_usd": 192.0, "total_tokens": 384, "unpriced_tokens": 0,
            "priced_steps": 2, "unpriced_steps": 0, "usd_est": 192.0,
            "usd_range": null, "prev_7d_daily_avg_usd": 62.0 / 7.0,
            "cache_unknown_usd_range": null, "cache_unknown_tokens": 0, "cache_unknown_steps": 0,
        }),
        codex,
        "codex",
    );
    let agy = scope_rows
        .iter()
        .find(|row| row["thread_id"] == "codex" && row["repo"] != "github.com/org/repo")
        .unwrap();
    assert_eq!(agy["workspace"], "/work/repo");
    for rows in [
        scope_rows,
        report["window"]["by_scope"].as_array().unwrap(),
        report["by_scope_model"].as_array().unwrap(),
    ] {
        assert!(
            rows.iter()
                .all(|row| matches!(row["thread_id"].as_str(), Some("codex") | None))
        );
    }
    let standalone = scope_rows
        .iter()
        .find(|row| row["thread_id"].is_null())
        .unwrap();
    assert!(standalone["workspace"].is_null() && standalone["repo"].is_null());
    assert_eq!(standalone["unpriced_tokens"], 512);
    let calendar = report["window"]["by_scope"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["thread_id"] == "codex")
        .unwrap();
    let mut expected = codex.clone();
    expected["prior_exact_usd"] = json!(8.0);
    assert_report_close(&expected, calendar, "calendar");

    let fields = [
        "exact_usd",
        "metered_exact_usd",
        "metered_exact_plus_proxy_usd",
        "exact_plus_proxy_usd",
        "antigravity_list_usd",
        "total_tokens",
        "unpriced_tokens",
        "priced_steps",
        "unpriced_steps",
    ];
    assert_spend_sums(&report["by_scope"], &report["totals"]["today"], &fields);
    assert_spend_sums(
        &report["window"]["by_scope"],
        &report["window"]["current"],
        &fields,
    );
    assert_spend_sums(
        &report["by_scope_model"],
        &report["totals"]["today"],
        &["total_tokens", "unpriced_tokens"],
    );
    let models = report["by_scope_model"].as_array().unwrap();
    assert_report_close(
        &json!({
            "host": "host", "workspace": "/work/repo", "repo": "github.com/org/repo",
            "thread_id": "codex", "harness": "codex", "model": "codex-model", "total_tokens": 384,
            "exact_usd": 64.0, "priced_steps": 2, "unpriced_steps": 0,
            "unpriced_tokens": 0, "usd_est": 192.0, "usd_range": null,
            "cache_unknown_usd_range": null, "cache_unknown_tokens": 0, "cache_unknown_steps": 0,
        }),
        &models[0],
        "codex model",
    );
    assert_eq!(
        models
            .iter()
            .filter_map(|r| r["usd_est"].as_f64())
            .sum::<f64>(),
        194.0
    );
}

fn focused_today_report(
    evaluated_at: i64,
    as_of: i64,
    tz: &str,
    facts: &[(&str, i64, f64)],
) -> Value {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch("DELETE FROM fact_step; DELETE FROM fact_turn;")
        .unwrap();
    // Keep the fixture's full fact shape while setting only the rows relevant
    // to this report.
    if !facts.is_empty() {
        db.execute_batch("DROP VIEW v_step_cost; DROP TABLE fact_step;")
            .unwrap();
        let values = facts
            .iter()
            .map(|(id, stamp, usd)| {
                let stamp = timestamp(*stamp)
                    .unwrap()
                    .replace('T', " ")
                    .trim_end_matches('Z')
                    .to_owned();
                format!("('{id}', 'c', TIMESTAMP '{stamp}', {usd}, NULL)")
            })
            .collect::<Vec<_>>()
            .join(",");
        db.execute_batch(&format!(
            "CREATE TABLE fact_step AS SELECT id AS step_uid, session_uid, ts, CAST(ts AS DATE)::VARCHAR AS dt, 'exclusive' AS usage_owner, false AS cache_unknown, 100::BIGINT AS prompt_size_tokens, 'codex-model' AS model_key, 'org/repo' AS repo_key, 1::BIGINT AS input_tokens, 0::BIGINT AS output_tokens, 0::BIGINT AS cache_read_tokens, 0::BIGINT AS cache_write_5m_tokens, 0::BIGINT AS cache_write_1h_tokens, CAST(exact AS DOUBLE) AS exact_usd, CAST(proxy AS DOUBLE) AS proxy_usd FROM (VALUES {values}) v(id, session_uid, ts, exact, proxy);\n\
             CREATE VIEW v_step_cost AS SELECT *, false AS split_unknown, NULL::DOUBLE[] AS cache_rates, NULL::DOUBLE[] AS cache_observed_usd, true AS cache_digest_eligible, 0 AS web_search_requests FROM fact_step;"
        )).unwrap();
    }
    register_fixture_spend(&db);
    let manifest = Manifest::empty();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin":"HOST"}),
        quota: None,
    };
    let params = BTreeMap::from([("range".into(), "today".into()), ("tz".into(), tz.into())]);
    let window = Window::parse(&params, evaluated_at).unwrap();
    let clock = SpendClock {
        evaluated_at,
        as_of,
    };
    let request = spend_request_at(clock, &inputs, &manifest, &window);
    if as_of.rem_euclid(1000) != 0 {
        assert_eq!(request.params[9], json!(HOUR_MS));
    }
    let result = SpendResult::from_query(run_fixture_query(&db, request)).unwrap();
    render_spend_at(
        &result,
        &window,
        clock,
        None,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap()
}

#[test]
fn today_prior_comparison_uses_as_of_across_timezones_and_materialization_lag() {
    let instant = DateTime::parse_from_rfc3339("2026-12-07T18:30:00Z")
        .unwrap()
        .timestamp_millis();
    for (zone, prior_start, cutoff, current_start) in [
        (
            "Asia/Shanghai",
            "2026-12-06T16:00:00Z",
            "2026-12-06T18:30:00Z",
            "2026-12-07T16:00:00Z",
        ),
        (
            "America/Los_Angeles",
            "2026-12-06T08:00:00Z",
            "2026-12-06T18:30:00Z",
            "2026-12-07T08:00:00Z",
        ),
    ] {
        let start = DateTime::parse_from_rfc3339(prior_start)
            .unwrap()
            .timestamp_millis();
        let end = DateTime::parse_from_rfc3339(cutoff)
            .unwrap()
            .timestamp_millis();
        let current_start = DateTime::parse_from_rfc3339(current_start)
            .unwrap()
            .timestamp_millis();
        let report = focused_today_report(
            instant,
            instant,
            zone,
            &[
                ("before-24h", end - 1, 1.0),
                ("24h", end, 2.0),
                ("after-24h", start + DAY_MS - 1, 3.0),
                ("before-prior-start", start - 1, 4.0),
                ("midnight", current_start + 1, 5.0),
            ],
        );
        assert_eq!(report["window"]["current"]["exact_usd"], 5.0);
        assert_eq!(report["window"]["prior_comparable"]["exact_usd"], 1.0);
        assert_eq!(report["window"]["by_scope"][0]["prior_exact_usd"], 1.0);
    }

    let evaluated = DateTime::parse_from_rfc3339("2026-12-03T12:00:00Z")
        .unwrap()
        .timestamp_millis();
    let as_of = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
        .unwrap()
        .timestamp_millis();
    let report = focused_today_report(
        evaluated,
        as_of,
        "UTC",
        &[
            ("before-24h", as_of - DAY_MS - 1, 1.0),
            ("24h", as_of - DAY_MS + HOUR_MS, 2.0),
            ("after-24h", as_of - DAY_MS + 2 * HOUR_MS, 3.0),
        ],
    );
    assert_eq!(report["window"]["prior_comparable"]["exact_usd"], 1.0);
    assert_eq!(report["window"]["by_scope"][0]["prior_exact_usd"], 1.0);
}

#[test]
fn today_prior_cutoff_preserves_subsecond_compaction_and_half_open_membership() {
    let as_of = DateTime::parse_from_rfc3339("2026-12-03T12:15:30.500Z")
        .unwrap()
        .timestamp_millis();
    let report = focused_today_report(
        as_of,
        as_of,
        "UTC",
        &[
            ("before-24h", as_of - DAY_MS - 1, 1.0),
            ("24h", as_of - DAY_MS, 2.0),
        ],
    );
    assert_eq!(report["window"]["prior_comparable"]["exact_usd"], 1.0);
    assert_eq!(report["window"]["by_scope"][0]["prior_exact_usd"], 1.0);
}

#[test]
fn v2_spend_long_ranges_fit_query_limits_with_many_scopes() {
    let (db, manifest) = projected_report_fixture();
    db.execute_batch(
        "INSERT INTO agg_task_usage
         SELECT u.* REPLACE (concat('origin/codex/', native_id) AS session_uid,
                            native_id AS native_session_id, 'unknown' AS repo_key,
                            0.123456789123456 + i * 0.000000000012345 AS override_usd)
         FROM agg_task_usage u CROSS JOIN (
             SELECT concat('00000000-0000-0000-0000-', lpad(i::VARCHAR, 12, '0')) AS native_id, i
             FROM range(10050) r(i)
         ) sessions WHERE u.dt = '2026-11-20' AND NOT u.is_turn;
         INSERT INTO dim_t3_thread
         SELECT 'host', 'fixture-thread-' || i, NULL, TIMESTAMP '2026-11-20',
                '/work/repo', 'org/repo' FROM range(2500) r(i);
         INSERT INTO fact_t3_run
         SELECT 'host', 'fixture-thread-' || i, 'fixture-run-' || i, 'codex',
                concat('00000000-0000-0000-0000-', lpad(i::VARCHAR, 12, '0')),
                TIMESTAMP '2026-11-20', TIMESTAMP '2026-11-20' FROM range(2500) r(i);
         INSERT INTO fact_step
         SELECT f.* REPLACE (concat('fixture/resp_', lpad(i::VARCHAR, 50, '0')) AS step_uid)
         FROM fact_step f CROSS JOIN range(11000) r(i) WHERE f.step_uid = 'midnight';",
    )
    .unwrap();
    let inputs = SpendInputs {
        price_fingerprint: price_fingerprint(&manifest),
        spend_fingerprint: spend_fingerprint(&manifest),
        hosts: json!({"origin":"host"}),
        quota: None,
    };
    let request = spend_routes_request(NOW_MS, &inputs, &manifest);
    let byte_limit = request.max_bytes;
    let routes = run_fixture_query(&db, request);
    assert!(serde_json::to_vec(&routes).unwrap().len() < byte_limit);
    let routes: Value = serde_json::from_str(routes.rows[0][1].as_str().unwrap()).unwrap();
    assert!(routes["step_count"].as_u64().unwrap() >= 11000);
    assert!(routes["sessions"].is_array());

    for range in ["30d", "90d"] {
        let window =
            Window::parse(&BTreeMap::from([("range".into(), range.into())]), NOW_MS).unwrap();
        let request = spend_request(NOW_MS, &inputs, &manifest, &window);
        let (row_limit, byte_limit) = (request.limit, request.max_bytes);
        let query = run_fixture_query(&db, request);
        assert!(query.row_count < row_limit, "{range}");
        let bytes = serde_json::to_vec(&query).unwrap().len();
        assert!(bytes < byte_limit * 3 / 8, "{range}: {bytes} bytes");
        let result = SpendResult::from_query(query).unwrap();
        let report = render_spend(
            &result,
            &window,
            NOW_MS,
            None,
            &analytics_magpie::Billing::default(),
        )
        .unwrap();
        let scopes = report["window"]["by_scope"].as_array().unwrap();
        assert_eq!(
            scopes
                .iter()
                .filter(|row| row["thread_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("fixture-thread-")))
                .count(),
            2500
        );
        assert_spend_sums(
            &report["window"]["by_scope"],
            &report["window"]["current"],
            &["total_tokens", "exact_plus_proxy_usd"],
        );
    }
}

#[test]
fn spend_sql_compaction_preserves_comment_boundaries_and_quoted_text() {
    assert_eq!(
        compact_spend_sql(
            "SELECT /* outer /* nested */ comment */ '-- literal', -- inline\n \"/* alias */\" FROM t"
        ),
        "SELECT '-- literal',\"/* alias */\" FROM t"
    );
}

#[test]
fn v2_spend_resolves_native_workspaces_and_requires_unique_hosts_for_t3_links() {
    assert_v2_spend_native_workspaces(false);
}

#[test]
fn v2_spend_resolves_received_native_workspaces() {
    assert_v2_spend_native_workspaces(true);
}

#[test]
fn v2_spend_keeps_scope_rows_when_lane_map_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let reports = Reports::new(
        AnalyticsSettings {
            cache: Some(dir.path().join("sessions-index.json")),
            lane_map: Some(dir.path().join("missing-lane-map.json")),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    register_fixture_spend(&db);
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let mut result = SpendResult::from_query(run_fixture_query(
        &db,
        fixture_request(true, &Manifest::empty()),
    ))
    .unwrap();

    reports.resolve_spend_scopes(&Manifest::empty(), &mut result);
    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();

    let scopes = report["by_scope"].as_array().unwrap();
    assert!(!scopes.is_empty());
    assert!(scopes.iter().all(|scope| scope["lane"].is_null()));
}

fn assert_v2_spend_native_workspaces(received: bool) {
    let dir = tempfile::tempdir().unwrap();
    let reports = Reports::new(
        AnalyticsSettings {
            cache: Some(dir.path().join("sessions-index.json")),
            ..Default::default()
        },
        received.then(|| dir.path().join("receiver")),
    )
    .unwrap();
    let enrollment_id = received.then_some("machine-0000000000000001");
    let index_path = if let Some(id) = enrollment_id {
        let staged = reports.store_root.join("received-indexes").join(id);
        std::fs::create_dir_all(&staged).unwrap();
        semon_sessions::analytics_index_path(&staged.join("sessions-index.json"))
    } else {
        reports.index_path.clone()
    };
    drop(semon_sessions::analytics::initialize(&index_path, None, || false).unwrap());
    let origin = semon_sessions::read_analytics_namespace(index_path.parent().unwrap())
        .unwrap()
        .unwrap();
    let identity = semon_asi::store::OriginIdentity {
        enrollment_id: enrollment_id.map(str::to_owned),
        analytics_namespace: Some(origin.clone()),
        host_id: None,
    };
    let mut manifest = Manifest::empty();
    manifest.origin_identities.insert(origin.clone(), identity);

    let index = rusqlite::Connection::open(&index_path).unwrap();
    index.execute_batch(
        "WITH RECURSIVE sources(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM sources WHERE id < 1104)
         INSERT INTO files (file_id, path, dev, ino, size, mtime_ns, resume_at, head_sha256, tail_sha256,
                            failed, cwd, pending, tool_ids, yields, busy, links, codex_tokens, codex_tokens_by_model)
         SELECT id, printf('/fixture/%d.jsonl', id), 0, id, 0, X'', 0, X'', X'', 0,
                CASE WHEN id = 3 THEN '/work/example-b' ELSE '/work/example-a' END,
                '{}', '{}', '{}', '{}', '{}', '{}', '{}' FROM sources;
         INSERT INTO warehouse_source (source, origin, harness, logical_source, incarnation, carrier, ledger)
         SELECT file_id + 1104, 'fixture', CASE WHEN file_id = 4 THEN 'codex' ELSE 'claude' END,
                path, 1, path, '{\"offset\":0}' FROM files;
         INSERT INTO warehouse_current (path, source)
         SELECT carrier, source FROM warehouse_source;
         INSERT INTO dim_session (source, harness, native_id, continued, lineage)
         SELECT s.source, s.harness,
                CASE WHEN s.harness = 'codex' THEN 'native' ELSE printf('native-session-%024d', f.file_id) END,
                0, s.source FROM warehouse_source s JOIN files f ON f.path = s.carrier;",
    ).unwrap();
    drop(index);

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "UPDATE dim_session SET repo_key = 'github.com/onsager-ai/agent-workbench',
             native_session_id = CASE session_uid WHEN 'k' THEN 'native-session-000000000000000000000001'
                 ELSE 'native-session-000000000000000000000002' END WHERE session_uid IN ('s', 'k');
         UPDATE fact_step SET usage_owner = 'exclusive', cache_unknown = false,
             repo_key = 'github.com/onsager-ai/agent-workbench',
             exact_usd = CASE step_uid WHEN 'unpriced' THEN 2.0 ELSE 3.0 END
         WHERE step_uid IN ('shared', 'unpriced');
         INSERT INTO dim_session SELECT * REPLACE ('awb' AS session_uid,
             'native-session-000000000000000000000003' AS native_session_id) FROM dim_session WHERE session_uid = 's';
         INSERT INTO fact_step SELECT * REPLACE ('awb-step' AS step_uid, 'awb' AS session_uid, 7.0 AS exact_usd)
         FROM fact_step WHERE step_uid = 'shared';
         INSERT INTO dim_t3_thread VALUES
             ('host', 'child', 'codex', TIMESTAMP '2026-12-03', '/work/child', 'org/repo');
         UPDATE fact_t3_run SET thread_id = 'child' WHERE run_id = 'c-run';",
    ).unwrap();
    for table in ["dim_machine", "dim_session"] {
        db.execute(&format!("UPDATE {table} SET machine_key = ?"), [&origin])
            .unwrap();
    }
    register_fixture_spend(&db);

    let mut inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({(&origin): "HOST"}),
        quota: None,
    };
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let query = |inputs: &SpendInputs| {
        let request = spend_request(NOW_MS, inputs, &manifest, &window);
        assert!(serde_json::to_vec(&request).unwrap().len() < query::MAX_REQUEST_BYTES / 2);
        SpendResult::from_query(run_fixture_query(&db, request)).unwrap()
    };
    let render = |mut result: SpendResult| {
        reports.resolve_spend_scopes(&manifest, &mut result);
        render_spend(
            &result,
            &window,
            NOW_MS,
            None,
            &analytics_magpie::Billing::default(),
        )
        .unwrap()
    };
    let attributed = render(query(&inputs));
    for rows in [
        &attributed["by_scope"],
        &attributed["window"]["by_scope"],
        &attributed["by_scope_model"],
    ] {
        let rows = rows.as_array().unwrap();
        let standalone = rows
            .iter()
            .find(|row| row["workspace"] == "/work/example-a")
            .unwrap();
        assert_eq!(standalone["repo"], "github.com/onsager-ai/agent-workbench");
        assert_eq!(standalone["usd_est"], 5.0);
        assert!(standalone["thread_id"].is_null());
        assert!(
            rows.iter()
                .any(|row| { row["workspace"] == "/work/repo" && row["thread_id"] == "codex" })
        );
        assert!(!rows.iter().any(|row| row["workspace"] == "/work/child"));
    }
    for (rows, totals) in [
        (&attributed["by_scope"], &attributed["totals"]["today"]),
        (
            &attributed["by_scope_model"],
            &attributed["totals"]["today"],
        ),
        (
            &attributed["window"]["by_scope"],
            &attributed["window"]["current"],
        ),
    ] {
        assert_spend_sums(rows, totals, &["total_tokens", "unpriced_tokens"]);
    }
    for (rows, totals) in [
        (&attributed["by_scope"], &attributed["totals"]["today"]),
        (
            &attributed["window"]["by_scope"],
            &attributed["window"]["current"],
        ),
    ] {
        assert_spend_sums(rows, totals, &["exact_usd", "exact_plus_proxy_usd"]);
    }
    let point_estimates = |rows: &Value| {
        rows.as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["usd_est"].as_f64())
            .sum::<f64>()
    };
    let headline = attributed["totals"]["today"]["exact_plus_proxy_usd"]
        .as_f64()
        .unwrap();
    assert_eq!(headline, 206.0);
    assert_eq!(point_estimates(&attributed["by_scope_model"]), headline);
    assert_eq!(point_estimates(&attributed["by_scope"]), headline);

    db.execute_batch("INSERT INTO dim_machine VALUES ('duplicate-origin', 'fallback')")
        .unwrap();
    inputs.hosts["duplicate-origin"] = json!("host");
    let ambiguous = render(query(&inputs));
    for (workspace, exact) in [("/work/example-a", 5.0), ("/work/example-b", 7.0)] {
        assert!(
            ambiguous["by_scope"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["workspace"] == workspace && row["exact_usd"] == exact)
        );
    }
    assert!(
        ambiguous["by_scope"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["workspace"] != "/work/repo")
    );
    assert_eq!(ambiguous["totals"], attributed["totals"]);
}

#[test]
fn cache_bands_include_observed_components_or_leave_usage_unpriced() {
    let (db, _) = projected_report_fixture();
    for (table, predicate) in [
        ("fact_step", "step_uid = 'unpriced'"),
        ("agg_task_usage", "session_uid = 'k'"),
        ("agg_usage_daily", "cache_unknown"),
    ] {
        db.execute_batch(&format!(
            "UPDATE {table} SET model_key = 'claude-opus-5-5', model_alias = 'claude-opus-5-5',
                 input_tokens = 1000000, output_tokens = 10000, cache_read_tokens = 100000,
                 cache_write_5m_tokens = 200000, cache_write_1h_tokens = 300000,
                 web_search_requests = 2 WHERE {predicate};"
        ))
        .unwrap();
    }
    let check =
        |expected: Option<[f64; 2]>| {
            let method = if expected.is_some() {
                "range"
            } else {
                "unpriced"
            };
            for (sql, has_method) in [
            ("SELECT low, high, cache_estimated_usd, method FROM spend_usage_cost(
                '2026-12-03', '2026-12-03', ['2026-12-03'], '{}', NULL)
                WHERE cache_unknown", true),
            ("SELECT low, high, cache_estimated_usd, method FROM spend_projected_usage_cost(
                '2026-12-03', '2026-12-03', ['2026-12-03'], '{}', NULL)
                WHERE cache_unknown", true),
            ("SELECT cache_low, cache_high, cache_estimated_usd, NULL FROM task_usage_cost(
                '2026-12-03', '2026-12-03', 0, 1796299200000, ['2026-12-03'])
                WHERE cache_unknown", false),
            ("SELECT cache_low, cache_high, cache_estimated_usd, NULL FROM v_usage_daily_cost
                WHERE cache_unknown", false),
        ] {
            let (low, high, point, actual_method) = db
                .query_row(sql, [], |row| {
                    Ok((
                        row.get::<_, Option<f64>>(0)?,
                        row.get::<_, Option<f64>>(1)?,
                        row.get::<_, Option<f64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .unwrap();
            if let Some([expected_low, expected_high]) = expected {
                assert!((low.unwrap() - expected_low).abs() < 1e-12, "{sql}");
                assert!((high.unwrap() - expected_high).abs() < 1e-12, "{sql}");
            } else {
                assert_eq!((low, high), (None, None), "{sql}");
            }
            assert_eq!(point, None, "{sql}");
            assert_eq!(actual_method.as_deref(), has_method.then_some(method), "{sql}");
        }
        };
    check(None);
    db.execute_batch(
        "INSERT INTO dim_price SELECT p.* REPLACE ('claude-opus-5-5' AS model,
             'claude-opus-5-5' AS model_alias, kind AS rate_kind, rate AS usd_per_unit)
         FROM dim_price p CROSS JOIN (VALUES ('web_search_request', 0.025), ('cache_write_1h', 9)) r(kind, rate)
         WHERE p.model = 'codex-model';",
    )
    .unwrap();
    // Both ends carry the dated web and 1h write charges plus the digest
    // observed read, 5m write and output charges.
    check(Some([4.17, 12.97]));

    for (table, predicate) in [
        ("fact_step", "step_uid = 'unpriced'"),
        ("agg_task_usage", "session_uid = 'k'"),
        ("agg_usage_daily", "cache_unknown"),
    ] {
        db.execute_batch(&format!(
            "UPDATE {table} SET split_unknown = true, cache_write_5m_tokens = 500000,
                 cache_write_1h_tokens = 0 WHERE {predicate};"
        ))
        .unwrap();
    }
    // Unsplit writes span the digest 5m rate and the dated 1h rate.
    check(Some([2.97, 13.77]));

    for (table, predicate) in [
        ("fact_step", "step_uid = 'unpriced'"),
        ("agg_task_usage", "session_uid = 'k'"),
        ("agg_usage_daily", "cache_unknown"),
    ] {
        db.execute_batch(&format!(
            "UPDATE {table} SET model_key = 'gpt-6.1-sol', model_alias = 'gpt-6.1-sol',
                 web_search_requests = 0 WHERE {predicate};"
        ))
        .unwrap();
    }
    // The digest's zero GPT write entries do not price observed writes.
    check(None);
    db.execute_batch(
        "INSERT INTO dim_price SELECT p.* REPLACE ('gpt-6.1-sol' AS model,
             'gpt-6.1-sol' AS model_alias, 'cache_write_5m' AS rate_kind, 5 AS usd_per_unit)
         FROM dim_price p WHERE p.model = 'codex-model';",
    )
    .unwrap();
    // A single TTL rate cannot bound unsplit writes.
    check(None);
}

#[test]
fn web_only_cache_range_is_included_in_pricing_methods() {
    let (db, _) = projected_report_fixture();
    db.execute_batch(
        "UPDATE fact_step SET model_key = 'claude-opus-5-5', model_alias = 'claude-opus-5-5',
             split_unknown = true, input_tokens = 0, web_search_requests = 2
         WHERE step_uid = 'unpriced';
         INSERT INTO dim_price SELECT p.* REPLACE ('claude-opus-5-5' AS model,
             'claude-opus-5-5' AS model_alias, 'web_search_request' AS rate_kind, 0.025 AS usd_per_unit)
         FROM dim_price p WHERE p.model = 'codex-model';",
    )
    .unwrap();
    let manifest = Manifest::empty();
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let mut result = SpendResult::from_query(run_fixture_query(
        &db,
        spend_request(NOW_MS, &inputs, &manifest, &window),
    ))
    .unwrap();
    result.routes = spend_routes(&run_fixture_query(
        &db,
        spend_routes_request(NOW_MS, &inputs, &manifest),
    ))
    .map(Arc::new);
    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let route = report["by_route"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["route"] == "unmatched:claude")
        .unwrap();
    for (method, total) in [
        (
            &report["pricing_coverage"]["today"]["by_method"]["range"],
            &report["totals"]["today"],
        ),
        (&route["by_method"]["range"], route),
    ] {
        assert_eq!(method["tokens"], 0);
        assert_eq!(method["cache_range_only_tokens"], 0);
        assert_eq!(method["cache_range_only_steps"], 1);
        assert_eq!(
            method["cache_range_only_steps"],
            total["cache_range_only_steps"]
        );
        assert_eq!(method["cache_unknown_usd_range"], json!([0.05, 0.05]));
        assert_eq!(
            method["cache_unknown_usd_range"],
            total["cache_unknown_usd_range"]
        );
    }
}

#[test]
fn v2_spend_reconciles_cache_points_across_berlin_fall_back_hours() {
    let (db, _) = projected_report_fixture();
    db.execute_batch(
        "INSERT INTO dim_price SELECT p.* REPLACE ('claude-opus-5-5' AS model,
             'claude-opus-5-5' AS model_alias, kind AS rate_kind, rate AS usd_per_unit)
         FROM dim_price p CROSS JOIN (VALUES
             ('input', 4.0), ('cache_read', 0.2), ('cache_write_5m', 5.0), ('cache_write_1h', 8.0)
         ) r(kind, rate) WHERE p.model = 'codex-model';
         INSERT INTO fact_step SELECT f.* REPLACE (id AS step_uid,
             CAST(stamp AS TIMESTAMP) AS ts, left(stamp, 10) AS dt,
             'claude-opus-5-5' AS model_key, 'claude-opus-5-5' AS model_alias, quantity AS input_tokens)
         FROM fact_step f CROSS JOIN (VALUES
             ('local-midnight', '2026-10-24 22:15:00', 500000),
             ('first-two-am',   '2026-10-25 00:15:00', 1000000),
             ('second-two-am',  '2026-10-25 01:15:00', 2000000)
         ) v(id, stamp, quantity) WHERE f.step_uid = 'unpriced';",
    )
    .unwrap();
    let now = DateTime::parse_from_rfc3339("2026-10-25T22:30:00Z")
        .unwrap()
        .timestamp_millis();
    let params = BTreeMap::from([
        ("date".into(), "2026-10-25".into()),
        ("tz".into(), "Europe/Berlin".into()),
    ]);
    let window = Window::parse(&params, now).unwrap();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let result = SpendResult::from_query(run_fixture_query(
        &db,
        spend_request(now, &inputs, &Manifest::empty(), &window),
    ))
    .unwrap();
    let report = render_spend(
        &result,
        &window,
        now,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let hours = &report["window"]["buckets"];
    assert_eq!(hours.as_array().unwrap().len(), 25);
    for (index, label, tokens, band) in [
        (0, "2026-10-25T00:00+02:00", 500_000, json!([0.1, 4.0])),
        (2, "2026-10-25T02:00+02:00", 1_000_000, json!([0.2, 8.0])),
        (3, "2026-10-25T02:00+01:00", 2_000_000, json!([0.4, 16.0])),
    ] {
        assert_eq!(hours[index]["bucket"], label);
        assert_eq!(hours[index]["cache_estimated_steps"], 1);
        assert_eq!(hours[index]["cache_estimated_tokens"], tokens);
        assert_eq!(hours[index]["cache_unknown_usd_range"], band);
    }
    let current = &report["window"]["current"];
    assert_eq!(current["cache_estimated_steps"], 3);
    assert_eq!(current["cache_estimated_tokens"], 3_500_000);
    assert_eq!(current["cache_unknown_usd_range"], json!([0.7, 28.0]));
    assert_eq!(current["cache_estimated_usd"], 1.512388059891);
    let scoped = &report["window"]["cache_estimation"];
    let today = &report["pricing_coverage"]["today"]["cache_estimation"];
    let previous = &report["pricing_coverage"]["prev_7d"]["cache_estimation"];
    for cohorts in [scoped, today, previous] {
        assert_eq!(cohorts.as_array().unwrap().len(), 1);
        assert_eq!(cohorts[0]["donor_model"], "claude-opus-5-5");
    }
    let active_hours = json!([hours[0], hours[2], hours[3]]);
    let utc_cohorts = json!([today[0], previous[0]]);
    let fields = [
        "cache_estimated_usd",
        "cache_estimated_steps",
        "cache_estimated_tokens",
    ];
    for rows in [&active_hours, scoped, &utc_cohorts] {
        assert_spend_sums(rows, current, &fields);
    }
    for (period, cohorts, steps) in [("today", today, 2), ("prev_7d", previous, 1)] {
        let total = &report["totals"][period];
        assert_eq!(total["cache_estimated_steps"], steps);
        assert_spend_sums(cohorts, total, &fields);
    }
}

#[test]
fn v2_spend_keeps_cache_unknown_separate_in_mixed_scopes_and_buckets() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "UPDATE fact_step SET model_key = 'claude-opus-5-5', repo_key = 'org/repo',
             input_tokens = 1000000, output_tokens = 10, proxy_usd = 2.1002,
             cache_rates = [4.0, 0.2, 5.0, 8.0], cache_observed_usd = [0.0002, 0, 0, 0, 0]
         WHERE step_uid = 'unpriced';
         INSERT INTO fact_step SELECT * REPLACE ('earlier-cache' AS step_uid,
             TIMESTAMP '2026-12-03 07:00:00' AS ts)
         FROM fact_step WHERE step_uid = 'unpriced';
         INSERT INTO fact_step SELECT * REPLACE ('unpriced-cache' AS step_uid,
             'no-digest-rate' AS model_key, 37 AS input_tokens, 0 AS output_tokens, NULL AS proxy_usd,
             NULL AS cache_rates, [0, 0, 0, 0, 0] AS cache_observed_usd)
         FROM fact_step WHERE step_uid = 'unpriced';
         INSERT INTO fact_step SELECT * REPLACE ('prior-cache' AS step_uid,
             TIMESTAMP '2026-12-02 07:00:00' AS ts, '2026-12-02' AS dt)
         FROM fact_step WHERE step_uid = 'unpriced';
         DELETE FROM fact_step WHERE step_uid = 'proxy';
         UPDATE dim_session SET repo_key = 'org/repo' WHERE session_uid = 'a';
         UPDATE fact_turn SET thread_id = 'codex';
         UPDATE fact_t3_run SET native_session_id = 'kiro' WHERE run_id = 's-run';",
    )
    .unwrap();
    register_fixture_spend(&db);
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let manifest = Manifest::empty();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin":"HOST"}),
        quota: None,
    };
    let result = SpendResult::from_query(run_fixture_query(
        &db,
        spend_request(NOW_MS, &inputs, &manifest, &window),
    ))
    .unwrap();
    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let totals = &report["totals"]["today"];
    let window_totals = &report["window"]["current"];
    let band = json!([0.4004, 16.0004]);
    for cost in [
        totals,
        window_totals,
        &report["by_scope"][0],
        &report["window"]["by_scope"][0],
    ] {
        assert_eq!(cost["exact_usd"], 64.0);
        assert_eq!(cost["metered_exact_plus_proxy_usd"], 64.0);
        assert_eq!(cost["antigravity_list_usd"], 2.0);
        assert_eq!(cost["exact_plus_proxy_usd"], 66.0);
        assert_eq!(cost["cache_unknown_usd_range"], band);
        assert_eq!(cost["cache_unknown_tokens"], 2_000_057);
        assert_eq!(cost["cache_unknown_steps"], 3);
        assert_eq!(cost["cache_estimated_usd"], 0.864621748509);
        assert_eq!(cost["cache_estimated_steps"], 2);
        assert_eq!(cost["cache_estimated_tokens"], 2_000_020);
        assert_eq!(cost["cache_range_only_steps"], 0);
        assert_eq!(cost["usd_estimated"], true);
        assert!(cost["unpriced_tokens"].as_u64().unwrap() >= 37);
        if let Some(estimate) = cost.get("usd_est") {
            assert_eq!(estimate, &json!(66.0));
            assert_eq!(cost["usd_range"], band);
        }
    }
    assert_eq!(
        report["window"]["prior_comparable"]["cache_unknown_usd_range"],
        json!([0.2002, 8.0002])
    );
    assert_eq!(report["totals"]["7d"]["cache_unknown_steps"], 4);
    assert_eq!(
        report["pricing_coverage"]["today"]["unpriced_by_cause"]["cache_unknown"],
        37
    );
    let hourly = json!(
        report["buckets"]["hourly_48h"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["bucket"].as_str().unwrap().starts_with("2026-12-03"))
            .collect::<Vec<_>>()
    );
    let daily = json!(
        report["buckets"]["daily_90d"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["bucket"] == "2026-12-03")
            .collect::<Vec<_>>()
    );
    for rows in [
        &report["by_scope"],
        &report["by_scope_model"],
        &report["by_harness_model"],
        &report["window"]["by_scope"],
        &report["window"]["by_harness_model"],
        &report["window"]["buckets"],
        &hourly,
        &daily,
    ] {
        assert_spend_sums(
            rows,
            totals,
            &["cache_unknown_tokens", "cache_unknown_steps"],
        );
        for field in [
            "cache_estimated_steps",
            "cache_estimated_tokens",
            "cache_estimated_usd",
        ] {
            let sum: f64 = rows
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row[field].as_f64())
                .sum();
            assert!(
                (sum - totals[field].as_f64().unwrap()).abs() < 1e-11,
                "{field}"
            );
        }
        for edge in [0, 1] {
            let actual: f64 = rows
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["cache_unknown_usd_range"][edge].as_f64())
                .sum();
            assert!((actual - band[edge].as_f64().unwrap()).abs() < 1e-12);
        }
    }
    let clean_bucket = &report["window"]["buckets"][0];
    assert_eq!(clean_bucket["cache_unknown_steps"], 0);
    assert_eq!(clean_bucket["cache_unknown_tokens"], 0);
    assert!(clean_bucket["cache_unknown_usd_range"].is_null());
    let cache_driver = report["by_scope_model"]
        .as_array()
        .unwrap()
        .iter()
        .take(3)
        .find(|row| row["model"] == "claude-opus-5-5")
        .unwrap();
    assert!(cache_driver["usd_est"].is_null());
    let cohort = &report["window"]["cache_estimation"][0];
    assert_eq!(cohort["basis"], "direct_model");
    assert_eq!(cohort["donor_model"], "claude-opus-5-5");
    assert_eq!(cohort["historical_error"]["observed_signed_pct"], 20.7);
    assert_eq!(cohort["cache_estimated_usd"], 0.864621748509);
    assert_eq!(cache_driver["cache_unknown_usd_range"], band);
}

#[test]
fn cache_estimates_respect_the_selected_window_donor_and_exclusive_owner() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "UPDATE fact_step SET model_key = 'claude-sonnet-5-5', cache_rates = [0, 0, 0, 0],
             cache_observed_usd = [0, 0, 0, 0, 0] WHERE step_uid = 'unpriced';
         INSERT INTO fact_step SELECT * REPLACE ('other-tz' AS step_uid,
             '2026-12-02' AS dt, TIMESTAMP '2026-12-02 20:30:00' AS ts,
             'claude-opus-4-5' AS model_key, 1000000 AS input_tokens,
             [10, 0.25, 2.5, 11] AS cache_rates)
         FROM fact_step WHERE step_uid = 'unpriced';
         INSERT INTO fact_step SELECT * REPLACE ('copied' AS step_uid, 'shared' AS usage_owner)
         FROM fact_step WHERE step_uid = 'other-tz';
         INSERT INTO fact_step SELECT * REPLACE ('no-cohort' AS step_uid,
             'unknown-model' AS model_key, 41 AS input_tokens)
         FROM fact_step WHERE step_uid = 'other-tz';",
    )
    .unwrap();
    register_fixture_spend(&db);
    let window = Window::parse(
        &BTreeMap::from([("tz".into(), "Asia/Shanghai".into())]),
        NOW_MS,
    )
    .unwrap();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let result = SpendResult::from_query(run_fixture_query(
        &db,
        spend_request(NOW_MS, &inputs, &Manifest::empty(), &window),
    ))
    .unwrap();
    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    assert_eq!(report["totals"]["today"]["cache_estimated_usd"], 0.0);
    assert_eq!(report["totals"]["today"]["cache_estimated_steps"], 1);
    assert_eq!(
        report["window"]["current"]["cache_estimated_usd"],
        0.358921755007
    );
    assert_eq!(report["window"]["current"]["cache_estimated_steps"], 2);
    assert_eq!(report["window"]["current"]["cache_range_only_steps"], 1);
    assert_eq!(report["window"]["current"]["cache_unknown_steps"], 3);
    let cohorts = report["window"]["cache_estimation"].as_array().unwrap();
    assert_eq!(cohorts.len(), 2);
    let opus = &cohorts[0];
    assert_eq!(opus["model"], "claude-opus-4-5");
    assert_eq!(opus["donor_model"], "claude-opus-5-5");
    assert_eq!(opus["basis"], "same_family");
    assert!(opus.get("historical_error").is_none());
    assert_eq!(opus["cache_unknown_usd_range"], json!([0.25, 11.0]));
    assert_eq!(
        report["pricing_coverage"]["today"]["cache_estimation"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn v2_billing_reports_a_pure_cache_unknown_route_as_a_band() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "UPDATE fact_step SET model_key = 'claude-opus-5-5', input_tokens = 1000000,
             output_tokens = 10, proxy_usd = 2.1002 WHERE step_uid = 'unpriced'",
    )
    .unwrap();
    register_fixture_spend(&db);
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let manifest = Manifest::empty();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: json!({"origin":"HOST"}),
        quota: None,
    };
    let call = |provider, access, native_session, response_id| {
        analytics_magpie::Call::parse(&json!({
            "t": "2026-12-03T00:00:00Z", "provider": provider, "access": access,
            "native_session": native_session, "response_id": response_id, "cost": 1000.0
        }))
        .unwrap()
    };
    let billing = analytics_magpie::Billing {
        today: Some(vec![
            call("openrouter", "api", "native", "midnight"),
            call("kiro", "subscription", "kiro", "unpriced"),
            call("typesafe", "api", "native", "proxy"),
        ]),
        openrouter_week: Some(analytics_magpie::OpenRouterWeek {
            daily: 2.0,
            observed: true,
        }),
        quota: Vec::new(),
    };
    let query = run_fixture_query(&db, spend_request(NOW_MS, &inputs, &manifest, &window));
    let mut result = SpendResult::from_query(query).unwrap();
    result.routes = spend_routes(&run_fixture_query(
        &db,
        spend_routes_request(NOW_MS, &inputs, &manifest),
    ))
    .map(Arc::new);
    let mut cold = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let routes = spend_routes(&run_fixture_query(
        &db,
        spend_routes_request(NOW_MS, &inputs, &manifest),
    ))
    .unwrap();
    let mut routes = analytics_spend::RouteInputs::new(routes);
    routes.summarize(&result.detail);
    let routes: analytics_spend::RouteInputs =
        serde_json::from_value(serde_json::to_value(routes).unwrap()).unwrap();
    let before = cold.clone();
    let mut billing = billing;
    billing.quota = vec![json!({"label": "Fixture quota", "summary": "75% remaining"})];
    routes.apply(&mut cold, &billing);
    let report = render_spend(&result, &window, NOW_MS, None, &billing).unwrap();
    assert_eq!(cold, report);
    for path in [
        "/by_route",
        "/billing_headline/metered_cash",
        "/quota_headroom",
        "/digest/markdown_lines",
    ] {
        assert_ne!(before.pointer(path), report.pointer(path), "{path}");
    }

    assert_eq!(
        report["billing_headline"]["metered_cash"]["today_usd"],
        64.0
    );
    assert_eq!(
        report["pricing_coverage"]["today"]["range_tokens"],
        1_000_010
    );
    let kiro = &report["digest"]["kiro_range"];
    assert_eq!(kiro["today_usd_range"], json!([0.2002, 8.0002]));
    let kiro_model = report["by_scope_model"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == "claude-opus-5-5")
        .unwrap();
    assert_eq!(kiro_model["usd_range"], json!([0.2002, 8.0002]));
    assert!(kiro_model["usd_est"].is_null());
    assert_eq!(kiro["excluded_from_ratio"], true);
    assert!(
        report["billing_headline"]["subscription_list_equivalent"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["route"] != "kiro")
    );
    let band = json!([0.2002, 8.0002]);
    for rows in [&report["by_scope"], &report["by_harness_model"]] {
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["cache_unknown_steps"] == 1)
            .unwrap();
        assert_eq!(row["exact_usd"], 0.0);
        assert_eq!(row["metered_exact_plus_proxy_usd"], 0.0);
        assert_eq!(row["exact_plus_proxy_usd"], 0.0);
        assert!(row["usd_est"].is_null());
        assert_eq!(row["usd_range"], band);
        assert_eq!(row["cache_unknown_usd_range"], band);
        assert_eq!(row["cache_unknown_tokens"], 1_000_010);
    }
    let route = report["by_route"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["route"] == "magpie:kiro")
        .unwrap();
    assert!(route["usd_est"].is_null());
    assert_eq!(route["usd_range"], band);
    assert_eq!(route["cache_unknown_usd_range"], band);
    assert_eq!(route["cache_unknown_steps"], 1);
    assert!(route.get("cache_estimated_usd").is_none());
    assert_eq!(route["cache_range_only_steps"], 1);
    assert_eq!(route["cache_range_only_tokens"], 1_000_010);
    assert_eq!(route["cache_unknown_tokens"], 1_000_010);
    let markdown = report["digest"]["markdown_lines"].as_array().unwrap();
    assert!(markdown.iter().any(|line| {
        line.as_str()
            .unwrap()
            .starts_with("Estimated (cache split from backtest): today unavailable")
    }));
    assert!(
        !markdown
            .iter()
            .any(|line| line.as_str().unwrap().contains("$2.10"))
    );
    assert!(!report["by_route"].to_string().contains("typesafe"));

    let mut missing = billing;
    missing
        .today
        .as_mut()
        .unwrap()
        .push(call("grok", "api", "unknown", "not-observed"));
    let unavailable = render_spend(&result, &window, NOW_MS, None, &missing).unwrap();
    assert!(unavailable["billing_headline"]["metered_cash"]["today_usd"].is_null());
    assert_eq!(
        unavailable["digest"]["eod_note"],
        report["digest"]["eod_note"]
    );
}

fn load_cached_spend(
    cache: &Mutex<SpendCache>,
    lookup: SpendLookup<'_>,
    clock: impl FnOnce() -> Result<i64, Value>,
    query: impl FnOnce() -> Result<SpendResult, ReportError>,
) -> Result<Arc<CachedSpend>, ReportError> {
    let mut cached = None;
    SpendCache::load(
        cache,
        lookup,
        SpendTiming::new(Instant::now(), 0),
        clock,
        |_| query(),
        |entry, _| {
            cached = Some(entry);
            Ok(Value::Null)
        },
    )?;
    Ok(cached.unwrap())
}

fn spend_cache_manifest() -> Manifest {
    let mut manifest = Manifest::empty();
    manifest.generation = 1;
    manifest.global_files = [
        "fact_t3_run",
        "dim_machine",
        "fact_t3_wait",
        "fact_label",
        "agg_task_usage",
        "dim_price",
        "dim_price_override",
    ]
    .into_iter()
    .map(|table| FileEntry {
        table: table.into(),
        path: format!("{table}/g1.parquet"),
        level: 0,
        generation: 1,
        min_row_gen: 1,
        max_row_gen: 1,
        rows: 1,
        bytes: 1,
        memory: 1,
        dead: None,
    })
    .collect();
    manifest
}

fn spend_cache_inputs(manifest: &Manifest) -> SpendInputs {
    SpendInputs {
        price_fingerprint: price_fingerprint(manifest),
        spend_fingerprint: spend_fingerprint(manifest),
        hosts: Value::Null,
        quota: None,
    }
}

fn load_spend_snapshot(
    cache: &Mutex<SpendCache>,
    lookup: SpendLookup<'_>,
    query: impl FnOnce() -> u64,
) -> SpendResponse {
    SpendCache::load(
        cache,
        lookup,
        SpendTiming::new(Instant::now(), 0),
        || Ok(lookup.now),
        |_| Ok(SpendResult::from_query(snapshot_result(query(), false)).unwrap()),
        |entry, _| {
            let report = json!(entry.result.query.snapshot);
            *entry.rendered.lock().unwrap() = Some((Arc::default(), report.clone()));
            Ok(report)
        },
    )
}

#[test]
fn task_usage_publication_changes_spend_fingerprint() {
    let mut manifest = spend_cache_manifest();
    let initial = spend_fingerprint(&manifest);
    let file = manifest
        .global_files
        .iter_mut()
        .find(|file| file.table == "agg_task_usage")
        .unwrap();
    file.generation += 1;
    assert_ne!(spend_fingerprint(&manifest), initial);
}

#[test]
fn price_publications_refresh_spend_in_the_foreground() {
    let manifest = spend_cache_manifest();
    let inputs = spend_cache_inputs(&manifest);
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let initial = SpendLookup {
        window: &window,
        inputs: &inputs,
        now: NOW_MS,
        default: true,
    };

    for table in [None, Some("dim_price"), Some("dim_price_override")] {
        let cache = Arc::new(Mutex::new(SpendCache::default()));
        assert_eq!(load_spend_snapshot(&cache, initial, || 1), Ok(json!("1")));
        let mut published = manifest.clone();
        published.generation = 2;
        if let Some(table) = table {
            let file = published
                .global_files
                .iter_mut()
                .find(|file| file.table == table)
                .unwrap();
            file.generation = 2;
        } else {
            published.active_price_version = Some("version-2".into());
        }
        let updated = spend_cache_inputs(&published);
        assert_ne!(updated.price_fingerprint, inputs.price_fingerprint);
        assert_eq!(updated.spend_fingerprint, inputs.spend_fingerprint);
        let lookup = SpendLookup {
            inputs: &updated,
            now: NOW_MS + 1,
            ..initial
        };
        assert!(SpendCache::lookup(&cache, lookup).unwrap().is_none());

        published.global_files[0].generation = 2;
        let both_changed = spend_cache_inputs(&published);
        assert_ne!(both_changed.spend_fingerprint, inputs.spend_fingerprint);
        assert!(
            SpendCache::lookup(
                &cache,
                SpendLookup {
                    inputs: &both_changed,
                    ..lookup
                }
            )
            .unwrap()
            .is_none()
        );

        assert_eq!(
            load_spend_snapshot(&cache, lookup, || published.generation),
            Ok(json!("2"))
        );
        assert!(!cache.lock().unwrap().bg_refresh_in_flight);
    }
}

#[test]
fn non_spend_publications_reuse_spend_and_routes_without_queries() {
    let mut manifest = spend_cache_manifest();
    let inputs = spend_cache_inputs(&manifest);
    let now = NOW_MS;
    let window = Window::parse(&BTreeMap::new(), now).unwrap();
    let lookup = SpendLookup {
        window: &window,
        inputs: &inputs,
        now,
        default: true,
    };
    let cache = Arc::new(Mutex::new(SpendCache::default()));
    assert_eq!(
        load_spend_snapshot(&cache, lookup, || manifest.generation),
        Ok(json!("1"))
    );
    let routes = SpendCache::load_routes(
        &cache,
        &inputs,
        now,
        || Ok(now),
        || Ok(serde_json::from_value(json!({"sessions": null, "step_count": 0})).unwrap()),
    )
    .unwrap();

    for table in ["fact_t3_wait", "fact_label"] {
        manifest.generation += 1;
        let file = manifest
            .global_files
            .iter_mut()
            .find(|file| file.table == table)
            .unwrap();
        file.generation = manifest.generation;
        file.path = format!("{table}/g{}.parquet", manifest.generation);
        manifest.global_files.reverse();
        let updated = spend_cache_inputs(&manifest);
        assert_eq!(updated.spend_fingerprint, inputs.spend_fingerprint);
        assert_eq!(updated.price_fingerprint, inputs.price_fingerprint);
        let lookup = SpendLookup {
            inputs: &updated,
            now: now + 1,
            ..lookup
        };
        assert!(matches!(
            SpendCache::lookup(&cache, lookup).unwrap(),
            Some(SpendHit::Fresh(_))
        ));
        assert_eq!(
            load_spend_snapshot(&cache, lookup, || panic!("queried spend on cache hit")),
            Ok(json!("1"))
        );
        let hit = SpendCache::load_routes(
            &cache,
            &updated,
            lookup.now,
            || panic!("evaluated clock on route cache hit"),
            || panic!("queried routes on cache hit"),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&routes, &hit));
    }
}

#[test]
fn spend_serves_recent_stale_windows_during_one_background_refresh() {
    use std::sync::mpsc;

    let mut manifest = spend_cache_manifest();
    let inputs = spend_cache_inputs(&manifest);
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let week = Window::parse(&BTreeMap::from([("range".into(), "7d".into())]), NOW_MS).unwrap();
    let cache = Arc::new(Mutex::new(SpendCache::default()));
    let initial = SpendLookup {
        window: &window,
        inputs: &inputs,
        now: NOW_MS,
        default: true,
    };
    for lookup in [
        initial,
        SpendLookup {
            window: &week,
            default: false,
            ..initial
        },
    ] {
        assert_eq!(load_spend_snapshot(&cache, lookup, || 1), Ok(json!("1")));
    }

    manifest.generation = 2;
    manifest.global_files[0].generation = 2;
    let updated = spend_cache_inputs(&manifest);
    assert_ne!(updated.spend_fingerprint, inputs.spend_fingerprint);
    let lookup = SpendLookup {
        inputs: &updated,
        now: NOW_MS + SPEND_STALE_MAX_MS,
        ..initial
    };
    let Some(SpendHit::Stale(stale, Some(refresh))) = SpendCache::lookup(&cache, lookup).unwrap()
    else {
        panic!("expected a stale hit with a refresh");
    };
    let (entered, waiting) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let worker = {
        let cache = Arc::clone(&cache);
        let (window, updated) = (window.clone(), updated.clone());
        refresh
            .spawn(move || {
                let lookup = SpendLookup {
                    window: &window,
                    inputs: &updated,
                    now: NOW_MS + SPEND_STALE_MAX_MS,
                    default: true,
                };
                assert_eq!(
                    load_spend_snapshot(&cache, lookup, || {
                        entered.send(()).unwrap();
                        paused.recv_timeout(Duration::from_secs(5)).unwrap();
                        2
                    }),
                    Ok(json!("2"))
                );
            })
            .unwrap()
    };
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(stale.stale_response(), Ok(json!("1")));
    for lookup in [
        lookup,
        SpendLookup {
            window: &week,
            default: false,
            ..lookup
        },
    ] {
        let Some(SpendHit::Stale(stale, None)) = SpendCache::lookup(&cache, lookup).unwrap() else {
            panic!("expected a stale hit while the refresh was running");
        };
        assert_eq!(stale.stale_response(), Ok(json!("1")));
    }
    resume.send(()).unwrap();
    worker.join().unwrap();
    assert!(!cache.lock().unwrap().bg_refresh_in_flight);
    let Some(SpendHit::Fresh(fresh)) = SpendCache::lookup(&cache, lookup).unwrap() else {
        panic!("expected the refreshed response");
    };
    assert_eq!(fresh.stale_response(), Ok(json!("2")));
}

#[test]
fn spend_loads_in_foreground_without_a_compatible_recent_entry() {
    let mut manifest = spend_cache_manifest();
    let date = date_key(NOW_MS);
    manifest.partitions.insert(
        date.clone(),
        PartitionRef {
            partition_version: 1,
            live_map: String::new(),
            manifest_path: String::new(),
        },
    );
    let inputs = spend_cache_inputs(&manifest);
    manifest
        .partitions
        .get_mut(&date)
        .unwrap()
        .partition_version = 2;
    let updated = spend_cache_inputs(&manifest);
    assert_ne!(updated.spend_fingerprint, inputs.spend_fingerprint);
    let params = BTreeMap::new();
    let window = Window::parse(&params, NOW_MS).unwrap();
    let week = Window::parse(&BTreeMap::from([("range".into(), "7d".into())]), NOW_MS).unwrap();
    let lookup = SpendLookup {
        window: &window,
        inputs: &updated,
        now: NOW_MS + 1,
        default: true,
    };
    let host = SpendInputs {
        hosts: json!({"fixture-origin": "fixture-host"}),
        ..updated.clone()
    };
    let quota = SpendInputs {
        quota: Some(json!({})),
        ..updated.clone()
    };
    let edge = lookup.boundary_ms();
    let cases = [
        (None, lookup),
        (
            Some(NOW_MS),
            SpendLookup {
                now: NOW_MS + SPEND_STALE_MAX_MS + 1,
                ..lookup
            },
        ),
        (
            Some(edge - 1),
            SpendLookup {
                now: edge,
                ..lookup
            },
        ),
        (
            Some(NOW_MS),
            SpendLookup {
                window: &week,
                default: false,
                ..lookup
            },
        ),
        (
            Some(NOW_MS),
            SpendLookup {
                inputs: &host,
                ..lookup
            },
        ),
        (
            Some(NOW_MS),
            SpendLookup {
                inputs: &quota,
                ..lookup
            },
        ),
    ];
    for (cached_at, lookup) in cases {
        let cache = Arc::new(Mutex::new(SpendCache::default()));
        if let Some(now) = cached_at {
            let prior = SpendLookup {
                window: &window,
                inputs: &inputs,
                now,
                default: true,
            };
            assert_eq!(load_spend_snapshot(&cache, prior, || 1), Ok(json!("1")));
        }
        assert!(SpendCache::lookup(&cache, lookup).unwrap().is_none());
        let requester = thread::current().id();
        let response = load_spend_snapshot(&cache, lookup, || {
            assert_eq!(thread::current().id(), requester);
            2
        });
        assert_eq!(response, Ok(json!("2")));
        assert!(!cache.lock().unwrap().bg_refresh_in_flight);
    }
}

#[test]
fn spend_does_not_cache_a_failed_render() {
    let cache = Mutex::new(SpendCache::default());
    let inputs = spend_cache_inputs(&spend_cache_manifest());
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let lookup = SpendLookup {
        window: &window,
        inputs: &inputs,
        now: NOW_MS,
        default: true,
    };
    let error = unavailable("report");
    assert_eq!(
        SpendCache::load(
            &cache,
            lookup,
            SpendTiming::new(Instant::now(), 0),
            || Ok(NOW_MS),
            |_| Ok(SpendResult::from_query(snapshot_result(1, false)).unwrap()),
            |_, _| Err(error.clone().into()),
        ),
        Err(error.into())
    );
    assert!(cache.lock().unwrap().default.is_none());
    assert_eq!(load_spend_snapshot(&cache, lookup, || 2), Ok(json!("2")));
}

#[test]
fn refreshing_an_explicit_spend_window_replaces_its_prior_snapshot() {
    let mut inputs = spend_cache_inputs(&spend_cache_manifest());
    let today = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let week = Window::parse(&BTreeMap::from([("range".into(), "7d".into())]), NOW_MS).unwrap();
    let cache = Mutex::new(SpendCache::default());
    assert_eq!(
        load_spend_snapshot(
            &cache,
            SpendLookup {
                window: &today,
                inputs: &inputs,
                now: NOW_MS,
                default: false,
            },
            || 1
        ),
        Ok(json!("1"))
    );

    for generation in 1..=17 {
        assert_eq!(
            load_spend_snapshot(
                &cache,
                SpendLookup {
                    window: &week,
                    inputs: &inputs,
                    now: NOW_MS,
                    default: false,
                },
                || generation,
            ),
            Ok(json!(generation.to_string()))
        );
        inputs.spend_fingerprint += 1;
    }

    let cache = cache.lock().unwrap();
    assert_eq!(cache.windows.len(), 2);
    assert_eq!(cache.windows.front().unwrap().0, today);
}

#[test]
fn spend_routes_reuse_across_windows_and_refresh_on_snapshot_and_time_changes() {
    use std::cell::Cell;

    let cache = Mutex::new(SpendCache::default());
    let mut inputs = SpendInputs {
        price_fingerprint: 7,
        spend_fingerprint: 7,
        hosts: json!({"origin": "host"}),
        quota: None,
    };
    let count = Cell::new(0);
    let load = |range: &str, now, inputs: &SpendInputs| {
        let params = BTreeMap::from([("range".to_owned(), range.to_owned())]);
        let window = Window::parse(&params, now).unwrap();
        load_cached_spend(
            &cache,
            SpendLookup {
                window: &window,
                inputs,
                now,
                default: false,
            },
            || Ok(now),
            || {
                let payload = SpendCache::load_routes(
                    &cache,
                    inputs,
                    now,
                    || Ok(now),
                    || {
                        count.set(count.get() + 1);
                        Ok(
                            serde_json::from_value(json!({"sessions": null, "step_count": 0}))
                                .unwrap(),
                        )
                    },
                )?;
                let mut result = SpendResult::from_query(QueryResult {
                    snapshot: "7".into(),
                    asi_schema_version: 11,
                    columns: vec![],
                    row_count: 0,
                    rows: vec![],
                    truncated: false,
                    elapsed_ms: 0,
                    data_notice: query::DATA_NOTICE.into(),
                })
                .unwrap();
                result.routes = Some(payload);
                Ok(result)
            },
        )
        .unwrap()
    };

    let now = NOW_MS + 12 * HOUR_MS - 1000;
    let today = load("today", now, &inputs);
    let week = load("7d", now, &inputs);
    assert!(Arc::ptr_eq(
        today.result.routes.as_ref().unwrap(),
        week.result.routes.as_ref().unwrap()
    ));
    assert_eq!(count.get(), 1);

    inputs.hosts = json!({"origin": "other-host"});
    load("30d", now, &inputs);
    assert_eq!(count.get(), 2);
    inputs.spend_fingerprint += 1;
    load("30d", now, &inputs);
    assert_eq!(count.get(), 3);
    inputs.price_fingerprint += 1;
    load("30d", now, &inputs);
    assert_eq!(count.get(), 4);
    load("90d", now + 1_000, &inputs);
    assert_eq!(count.get(), 5);
    load("today", now + 1_000 + SPEND_REUSE_MS, &inputs);
    assert_eq!(count.get(), 6);
}

#[test]
fn spend_routes_remove_flights_and_recover_after_panics_and_errors() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let cache = Mutex::new(SpendCache::default());
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let load = |clock: fn() -> Result<i64, Value>,
                query: fn() -> Result<analytics_spend::RoutePayload, ReportError>| {
        SpendCache::load_routes(&cache, &inputs, NOW_MS, clock, query)
    };
    let clock = || Ok(NOW_MS);
    let query = || Ok(serde_json::from_value(json!({"sessions": null, "step_count": 0})).unwrap());

    assert!(catch_unwind(AssertUnwindSafe(|| load(clock, || panic!("query")))).is_err());
    assert!(cache.lock().unwrap().route_flights.is_empty());
    assert!(catch_unwind(AssertUnwindSafe(|| load(|| panic!("clock"), query))).is_err());
    assert!(cache.lock().unwrap().route_flights.is_empty());
    assert_eq!(
        load(clock, || Err(json!("query").into())).err(),
        Some(json!("query").into())
    );
    assert!(cache.lock().unwrap().route_flights.is_empty());
    assert_eq!(
        load(|| Err(json!("clock")), query).err(),
        Some(json!("clock").into())
    );
    assert!(cache.lock().unwrap().route_flights.is_empty());

    let entry = load(clock, query).unwrap();
    let hit = load(
        || panic!("clock on cache hit"),
        || panic!("query on cache hit"),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&entry, &hit));
    assert!(cache.lock().unwrap().route_flights.is_empty());
}

fn wait_for_spend_waiters(cache: &Mutex<SpendCache>, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cache
        .lock()
        .unwrap()
        .flights
        .first()
        .is_some_and(|flight| flight.waiters.load(Ordering::Relaxed) == count)
    {
        assert!(
            Instant::now() < deadline,
            "callers did not join the spend flight"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn parameterized_spend_responses_coalesce_and_reuse_from_completion() {
    let cache = Mutex::new(SpendCache::default());
    let inputs = SpendInputs {
        price_fingerprint: 7,
        spend_fingerprint: 7,
        hosts: Value::Null,
        quota: None,
    };
    let params = BTreeMap::from([("range".to_owned(), "7d".to_owned())]);
    let window = Window::parse(&params, NOW_MS).unwrap();
    let count = AtomicUsize::new(0);
    let renders = AtomicUsize::new(0);
    let callers_count = 8;
    let barrier = Barrier::new(callers_count);
    let completed = NOW_MS + 4_000;
    let query = || {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(SpendResult::from_query(QueryResult {
            snapshot: "7".to_owned(),
            asi_schema_version: 11,
            columns: vec![],
            row_count: 1,
            rows: vec![vec![json!("watermark"), json!((NOW_MS + 500).to_string())]],
            truncated: false,
            elapsed_ms: 0,
            data_notice: query::DATA_NOTICE.into(),
        })
        .unwrap())
    };
    thread::scope(|scope| {
        let mut callers = Vec::new();
        for _ in 0..callers_count {
            callers.push(scope.spawn(|| {
                barrier.wait();
                SpendCache::load(
                    &cache,
                    SpendLookup {
                        window: &window,
                        inputs: &inputs,
                        now: NOW_MS,
                        default: false,
                    },
                    SpendTiming::new(Instant::now(), 0),
                    || Ok(completed),
                    |_| query(),
                    |entry, _| {
                        renders.fetch_add(1, Ordering::SeqCst);
                        wait_for_spend_waiters(&cache, callers_count - 1);
                        Ok(json!({"snapshot": entry.result.query.snapshot}))
                    },
                )
                .unwrap()
            }));
        }
        for caller in callers {
            assert_eq!(caller.join().unwrap(), json!({"snapshot": "7"}));
        }
    });
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(renders.load(Ordering::SeqCst), 1);
    let entry = Arc::clone(&cache.lock().unwrap().windows[0].1);
    let load = |inputs: &SpendInputs, now| {
        load_cached_spend(
            &cache,
            SpendLookup {
                window: &window,
                inputs,
                now,
                default: false,
            },
            || Ok(now),
            query,
        )
        .unwrap()
    };
    let expiry = completed + SPEND_REUSE_MS;
    assert!(Arc::ptr_eq(&entry, &load(&inputs, expiry - 1)));
    let changed = SpendInputs {
        spend_fingerprint: 8,
        ..inputs.clone()
    };
    assert!(!Arc::ptr_eq(&entry, &load(&changed, expiry - 1)));
    assert!(!Arc::ptr_eq(&entry, &load(&inputs, expiry)));
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[test]
fn spend_flight_shares_errors_and_wakes_waiters_if_the_leader_panics() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let cache = Mutex::new(SpendCache::default());
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let callers_count = 4;
    for panics in [false, true] {
        let count = AtomicUsize::new(0);
        let barrier = Barrier::new(callers_count);
        let expected = unavailable(if panics { "report" } else { "store_busy" });
        let call = || {
            barrier.wait();
            catch_unwind(AssertUnwindSafe(|| {
                SpendCache::load(
                    &cache,
                    SpendLookup {
                        window: &window,
                        inputs: &inputs,
                        now: NOW_MS,
                        default: true,
                    },
                    SpendTiming::new(Instant::now(), 0),
                    || panic!("clock after a failed query"),
                    |_| {
                        count.fetch_add(1, Ordering::SeqCst);
                        wait_for_spend_waiters(&cache, callers_count - 1);
                        assert!(!panics, "leader panicked");
                        Err(expected.clone().into())
                    },
                    |_, _| panic!("render after a failed query"),
                )
            }))
        };
        let unwound = thread::scope(|scope| {
            let callers: Vec<_> = (0..callers_count).map(|_| scope.spawn(call)).collect();
            let mut unwound = 0;
            for caller in callers {
                match caller.join().unwrap() {
                    Ok(response) => assert_eq!(response, Err(expected.clone().into())),
                    Err(_) => unwound += 1,
                }
            }
            unwound
        });
        assert_eq!(unwound, usize::from(panics));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(cache.lock().unwrap().flights.is_empty());
    }
}

#[test]
fn spend_cache_removes_a_flight_when_query_or_clock_panics() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let cache = Mutex::new(SpendCache::default());
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let window = Window::parse(&BTreeMap::new(), NOW_MS).unwrap();
    let load = |clock: fn() -> Result<i64, Value>,
                query: fn() -> Result<SpendResult, ReportError>| {
        load_cached_spend(
            &cache,
            SpendLookup {
                window: &window,
                inputs: &inputs,
                now: NOW_MS,
                default: true,
            },
            clock,
            query,
        )
    };
    let query = || {
        Ok(SpendResult::from_query(QueryResult {
            snapshot: "1".into(),
            asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
            columns: vec![],
            row_count: 0,
            rows: vec![],
            truncated: false,
            elapsed_ms: 0,
            data_notice: String::new(),
        })
        .unwrap())
    };

    assert!(catch_unwind(AssertUnwindSafe(|| load(|| Ok(NOW_MS), || panic!("query")))).is_err());
    assert!(cache.lock().unwrap().flights.is_empty());
    assert!(catch_unwind(AssertUnwindSafe(|| load(|| panic!("clock"), query))).is_err());
    assert!(cache.lock().unwrap().flights.is_empty());

    let entry = load(|| Ok(NOW_MS), query).unwrap();
    let hit = load(
        || panic!("clock on cache hit"),
        || panic!("query on cache hit"),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&entry, &hit));
    assert!(cache.lock().unwrap().flights.is_empty());
}

#[test]
fn spend_cache_expires_at_calendar_and_quota_edges() {
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let quota_edge = NOW_MS + 15_000;
    let observed = chrono::DateTime::from_timestamp_millis(quota_edge - HOUR_MS - 1).unwrap();
    let with_quota = SpendInputs {
        quota: Some(json!({"fetched_at_utc": observed.to_rfc3339()})),
        ..inputs.clone()
    };
    let query = || {
        Ok(SpendResult::from_query(QueryResult {
            snapshot: "1".into(),
            asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
            columns: vec![],
            row_count: 0,
            rows: vec![],
            truncated: false,
            elapsed_ms: 0,
            data_notice: String::new(),
        })
        .unwrap())
    };
    let empty = BTreeMap::new();
    let offset_hour = BTreeMap::from([("tz".into(), "+05:30".into())]);
    for (params, inputs, edge) in [
        (&empty, &inputs, NOW_MS + HOUR_MS),
        (&offset_hour, &inputs, NOW_MS + HOUR_MS / 2),
        (&empty, &with_quota, quota_edge),
    ] {
        let cache = Mutex::new(SpendCache::default());
        let load = |now, completed| {
            load_cached_spend(
                &cache,
                SpendLookup {
                    window: &Window::parse(params, now).unwrap(),
                    inputs,
                    now,
                    default: params.is_empty(),
                },
                || Ok(completed),
                query,
            )
            .unwrap()
        };
        let entry = load(edge - 5_000, edge - 1_000);
        assert_eq!(entry.expiry_ms, edge);
        assert!(Arc::ptr_eq(&entry, &load(edge - 1, edge - 1)));
        assert!(!Arc::ptr_eq(&entry, &load(edge, edge)));
        let crossed = load(edge + HOUR_MS - 1, edge + HOUR_MS);
        if inputs.quota.is_none() {
            assert!(!Arc::ptr_eq(
                &crossed,
                &load(edge + HOUR_MS, edge + HOUR_MS)
            ));
        }
    }
}

#[test]
fn parameterized_spend_cache_keeps_recently_used_windows() {
    let mut cache = SpendCache::default();
    let inputs = SpendInputs {
        price_fingerprint: 1,
        spend_fingerprint: 1,
        hosts: Value::Null,
        quota: None,
    };
    let entry = Arc::new(CachedSpend {
        inputs: inputs.clone(),
        started: Instant::now(),
        evaluated_ms: NOW_MS,
        expiry_ms: NOW_MS + 10,
        boundary_ms: NOW_MS + 10,
        result: SpendResult::from_query(QueryResult {
            asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
            snapshot: "1".into(),
            columns: vec![],
            row_count: 0,
            rows: vec![],
            truncated: false,
            elapsed_ms: 0,
            data_notice: String::new(),
        })
        .unwrap(),
        rendered: Mutex::default(),
    });
    let window = |day| {
        Window::parse(
            &BTreeMap::from([("date".into(), format!("2026-11-{day:02}"))]),
            NOW_MS,
        )
        .unwrap()
    };
    for day in 1..=16 {
        cache.save(window(day), Arc::clone(&entry), false);
    }
    assert!(cache.hit(&window(1), &inputs, NOW_MS, false).is_some());
    cache.save(window(17), entry, false);
    assert_eq!(cache.windows.len(), 16);
    assert!(cache.hit(&window(1), &inputs, NOW_MS, false).is_some());
    assert!(cache.hit(&window(2), &inputs, NOW_MS, false).is_none());
}

fn snapshot_result(generation: u64, truncated: bool) -> QueryResult {
    QueryResult {
        snapshot: generation.to_string(),
        asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
        columns: vec![],
        row_count: 0,
        rows: vec![],
        truncated,
        elapsed_ms: 0,
        data_notice: String::new(),
    }
}

#[test]
fn persistent_snapshot_drift_stops_after_one_refresh() {
    let mut loads = 0;
    let mut attempts = Vec::new();
    let error = with_snapshot_retry(
        |stale| {
            loads += 1;
            assert_eq!(
                stale.map(|manifest| manifest.generation),
                (loads == 2).then_some(1)
            );
            let mut manifest = Manifest::empty();
            manifest.generation = loads;
            Ok(Arc::new(manifest))
        },
        |manifest| {
            attempts.push(manifest.generation);
            validate_snapshot(manifest, snapshot_result(manifest.generation + 1, false))
        },
    )
    .unwrap_err();
    assert_eq!(error, unavailable("snapshot"));
    assert_eq!(attempts, [1, 2]);
}

#[test]
fn truncated_snapshot_does_not_refresh_even_if_generation_drifted() {
    let mut attempts = 0;
    let error = with_snapshot_retry(
        |stale| {
            assert!(stale.is_none());
            Ok(Arc::new(Manifest::empty()))
        },
        |manifest| {
            attempts += 1;
            validate_snapshot(manifest, snapshot_result(manifest.generation + 1, true))
        },
    )
    .unwrap_err();
    assert_eq!(error, unavailable("snapshot"));
    assert_eq!(attempts, 1);
}

#[test]
fn published_spend_uses_a_fixed_watermark_through_utc_rollover() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    register_fixture_spend(&db);
    let manifest = Manifest::empty();
    let inputs = SpendInputs {
        price_fingerprint: 0,
        spend_fingerprint: 0,
        hosts: Value::Null,
        quota: None,
    };
    let midnight = NOW_MS + 12 * HOUR_MS;
    let as_of = midnight - 15 * 60 * 1000;
    let render = |evaluated_at, params: BTreeMap<String, String>| {
        let clock = SpendClock {
            evaluated_at,
            as_of,
        };
        let window = Window::parse(&params, evaluated_at).unwrap();
        let request = spend_request_at(clock, &inputs, &manifest, &window);
        assert!(request.query.len() <= query::MAX_SQL_BYTES);
        query::check_sql(&db, &request.query).unwrap();
        let result = SpendResult::from_query(run_fixture_query(&db, request)).unwrap();
        let billing = analytics_magpie::Billing::default();
        let report = render_spend_at(&result, &window, clock, None, None, &billing).unwrap();
        crate::analytics_snapshots::freshness(report, evaluated_at, as_of)
    };
    let before = render(midnight - 1, BTreeMap::new());
    let boundary = render(midnight, BTreeMap::new());
    let after = render(midnight + 1000, BTreeMap::new());
    assert!(before["totals"]["today"]["total_tokens"].as_u64().unwrap() > 0);
    assert_eq!(after["totals"]["today"]["total_tokens"], 0);
    assert_eq!(after["hourly_attribution"], json!([]));
    assert_eq!(after["as_of"], before["as_of"]);
    assert_ne!(after["evaluated_at"], before["evaluated_at"]);
    assert_eq!(boundary["snapshot_age_seconds"], 900);
    assert_eq!(boundary["stale"], false);
    assert_eq!(after["snapshot_age_seconds"], 901);
    assert_eq!(after["stale"], true);
    assert_eq!(after["window"]["start"], json!(timestamp(midnight)));
    assert_eq!(after["window"]["end"], json!(timestamp(as_of)));

    let dated_params = BTreeMap::from([("date".into(), "2026-12-03".into())]);
    let dated = render(midnight + 1000, dated_params.clone());
    let window = Window::parse(&dated_params, midnight + 1000).unwrap();
    assert!(Canonical::of(&window).is_none());
    assert_eq!(dated["served_from"], "live_query");
    assert_eq!(dated["window"]["end"], after["as_of"]);
    assert_eq!(
        dated["window"]["current"]["total_tokens"],
        before["window"]["current"]["total_tokens"]
    );
}

#[test]
fn published_spend_files_match_the_golden_envelopes_and_additive_schema() {
    use crate::analytics_spend_snapshots::{Envelope, publish};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "DELETE FROM fact_step WHERE step_uid NOT IN ('midnight', 'proxy', 'unpriced');
         UPDATE fact_step SET exact_usd = 7.0 WHERE step_uid = 'midnight';
         UPDATE fact_step SET ts = TIMESTAMP '2026-12-03 01:10:00',
             model_key = 'group/auto-gpt-6.1-sol', proxy_usd = 14.0
         WHERE step_uid = 'proxy';
         UPDATE fact_step SET ts = TIMESTAMP '2026-12-03 01:15:00',
             model_key = 'claude-opus-5-5', input_tokens = 1000000, proxy_usd = 2.1,
             cache_rates = [4.0, 0.2, 5.0, 8.0], cache_observed_usd = [0, 0, 0, 0, 0]
         WHERE step_uid = 'unpriced';
         INSERT INTO fact_step SELECT * REPLACE (
             'missing-rate' AS step_uid, TIMESTAMP '2026-12-03 01:20:00' AS ts,
             'unknown-model' AS model_key, 16 AS input_tokens, false AS cache_unknown,
             NULL AS exact_usd
         ) FROM fact_step WHERE step_uid = 'midnight';
         INSERT INTO fact_step SELECT * REPLACE (
             'prior-' || step_uid AS step_uid, ts - INTERVAL '1 day' AS ts, '2026-12-02' AS dt
         ) FROM fact_step;
         DELETE FROM fact_turn WHERE turn_uid <> 'managed';
         UPDATE fact_turn SET started_at = TIMESTAMP '2026-12-03 00:30:00', usd_est = 7.0;
         INSERT INTO fact_turn SELECT * REPLACE (
             'prior-turn' AS turn_uid, 'prior-run' AS run_id,
             started_at - INTERVAL '1 day' AS started_at, '2026-12-02' AS dt
         ) FROM fact_turn;",
    )
    .unwrap();
    register_fixture_spend(&db);
    let root = tempfile::tempdir().unwrap();
    let mut manifest = Manifest::empty();
    manifest.generation = 1;
    let analytics = root.path().join("analytics");
    fs::create_dir(&analytics).unwrap();
    fs::write(
        analytics.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let lock = semon_asi::WriterLock::acquire(root.path()).unwrap();
    let evaluated_at = "2026-12-03T01:30:00.000Z";
    let generated_at = "2026-12-03T01:30:02.000Z";
    let evaluated_ms = chrono::DateTime::parse_from_rfc3339(evaluated_at)
        .unwrap()
        .timestamp_millis();
    lock.write_materialize_watermark(evaluated_ms).unwrap();
    let watermark = MaterializeWatermark::matched(root.path(), &manifest)
        .unwrap()
        .unwrap();
    let clock = SpendClock {
        evaluated_at: evaluated_ms,
        as_of: watermark.as_of_ms,
    };
    let inputs = SpendInputs {
        price_fingerprint: 0,
        spend_fingerprint: 0,
        hosts: Value::Null,
        quota: None,
    };
    let route_steps = spend_routes(&run_fixture_query(
        &db,
        spend_routes_request_at(clock, &inputs, &manifest),
    ))
    .unwrap();
    let mut routes = analytics_spend::RouteInputs::new(route_steps);
    let reports = Canonical::ALL.map(|key| {
        let window = key.window(clock.evaluated_at).unwrap();
        let result = SpendResult::from_query(run_fixture_query(
            &db,
            spend_request_at(clock, &inputs, &manifest, &window),
        ))
        .unwrap();
        if matches!(key, Canonical::Today) {
            routes.summarize(&result.detail);
        }
        let payload = render_spend_at(
            &result,
            &window,
            clock,
            None,
            Some(routes.steps()),
            &analytics_magpie::Billing::default(),
        )
        .unwrap();
        (key, payload)
    });
    let envelopes = reports.map(|(key, payload)| {
        (
            key,
            Envelope::new(&watermark, evaluated_at, generated_at, payload, &routes),
        )
    });
    publish(root.path(), envelopes).unwrap();
    let schema: Value = serde_json::from_str(include_str!(
        "../../../docs/reference/schemas/analytics-spend-v2-additions.schema.json"
    ))
    .unwrap();
    for (name, expected) in [
        (
            "today-utc.json",
            include_str!("../../../docs/reference/fixtures/spend-v2/today-utc.json"),
        ),
        (
            "7d-utc.json",
            include_str!("../../../docs/reference/fixtures/spend-v2/7d-utc.json"),
        ),
        (
            "30d-utc.json",
            include_str!("../../../docs/reference/fixtures/spend-v2/30d-utc.json"),
        ),
    ] {
        let path = analytics.join("published/spend").join(name);
        let mut actual: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let expected: Value = serde_json::from_str(expected).unwrap();
        for envelope in [&actual, &expected] {
            assert!(
                crate::test_json_schema::matches_schema(&envelope["payload"], &schema, &schema),
                "{name}"
            );
        }

        // DuckDB GROUP BY and list aggregates do not order the internal evidence.
        let routes = &mut actual["route_inputs"];
        let sessions = routes["route_steps"]["sessions"].as_array_mut().unwrap();
        sessions.sort_by_cached_key(|session| session[1].as_str().unwrap().to_owned());
        for session in sessions {
            session[2]
                .as_array_mut()
                .unwrap()
                .sort_by_cached_key(|step| step["response"].as_str().unwrap().to_owned());
        }
        for period in ["today", "prev_7d"] {
            routes[period]
                .as_array_mut()
                .unwrap()
                .sort_by_cached_key(|row| {
                    (
                        row["harness"].as_str().unwrap().to_owned(),
                        row["model"].as_str().unwrap().to_owned(),
                    )
                });
        }
        assert_report_close(&expected, &actual, name);
    }
}

#[test]
fn tasks_reject_invalid_pagination_before_loading_the_store() {
    let reports = Reports::new(AnalyticsSettings::default(), None).unwrap();
    for (key, value) in [
        ("asOfMs", "-1"),
        ("asOfMs", "all"),
        ("asOfMs", "184467440737095516160"),
    ] {
        let params = BTreeMap::from([(key.to_owned(), value.to_owned())]);
        let error = ViewerAnalytics::tasks(&reports, &params).unwrap_err();
        assert_eq!(error["error"]["code"], "invalid_argument");
        assert_eq!(error["error"]["detail"], key);
    }
}

#[test]
fn lane_daily_reconciles_raw_and_projected_spend() {
    let (db, projected) = projected_report_fixture();
    // Give one physical step a gateway alias that uses the fixture catalog as a proxy.
    db.execute_batch(
        "UPDATE fact_step SET model_key = 'group/auto-codex-model' WHERE step_uid = 'proxy';
         UPDATE agg_task_usage SET model_key = 'group/auto-codex-model'
         WHERE session_uid = 'c' AND as_of = TIMESTAMP '2026-12-03 10:00:00';",
    )
    .unwrap();
    // Priority usage is ineligible for the standard digest rates.
    db.execute_batch(
        "INSERT INTO dim_price SELECT p.* REPLACE ('claude-opus-5-5' AS model,
             'claude-opus-5-5' AS model_alias, 'priority' AS service_tier,
             TIMESTAMP '2026-12-03' AS valid_from, kind AS rate_kind, rate AS usd_per_unit)
         FROM dim_price p CROSS JOIN (VALUES ('input', 4.0), ('cache_read', 2.5),
             ('cache_write_5m', 6.0), ('cache_write_1h', 8.0), ('output', 25.0),
             ('web_search_request', 0.125)) r(kind, rate)
         WHERE p.model = 'codex-model';",
    )
    .unwrap();
    for (table, predicate) in [
        ("fact_step", "step_uid = 'unpriced'"),
        ("agg_task_usage", "session_uid = 'k'"),
        ("agg_usage_daily", "cache_unknown"),
    ] {
        db.execute_batch(&format!(
            "UPDATE {table} SET model_key = 'claude-opus-5-5', model_alias = 'claude-opus-5-5',
                 service_tier = 'priority', split_unknown = true, input_tokens = 1000000,
                 output_tokens = 10000, cache_read_tokens = 100000, cache_write_5m_tokens = 500000,
                 web_search_requests = 2 WHERE {predicate};"
        ))
        .unwrap();
    }
    db.execute_batch(
        "UPDATE agg_task_usage SET tokens = 1610000 WHERE session_uid = 'k';
         UPDATE agg_usage_daily SET tokens = 1610000 WHERE cache_unknown;",
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lanes.json");
    let mut map = json!({
        "threads": {"host:codex": "Example primary"},
        "repos": {"org/kiro": "unregistered-slug", "org/managed": "Example secondary"},
        "canonical_lanes": {"Example primary": "example-primary", "Example secondary": "example-secondary"}
    });
    std::fs::write(&path, map.to_string()).unwrap();
    let lanes = crate::analytics_t3_snapshots::LaneMap::load(Some(&path), None).unwrap();
    let hosts = json!({"origin":"HOST"});
    let window = Canonical::Month.window(NOW_MS).unwrap();
    let query = |manifest: &Manifest| {
        let request = spend_lane_daily_request(NOW_MS, &hosts, manifest, &window);
        query::check_sql(&db, &request.query).unwrap();
        run_fixture_query(&db, request)
    };
    let series = |query, lanes: &crate::analytics_t3_snapshots::LaneMap| {
        let rows = lane_daily::scopes(query).unwrap();
        lane_daily::Series::new(&window, (1, NOW_MS), NOW_MS, NOW_MS, rows, lanes, &hosts).unwrap()
    };
    let raw_manifest = Manifest::empty();
    let facts = query(&raw_manifest);
    let raw_series = series(facts.clone(), &lanes);
    let raw = serde_json::to_value(&raw_series).unwrap();
    let accelerated = serde_json::to_value(series(query(&projected), &lanes)).unwrap();
    assert_report_close(&raw, &accelerated, "lane daily");
    let today = &raw["days"][29];
    assert_eq!(today["coverage"], "partial");
    assert_eq!(raw["days"][28]["coverage"], "complete");
    assert_eq!(today["lanes"][0]["lane"], "example-primary");
    assert_eq!(today["lanes"][1]["lane"], "example-secondary");
    assert_eq!(today["lanes"][2]["lane"], "unassigned");
    let range = json!([6.25, 12.75]);
    // Both ends include $0.75 for output, observed reads and web fees.
    let kiro = &today["lanes"][2]["cost"];
    assert_eq!(kiro["cache_unknown_usd_range"], range);
    assert_eq!(kiro["cache_unknown_tokens"], 1_610_000);
    assert!(kiro["usd_est"].is_null());

    let spend = spend_request_at(
        SpendClock {
            evaluated_at: NOW_MS,
            as_of: NOW_MS,
        },
        &SpendInputs {
            price_fingerprint: 0,
            spend_fingerprint: 0,
            hosts: hosts.clone(),
            quota: None,
        },
        &raw_manifest,
        &window,
    );
    let result = SpendResult::from_query(run_fixture_query(&db, spend)).unwrap();
    let report = render_spend(
        &result,
        &window,
        NOW_MS,
        None,
        &analytics_magpie::Billing::default(),
    )
    .unwrap();
    let spend_today = &report["totals"]["today"];
    assert_eq!(spend_today["cache_unknown_usd_range"], range);
    assert_eq!(spend_today["cache_range_only_steps"], 1);
    assert_eq!(spend_today["cache_range_only_tokens"], 1_610_000);
    assert!(spend_today["cache_estimated_usd"].is_null());
    for (field, canonical) in [
        ("verified_metered_usd", "metered_exact_usd"),
        ("total_tokens", "total_tokens"),
        ("unpriced_tokens", "unpriced_tokens"),
        ("priced_steps", "priced_steps"),
        ("unpriced_steps", "unpriced_steps"),
    ] {
        let lane_total: f64 = raw["days"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|day| day["lanes"].as_array().unwrap())
            .filter_map(|row| row["cost"][field].as_f64())
            .sum();
        assert!(
            (lane_total - report["window"]["current"][canonical].as_f64().unwrap()).abs() < 1e-8,
            "{field}"
        );
    }
    assert_eq!(raw["as_of"], report["as_of"]);
    assert_eq!(raw["window"]["start"], report["window"]["start"]);
    assert_eq!(raw["window"]["end"], report["window"]["end"]);
    let estimates = |rows: &Value, field: &str| -> f64 {
        rows.as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row[field].as_f64())
            .sum()
    };
    let lane_estimate: f64 = raw["days"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|day| day["lanes"].as_array().unwrap())
        .filter_map(|row| row["cost"]["usd_est"].as_f64())
        .sum();
    let spend_estimate = estimates(&report["window"]["by_harness_model"], "usd_est");
    assert_report_close(&json!(spend_estimate), &json!(lane_estimate), "usd_est");

    // Spend's explicit component totals for today share the lane day's UTC bounds and cutoff.
    for (field, expected) in [("metered_proxy_usd", 128.0), ("subscription_list_usd", 7.0)] {
        let lane_total: f64 = today["lanes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["cost"][field].as_f64())
            .sum();
        let canonical = &report["totals"]["today"]["estimate_components"][field];
        assert_report_close(&json!(expected), canonical, field);
        assert_report_close(canonical, &json!(lane_total), field);
    }

    std::fs::create_dir(dir.path().join("analytics")).unwrap();
    raw_series.publish(dir.path()).unwrap();
    let before = lane_daily::serve(dir.path(), NOW_MS).unwrap();
    map["threads"]["host:codex"] = json!("unregistered-slug");
    map["repos"]["org/kiro"] = json!("Example primary");
    std::fs::write(&path, map.to_string()).unwrap();
    let remapped = crate::analytics_t3_snapshots::LaneMap::load(Some(&path), None).unwrap();
    series(facts, &remapped).publish(dir.path()).unwrap();
    let after = lane_daily::serve(dir.path(), NOW_MS).unwrap();
    for key in [
        "manifest_generation",
        "as_of",
        "evaluated_at",
        "generated_at",
        "window",
    ] {
        assert_eq!(before[key], after[key], "{key}");
    }
    assert_ne!(before["lane_map_revision"], after["lane_map_revision"]);
    let old_lanes = &before["days"][29]["lanes"];
    let new_lanes = &after["days"][29]["lanes"];
    assert_eq!(new_lanes[0]["lane"], "example-primary");
    assert_eq!(new_lanes[0]["cost"], old_lanes[2]["cost"]);
    assert_eq!(new_lanes[1], old_lanes[1]);
    assert_eq!(new_lanes[2]["lane"], "unassigned");
    assert_eq!(new_lanes[2]["cost"], old_lanes[0]["cost"]);

    for private in [
        "org/kiro",
        "host:codex",
        "/work/repo",
        "unregistered-slug",
        "Example primary",
        "native",
    ] {
        for report in [&before, &after] {
            assert!(!report.to_string().contains(private), "{private}");
        }
    }
}

#[test]
fn lane_daily_batch_sizes_fit_caps_and_refuse_truncation() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "INSERT INTO dim_session
         SELECT 'origin', 'series-' || n, 'fixture-session-' || n, 'codex', 'org/series-' || n
         FROM range(400) synthetic(n);
         INSERT INTO fact_step
         SELECT f.* REPLACE (
             s.session_uid || '-' || d AS step_uid, s.session_uid AS session_uid, s.repo_key AS repo_key,
             f.ts - d * INTERVAL '1 day' AS ts,
             (f.ts - d * INTERVAL '1 day')::DATE::VARCHAR AS dt
         )
         FROM fact_step f CROSS JOIN dim_session s CROSS JOIN range(30) dates(d)
         WHERE f.step_uid = 'midnight' AND starts_with(s.session_uid, 'series-');",
    )
    .unwrap();
    register_fixture_spend(&db);
    let hosts = json!({"origin":"HOST"});
    let manifest = Manifest::empty();
    let window = Canonical::Month.window(NOW_MS).unwrap();
    let request = spend_lane_daily_request(NOW_MS, &hosts, &manifest, &window);
    let cap = request.max_bytes;
    assert_eq!(cap, query::MAX_RESPONSE_BYTES);
    let mut result = run_fixture_query(&db, request);
    assert_eq!(result.rows.len(), 403);
    let result_bytes = serde_json::to_vec(&result).unwrap().len();
    // The fixture helper omits column metadata and the engine reserves 40 bytes.
    assert!(result_bytes + 1024 < cap);
    result.truncated = true;
    assert!(lane_daily::scopes(result.clone()).is_none());
    result.truncated = false;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("lanes.json");
    let repos: BTreeMap<_, _> = (0..400)
        .map(|n| (format!("org/series-{n}"), format!("fixture-lane-{n}")))
        .collect();
    let slugs: BTreeMap<_, _> = repos.values().map(|slug| (slug, slug)).collect();
    std::fs::write(
        &path,
        json!({"repos": repos, "canonical_lanes": slugs}).to_string(),
    )
    .unwrap();
    let lanes = crate::analytics_t3_snapshots::LaneMap::load(Some(&path), None).unwrap();
    let snapshot = lane_daily::Series::new(
        &window,
        (1, NOW_MS),
        NOW_MS,
        NOW_MS,
        lane_daily::scopes(result).unwrap(),
        &lanes,
        &hosts,
    )
    .unwrap();
    let snapshot_bytes = serde_json::to_vec(&snapshot).unwrap().len();
    assert!((snapshot_bytes as u64) < lane_daily::MAX_SNAPSHOT_BYTES);
    let snapshot = serde_json::to_value(snapshot).unwrap();
    let today = snapshot["days"][29]["lanes"].as_array().unwrap();
    assert_eq!(today.len(), 401);
    assert_eq!(
        today
            .iter()
            .map(|lane| lane["cost"]["usage_rows"].as_u64().unwrap())
            .sum::<u64>(),
        405
    );
    println!(
        "400 scopes x 30 days: query {result_bytes}/{cap} bytes, snapshot {snapshot_bytes}/{} bytes",
        lane_daily::MAX_SNAPSHOT_BYTES
    );
}
