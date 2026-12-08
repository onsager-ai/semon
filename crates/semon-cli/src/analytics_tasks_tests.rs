use super::tests::message;
use super::*;
use semon_asi::read_pricing::{Connection, V_PRICE_WIDE_SQL, V_STEP_COST_SQL, V_TURN_COST_SQL};

const RAW_TASKS: &str = include_str!("analytics_tasks_raw_test.sql");

const FIXTURE: &str = "
    CREATE TABLE dim_machine AS SELECT * FROM
        (VALUES ('origin-a', 'wrong-host'), ('origin-b', ' Host-B ')) m(machine_key, display_name);
    CREATE TABLE dim_session AS SELECT * FROM (VALUES
        ('c', 'origin-a', 'native', 'codex'), ('k', 'origin-a', 'native', 'claude'),
        ('a', 'origin-a', 'managed', 'antigravity'), ('b', 'origin-b', 'native', 'codex'),
        ('d', 'host-c', 'native', 'codex'), ('unlinked', 'origin-a', 'orphan', 'codex')
    ) s(session_uid, machine_key, native_session_id, harness_key);
    CREATE TABLE dim_t3_thread AS
        SELECT *, epoch_ms(0) AS updated_at FROM (VALUES
            (' Host-A ', 'child', 'manager'), ('host-a', 'agy', 'manager'),
            ('host-a', 'outside', 'outside'), ('host-b', 'child', 'manager'),
            ('host-c', 'child', 'manager')
        ) t(machine_key, thread_id, root_thread_id);
    CREATE TABLE fact_t3_run AS
        SELECT *, epoch_ms(stamp) AS requested_at FROM (VALUES
            ('host-a', 'codex',  'native', 'outside', 'old', 0),
            ('host-a', 'codex',  'native', 'child',   'new', 1),
            ('host-a', 'claude', 'native', 'child',   'claude-old', 0),
            ('host-a', 'claudeAgent', 'native', 'child', 'claude-new', 2),
            ('host-b', 'codex',  'native', 'child',   'b', 1),
            ('host-c', 'codex',  'native', 'child',   'd', 1)
        ) r(machine_key, provider, native_session_id, thread_id, run_id, stamp);
    CREATE TABLE fact_step AS
        SELECT step_uid, session_uid, epoch_ms(stamp) AS ts,
               strftime(epoch_ms(stamp), '%Y-%m-%d') AS dt,
               model_key, model_alias, provider, input_tokens::BIGINT AS input_tokens,
               prompt::BIGINT AS prompt_size_tokens, cache_unknown,
               CASE WHEN step_uid = 'copied' THEN 'copied' ELSE 'exclusive' END AS usage_owner,
               'digest' AS evidence_sha256, false AS split_unknown, 0::BIGINT AS date_key,
               0::BIGINT AS cache_read_tokens, 0::BIGINT AS cache_write_5m_tokens,
               0::BIGINT AS cache_write_1h_tokens, 0::BIGINT AS output_tokens,
               0::BIGINT AS web_search_requests, 0::BIGINT AS context_tokens,
               NULL::BIGINT AS reasoning_tokens, NULL::VARCHAR AS speed,
               NULL::VARCHAR AS service_tier, 'repo' AS repo_key
        FROM (VALUES
           ('before', 'c', 86399997, 'reasoning', 'reasoning', 'openai', 1000, 100, false),
           ('start', 'c', 86399998, 'reasoning', 'reasoning', 'openai', 4, 100, false),
           ('cache', 'k', 86400005, 'claude-model', 'claude-model', 'anthropic', 5, 100, true),
           ('gateway', 'c', 129599999, 'onsager/codex/gpt-fixture', 'ignored', 'openai', 3, 100, false),
           ('custody', 'c', 129600000, 'custody-model', 'custody-model', 'openai', 7, 100, false),
           ('ambiguous', 'c', 129600001, 'router/amb', 'amb', 'openai', 2, 100, false),
           ('end', 'c', 129600002, 'openai/reasoning', 'reasoning', 'openai', 11, 201, false),
           ('after', 'c', 129600003, 'reasoning', 'reasoning', 'openai', 1000, 100, false),
           ('copied', 'c', 129600002, 'reasoning', 'reasoning', 'openai', 1000, 100, false),
           ('agy-step', 'a', 129600002, 'reasoning', 'reasoning', 'openai', 1000, 100, false),
           ('other-host', 'b', 129600002, 'reasoning', 'reasoning', 'openai', 13, 100, false),
           ('machine-fallback', 'd', 129600002, 'alias-only', 'match-alias', 'openai', 17, 100, false),
           ('unlinked', 'unlinked', 129600002, 'reasoning', 'reasoning', 'openai', 1000, 100, false)
        ) f(step_uid, session_uid, stamp, model_key, model_alias, provider, input_tokens, prompt, cache_unknown);
    CREATE TABLE fact_turn AS
        SELECT turn_uid, 'a' AS session_uid, 'agy' AS thread_id, run_id, provider, usage_status,
               epoch_ms(start_ms) AS started_at, epoch_ms(end_ms) AS ended_at,
               strftime(epoch_ms(start_ms), '%Y-%m-%d') AS dt,
               'human' AS initiator, 1::BIGINT AS step_count, turn_uid AS provider_turn_id,
               'agy-instance' AS provider_instance_id, end_ms - start_ms AS duration_ms,
               'google/gemini-4-neon' AS selected_model, NULL::VARCHAR AS executed_model,
               'main_agent' AS usage_scope, input_tokens, output_tokens, cached_input_tokens,
               cache_creation_tokens, NULL::BIGINT AS reasoning_tokens, false AS has_subagents,
               'gemini-4-neon' AS model_alias, NULL::VARCHAR AS speed, 'standard' AS service_tier,
               77 AS prompt_size_tokens, 1 AS _gen
        FROM (VALUES
            ('cross-midnight', 'r1', 'google', 'complete', 86399999, 86400001, 10, 4, 3, 0),
            ('partial', 'r2', 'google', 'partial', 129600001, NULL, 8, NULL, 3, 1),
            ('unmanaged', NULL, 'google', 'complete', 129600001, NULL, 999, 99, 3, 0),
            ('other-provider', 'r3', 'openai', 'complete', 129600001, NULL, 999, 99, 3, 0)
        ) t(turn_uid, run_id, provider, usage_status, start_ms, end_ms, input_tokens,
            output_tokens, cached_input_tokens, cache_creation_tokens);
    CREATE TABLE dim_price_override AS
        SELECT *, NULL::DOUBLE AS input_usd, NULL::DOUBLE AS cache_read_usd,
               NULL::DOUBLE AS cache_write_usd, NULL::DOUBLE AS output_usd, 'v5' AS override_version
        FROM (VALUES ('custody', 'digest', 0.125::DOUBLE), ('start', 'different-evidence', 9.0),
                     ('cache', 'digest', 8.0)) o(step_uid, evidence_sha256, usd_est);
    CREATE TABLE dim_price AS
        SELECT provider, model, model_alias, is_proxy, service_tier::VARCHAR AS service_tier,
               rate_kind, tier, threshold_tokens,
               usd_per_unit::DOUBLE AS usd_per_unit, epoch_ms(start_ms) AS valid_from,
               epoch_ms(end_ms) AS valid_to, NULL::VARCHAR AS speed, 'standard' AS fast_mode,
               NULL::DOUBLE AS fast_multiplier, 'available' AS rate_status, 'fixture' AS price_version
        FROM (VALUES
          ('openai', 'reasoning', 'reasoning', false, NULL, 'input', NULL, NULL, 100000.0, 0, 129600000),
          ('openai', 'reasoning', 'reasoning', false, NULL, 'input', NULL, 200, 200000.0, 129600000, NULL),
          ('openai', 'reasoning', 'reasoning', false, NULL, 'input', 'long_context', 200, 400000.0, 129600000, NULL),
          ('anthropic', 'claude-model', 'claude-model', false, NULL, 'input', NULL, NULL, 700000.0, 0, NULL),
          ('anthropic', 'claude-model', 'claude-model', false, NULL, 'cache_read', NULL, NULL, 300000.0, 0, NULL),
          ('proxy:openai', 'onsager/codex/gpt-fixture', 'ignored', true, NULL, 'input', NULL, NULL, 100000.0, 0, NULL),
          ('openai', 'amb', 'amb', false, NULL, 'input', NULL, NULL, 100000.0, 0, NULL),
          ('other', 'amb', 'amb', false, NULL, 'input', NULL, NULL, 200000.0, 0, NULL),
          ('openai', 'billing-name', 'match-alias', false, NULL, 'input', NULL, NULL, 100000.0, 0, NULL)
        ) p(provider, model, model_alias, is_proxy, service_tier, rate_kind, tier, threshold_tokens,
            usd_per_unit, start_ms, end_ms);
    INSERT INTO dim_price
        SELECT 'google', 'gemini-4-neon', 'gemini-4-neon', false, 'standard', kind, NULL, NULL,
               rate, epoch_ms(start_ms), epoch_ms(end_ms), NULL, 'standard', NULL, 'available', 'fixture'
        FROM (VALUES ('input'), ('output'), ('cache_read')) k(kind)
        CROSS JOIN (VALUES (10000.0, 0, 86400000), (20000.0, 86400000, NULL)) p(rate, start_ms, end_ms);
    CREATE VIEW _asi_active_price AS SELECT * FROM dim_price;

    -- Fixture projection with known eligibility. On-disk generation and
    -- typed materialization are covered by the semon-asi writer tests.
    CREATE TABLE agg_task_usage AS
        SELECT s.session_uid, s.machine_key, s.harness_key, s.native_session_id, NULL::VARCHAR AS thread_id,
               f.ts AS attributed_at, f.ts AS as_of, false AS is_turn, NULL::VARCHAR AS eligible_google_id,
               f.model_key, f.model_alias, f.provider, f.speed, f.service_tier, f.split_unknown,
               f.cache_unknown, f.prompt_size_tokens, f.input_tokens, f.output_tokens,
               f.cache_read_tokens, f.cache_write_5m_tokens, f.cache_write_1h_tokens, f.web_search_requests,
               f.input_tokens AS tokens, o.usd_est AS override_usd, f.dt
        FROM fact_step f JOIN dim_session s USING (session_uid)
        LEFT JOIN dim_price_override o ON o.step_uid = f.step_uid AND o.evidence_sha256 = f.evidence_sha256
                                      AND NOT f.cache_unknown
        WHERE f.usage_owner = 'exclusive' AND s.harness_key <> 'antigravity'
        UNION ALL
        SELECT s.session_uid, s.machine_key, s.harness_key, s.native_session_id, t.thread_id,
               t.started_at, coalesce(t.ended_at, t.started_at), true,
               CASE WHEN t.turn_uid = 'cross-midnight' THEN 'gemini-4-neon' END,
               NULL, NULL, 'google', NULL, t.service_tier, false, false, t.prompt_size_tokens,
               greatest(0, t.input_tokens - t.cached_input_tokens - t.cache_creation_tokens),
               coalesce(t.output_tokens, 0), t.cached_input_tokens, 0, 0, 0,
               t.input_tokens + coalesce(t.output_tokens, 0), NULL, t.dt
        FROM fact_turn t JOIN dim_session s USING (session_uid)
        WHERE t.turn_uid IN ('cross-midnight', 'partial');
";

#[derive(Debug)]
struct Totals {
    id: i64,
    tokens: i64,
    exact: f64,
    combined: f64,
    priced: i64,
    rows: i64,
}

fn run(db: &Connection, request: &Request) -> Vec<Totals> {
    let mut statement = db.prepare(&request.query).unwrap();
    for (i, param) in request.params.iter().enumerate() {
        statement
            .raw_bind_parameter(i + 1, param.as_str().unwrap())
            .unwrap();
    }
    statement.raw_execute().unwrap();
    let mut cursor = statement.raw_query();
    let mut totals = Vec::new();
    while let Some(row) = cursor.next().unwrap() {
        totals.push(Totals {
            id: row.get(0).unwrap(),
            tokens: row.get(1).unwrap(),
            exact: row.get(2).unwrap(),
            combined: row.get(3).unwrap(),
            priced: row.get(4).unwrap(),
            rows: row.get(5).unwrap(),
        });
    }
    totals
}

#[test]
fn open_task_watermark_is_the_first_new_matching_row() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    let request = |ended| {
        spend_request(
            &[json!({
                "task_index": 0, "host": "host-a", "family": "manager",
                "opened": 86_399_998, "ended": ended, "moving": true,
            })],
            r#"[{"machine_key":"origin-a","host":"host-a"}]"#,
        )
    };
    let next_at = |ended| {
        let request = request(ended);
        let mut statement = db.prepare(&request.query).unwrap();
        for (i, param) in request.params.iter().enumerate() {
            statement
                .raw_bind_parameter(i + 1, param.as_str().unwrap())
                .unwrap();
        }
        statement.raw_execute().unwrap();
        statement
            .raw_query()
            .next()
            .unwrap()
            .unwrap()
            .get::<_, Option<i64>>(6)
            .unwrap()
    };
    assert_eq!(next_at(86_410_000), Some(129_599_999));
    assert_eq!(next_at(129_599_999), Some(129_600_000));
    assert_eq!(next_at(129_600_003), None);
}

#[test]
fn task_usage_matches_raw_attribution_and_prices_at_exact_timestamps() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    for (view, body) in [
        ("v_price_wide", V_PRICE_WIDE_SQL),
        ("v_step_cost", V_STEP_COST_SQL),
        ("v_turn_cost", V_TURN_COST_SQL),
    ] {
        db.execute_batch(&format!("CREATE VIEW {view} AS {body}"))
            .unwrap();
    }
    let windows = [
        (0, "host-a", "manager", 86_399_998, 129_600_002),
        (1, "host-a", "manager", 129_600_000, 129_600_002),
        (2, "host-b", "manager", 129_600_002, 129_600_002),
        (3, "host-c", "manager", 129_600_002, 129_600_002),
        (4, "host-a", "absent", 129_600_002, 129_600_002),
    ].map(|(task_index, host, family, opened, ended)| json!({
        "task_index": task_index, "host": host, "family": family, "opened": opened, "ended": ended,
    }));
    let request = spend_request(
        &windows,
        r#"[{"machine_key":"origin-a","host":" HOST-A "}]"#,
    );
    assert!(request.query.len() <= semon_asi::query::MAX_SQL_BYTES);
    let mut raw = request.clone();
    raw.query = RAW_TASKS.into();
    raw.params[1] = json!(r#"{"origin-a":" HOST-A "}"#);
    let compare = || {
        let actual = run(&db, &request);
        let reference = run(&db, &raw);
        assert_eq!(actual.len(), windows.len());
        assert_eq!(actual.len(), reference.len());
        for (a, b) in actual.iter().zip(&reference) {
            assert_eq!(
                (a.id, a.tokens, a.priced, a.rows),
                (b.id, b.tokens, b.priced, b.rows)
            );
            assert!((a.exact - b.exact).abs() < 1e-9, "{a:?} vs {b:?}");
            assert!((a.combined - b.combined).abs() < 1e-9, "{a:?} vs {b:?}");
        }
        actual
    };

    let first = compare();
    assert_eq!(
        (first[0].tokens, first[0].priced, first[0].rows),
        (54, 44, 8)
    );
    assert_eq!((first[1].tokens, first[1].rows), (28, 4));
    assert_eq!((first[2].tokens, first[2].rows), (13, 1));
    assert_eq!((first[3].tokens, first[3].rows), (17, 1));
    assert_eq!((first[4].tokens, first[4].rows), (0, 0));
    assert!((first[0].exact - 4.925).abs() < 1e-9);
    assert!((first[0].combined - 8.005).abs() < 1e-9);

    // A catalog rate supersedes custody and a new prompt threshold takes
    // effect immediately, with the original projection still in place.
    db.execute_batch(
        "INSERT INTO dim_price
            SELECT * REPLACE ('custody-model' AS model, 'custody-model' AS model_alias,
                              900000.0::DOUBLE AS usd_per_unit)
            FROM dim_price WHERE model = 'reasoning' AND tier IS NULL AND valid_to IS NULL;
         UPDATE dim_price SET threshold_tokens = 300 WHERE model = 'reasoning' AND valid_to IS NULL;",
    ).unwrap();
    let after = compare();
    assert!((after[0].exact - 8.9).abs() < 1e-9);
    assert!((after[0].combined - 11.98).abs() < 1e-9);
}

#[test]
fn task_pricing_retains_distinct_thresholds_and_overrides_per_fact() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    db.execute_batch(
        "INSERT INTO agg_task_usage
         SELECT u.* REPLACE (epoch_ms(129600010 + bump) AS as_of,
                           epoch_ms(129600010 + bump) AS attributed_at,
                           prompt AS prompt_size_tokens, 5 AS input_tokens, 5 AS tokens,
                           8.0 AS override_usd)
         FROM agg_task_usage u
         CROSS JOIN (VALUES (0, 199), (1, 200), (2, 201), (3, 250)) f(bump, prompt)
         WHERE attributed_at = epoch_ms(129600002) AND model_key = 'openai/reasoning';
         INSERT INTO agg_task_usage
         SELECT u.* REPLACE (epoch_ms(129600020 + bump) AS attributed_at,
                           replacement_usd AS override_usd)
         FROM agg_task_usage u
         CROSS JOIN (VALUES (0, 0.25), (1, 0.75)) f(bump, replacement_usd)
         WHERE model_key = 'custody-model';",
    )
    .unwrap();
    let windows = [129_600_010_i64, 129_600_011, 129_600_012, 129_600_013, 129_600_020, 129_600_021]
        .into_iter()
        .enumerate()
        .map(|(i, at)| json!({"task_index": i, "host": "host-a", "family": "manager", "opened": at, "ended": at}))
        .collect::<Vec<_>>();
    let actual = run(
        &db,
        &spend_request(&windows, r#"[{"machine_key":"origin-a","host":"host-a"}]"#),
    );
    assert_eq!(actual.len(), 6);
    for (row, exact) in actual.iter().zip([1.0_f64, 1.0, 2.0, 2.0, 0.25, 0.75]) {
        assert_eq!(row.rows, 1);
        assert_eq!(row.exact.to_bits(), exact.to_bits());
        assert_eq!(row.combined.to_bits(), exact.to_bits());
    }
}

fn task_evidence(db: &Connection, request: Request) -> QueryResult {
    let sql = format!(
        "SELECT kind, host, {} FROM ({})",
        [
            "thread_ids",
            "item_ids",
            "first_texts",
            "second_texts",
            "flags",
            "first_times",
            "second_times",
            "counts",
            "requested_times",
            "thread_refs"
        ]
        .map(|column| format!("to_json({column})::VARCHAR"))
        .join(", "),
        request.query
    );
    let mut stmt = db.prepare(&sql).unwrap();
    for (index, param) in request.params.iter().enumerate() {
        match param {
            Value::Null => stmt.raw_bind_parameter(index + 1, None::<String>),
            Value::Number(n) => stmt.raw_bind_parameter(index + 1, n.as_i64().unwrap()),
            Value::String(s) => stmt.raw_bind_parameter(index + 1, s),
            _ => unreachable!(),
        }
        .unwrap();
    }
    stmt.raw_execute().unwrap();
    let mut cursor = stmt.raw_query();
    let mut rows = Vec::new();
    while let Some(row) = cursor.next().unwrap() {
        let mut values = vec![
            json!(row.get::<_, String>(0).unwrap()),
            json!(row.get::<_, String>(1).unwrap()),
        ];
        for index in 2..12 {
            let value = row
                .get::<_, Option<String>>(index)
                .unwrap()
                .map(|text| serde_json::from_str(&text).unwrap())
                .unwrap_or(Value::Null);
            values.push(value);
        }
        rows.push(values);
    }
    QueryResult {
        asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
        snapshot: "1".into(),
        row_count: rows.len(),
        rows,
        columns: Vec::new(),
        truncated: false,
        elapsed_ms: 0,
        data_notice: String::new(),
    }
}

#[test]
fn narrowed_evidence_preserves_family_runs_and_waits() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE dim_t3_thread AS SELECT *, 'work' AS workspace_root, 'repo' AS repo_key
         FROM (VALUES
             ('host', 'manager', NULL, 'manager'),
             ('host', 'child', 'manager', 'subagent'),
             ('host', 'other', NULL, 'manager'),
             ('host', 'unrelated', 'other', 'subagent'),
             ('another-host', 'child', 'manager', 'subagent'),
             ('host', 'chief', NULL, 'manager')
         ) t(machine_key, thread_id, root_thread_id, thread_role);
         CREATE TABLE fact_t3_run AS SELECT *, epoch_ms(stamp) AS requested_at,
                epoch_ms(stamp + 1) AS started_at,
                CASE WHEN run_id = 'open' THEN NULL::TIMESTAMP ELSE epoch_ms(stamp + 2) END AS completed_at,
                CASE WHEN run_id = 'open' THEN 'running' ELSE 'done' END AS status
         FROM (VALUES ('host', 'child', 'base', 5),
                      ('host', 'child', 'base', 5),
                      ('host', 'child', 'old', 1),
                      ('host', 'child', 'open', 1),
                      ('host', 'unrelated', 'outside', 6),
                      ('another-host', 'child', 'wrong-host', 7))
         r(machine_key, thread_id, run_id, stamp);
         CREATE TABLE fact_t3_wait AS SELECT 'host' AS machine_key, 'chief' AS thread_id,
             'request' AS request_id, 'user_input' AS kind, 'pending' AS status,
             epoch_ms(11) AS issued_at, NULL::TIMESTAMP AS resolved_at, false AS has_answers;",
    )
    .unwrap();
    let keys = EvidenceKeys {
        parents: vec![("host".into(), "manager".into(), "manager".into())],
        all_threads: false,
        since_day: 5,
    };
    let result = task_evidence(&db, task_evidence_request(&keys));
    assert!(result.rows.iter().any(|row| {
        row[2]
            .as_array()
            .is_some_and(|ids| ids.iter().any(Value::is_null))
            && row[11].is_array()
    }));
    let rows = evidence(&result).unwrap();
    let runs: Vec<_> = rows.iter().filter(|row| row.kind == "run").collect();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .all(|row| row.host == "host" && row.thread == "manager")
    );
    assert_eq!(
        runs.iter().map(|row| row.first).collect::<BTreeSet<_>>(),
        BTreeSet::from([Some(2), Some(6)])
    );
    assert!(
        runs.iter()
            .any(|row| row.first == Some(2) && row.flag == Some(true))
    );
    assert!(
        rows.iter()
            .any(|row| row.kind == "wait" && row.thread == "chief")
    );
    let mut threads = Threads::default();
    for row in rows.iter().filter(|row| row.kind == "thread") {
        threads.apply(*row);
    }
    let metadata: BTreeSet<_> = rows
        .iter()
        .filter(|row| row.kind == "thread")
        .map(|row| (row.host, row.thread))
        .collect();
    assert!(metadata.contains(&("host", "manager")));
    assert!(metadata.contains(&("host", "chief")));
    assert!(!metadata.contains(&("host", "child")));
    assert!(!metadata.contains(&("host", "unrelated")));
    let config = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        config.path(),
        r#"{"chief_pm":{"thread":"chief"},"repos":{"repo":"fixture"}}"#,
    )
    .unwrap();
    let lanes = crate::analytics_t3_snapshots::LaneMap::load(Some(config.path()), None).unwrap();
    assert_eq!(lanes.chief(&threads).as_deref(), Some("chief"));
    assert_eq!(lanes.lane("host", "manager", &threads), "fixture");
    let all = task_evidence(
        &db,
        task_evidence_request(&EvidenceKeys {
            parents: keys.parents.clone(),
            all_threads: true,
            since_day: 5,
        }),
    );
    let all_rows = evidence(&all).unwrap();
    assert!(
        all_rows
            .iter()
            .any(|row| row.kind == "thread" && row.thread == "other")
    );
    assert!(
        !all_rows
            .iter()
            .any(|row| row.kind == "thread" && row.thread == "unrelated")
    );
    let opening = message("task", 0);
    let task_context = TaskEvidence {
        replies: &Replies::new(),
        extracts: &Extracts::new(),
        waits: &[],
        threads: &threads,
        chief: None,
    };
    let task = lifecycle("id", ("host", &opening), "fixture", &task_context, 10);
    assert!((active_minutes(&task, runs.into_iter()) - 9.0 / 60_000.0).abs() < 1e-12);
}
