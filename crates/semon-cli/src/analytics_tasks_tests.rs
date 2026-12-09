use super::tests::message;
use super::*;
use semon_asi::read_pricing::{Connection, V_PRICE_WIDE_SQL, V_STEP_COST_SQL, V_TURN_COST_SQL};

const RAW_TASKS: &str = include_str!("analytics_tasks_raw_test.sql");

fn query_rows<T>(
    db: &Connection,
    request: &Request,
    read: impl Fn(&semon_asi::read_pricing::DuckdbRow<'_>) -> T,
) -> Vec<T> {
    let mut stmt = db.prepare(&request.query).unwrap();
    for (index, param) in request.params.iter().enumerate() {
        match param {
            Value::String(value) => stmt.raw_bind_parameter(index + 1, value),
            Value::Null => stmt.raw_bind_parameter(index + 1, None::<String>),
            Value::Bool(value) => stmt.raw_bind_parameter(index + 1, value),
            Value::Number(value) => stmt.raw_bind_parameter(index + 1, value.as_i64().unwrap()),
            _ => unreachable!(),
        }
        .unwrap();
    }
    stmt.raw_execute().unwrap();
    let mut rows = stmt.raw_query();
    let mut result = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        result.push(read(row));
    }
    result
}

const FIXTURE: &str = "
    CREATE TABLE dim_machine AS SELECT * FROM
        (VALUES ('origin-a', 'wrong-host'), ('origin-b', ' Host-B ')) m(machine_key, display_name);
    CREATE TABLE dim_session AS SELECT * FROM (VALUES
        ('c', 'origin-a', 'native', 'codex'), ('k', 'origin-a', 'native', 'claude'),
        ('a', 'origin-a', 'managed', 'antigravity'), ('b', 'origin-b', 'native', 'codex'),
        ('d', 'host-c', 'native', 'codex'), ('unlinked', 'origin-a', 'orphan', 'codex')
    ) s(session_uid, machine_key, native_session_id, harness_key);
    CREATE TABLE dim_t3_thread AS
        SELECT *, epoch_ms(0) AS updated_at, '/work/project' AS workspace_root,
               'org/project' AS repo_key, NULL::VARCHAR AS parent_thread_id,
               IF(thread_id = root_thread_id, 'top_level', 'subagent') AS thread_role FROM (VALUES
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
    proxy: f64,
    listed: f64,
    cache: i64,
    unpriced: i64,
    metered_rows: i64,
    subscription_rows: i64,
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
            proxy: row.get(3).unwrap(),
            listed: row
                .get(if request.query == RAW_TASKS { 6 } else { 7 })
                .unwrap(),
            cache: row
                .get(if request.query == RAW_TASKS { 7 } else { 8 })
                .unwrap(),
            unpriced: row
                .get(if request.query == RAW_TASKS { 8 } else { 9 })
                .unwrap(),
            metered_rows: row
                .get(if request.query == RAW_TASKS { 9 } else { 10 })
                .unwrap(),
            subscription_rows: row
                .get(if request.query == RAW_TASKS { 10 } else { 11 })
                .unwrap(),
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
fn digest_fallback_matches_spend_without_changing_catalog_coverage() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "DELETE FROM dim_price;
        DELETE FROM dim_price_override;
        DELETE FROM fact_step WHERE step_uid NOT IN ('start', 'cache');
        UPDATE fact_step SET model_key = 'gpt-6.1-sol', model_alias = 'gpt-6.1-sol',
            input_tokens = 1000000, prompt_size_tokens = 300000;
        DELETE FROM fact_turn WHERE turn_uid <> 'cross-midnight';
        UPDATE fact_turn SET selected_model = 'claude-haiku-5-5', prompt_size_tokens = 100001;
        DELETE FROM agg_task_usage WHERE NOT is_turn AND input_tokens NOT IN (4, 5);
        DELETE FROM agg_task_usage WHERE is_turn AND eligible_google_id IS NULL;
        UPDATE agg_task_usage SET model_key = 'gpt-6.1-sol', model_alias = 'gpt-6.1-sol',
            input_tokens = 1000000, tokens = 1000000, prompt_size_tokens = 300000,
            override_usd = NULL WHERE NOT is_turn;
        UPDATE agg_task_usage SET model_key = 'claude-haiku-5-5', prompt_size_tokens = 100001 WHERE is_turn;
        ALTER TABLE dim_session ADD COLUMN repo_key VARCHAR;
        ALTER TABLE fact_t3_run ADD COLUMN completed_at TIMESTAMP;",
    )
    .unwrap();
    for (view, body) in [
        ("v_price_wide", V_PRICE_WIDE_SQL),
        ("v_step_cost", V_STEP_COST_SQL),
        ("v_turn_cost", V_TURN_COST_SQL),
    ] {
        db.execute_batch(&format!("CREATE VIEW {view} AS {body}"))
            .unwrap();
    }
    db.execute_batch(&semon_asi::read_pricing::spend_usage_cost_template())
        .unwrap();
    let reference = db.query_row("SELECT coalesce(sum(exact), 0),
        coalesce(sum(estimate) FILTER (WHERE NOT is_turn AND NOT cache_unknown AND exact IS NULL), 0),
        coalesce(sum(estimate) FILTER (WHERE is_turn AND NOT cache_unknown), 0),
        sum(tokens) FILTER (WHERE cache_unknown), sum(tokens) FILTER (WHERE usd IS NULL)
        FROM spend_usage_cost('1970-01-01', '1970-01-02', NULL,
            '{\"origin-a\":\"host-a\"}', NULL)", [], |row| {
            Ok((row.get::<_, f64>(0)?, row.get::<_, f64>(1)?, row.get::<_, f64>(2)?,
                row.get::<_, i64>(3)?, row.get::<_, i64>(4)?))
        }).unwrap();
    let request = spend_request(
        &[
            json!({"task_index": 0, "host": "host-a", "family": "manager",
        "opened": 0, "ended": 2 * DAY_MS}),
        ],
        r#"[{"machine_key":"origin-a","host":"host-a"}]"#,
    );
    let actual = run(&db, &request).remove(0);
    assert_eq!(actual.exact, reference.0);
    assert!((actual.proxy - reference.1).abs() < 1e-12);
    assert!((actual.listed - reference.2).abs() < 1e-12);
    assert_eq!((actual.cache, actual.unpriced), (reference.3, reference.4));
    assert_eq!(actual.priced, 0);
    assert_eq!(actual.exact, 0.0);
    assert_eq!(actual.proxy, 4.0);
    // Subscription turns intentionally price with prompt=0, so the 100k
    // Haiku threshold does not select the long-context digest rate. Of the
    // turn's 10 input tokens, 3 are cached and 7 use the fresh input rate.
    let subscription_base = (7.0 * 0.10 + 3.0 * 0.01 + 4.0 * 0.50) / 1_000_000.0;
    let subscription_long = (7.0 * 0.50 + 3.0 * 0.05 + 4.0 * 2.50) / 1_000_000.0;
    assert_eq!(actual.listed, subscription_base);
    assert_ne!(actual.listed, subscription_long);
    db.execute_batch(
        "ALTER TABLE fact_t3_run ADD COLUMN started_at TIMESTAMP;
        ALTER TABLE fact_t3_run ADD COLUMN status VARCHAR;",
    )
    .unwrap();
    let threads = query_rows(
        &db,
        &thread_request(
            0,
            2 * DAY_MS,
            r#"[{"machine_key":"origin-a","host":"host-a"}]"#,
            ("", ""),
        ),
        |row| {
            (
                row.get::<_, f64>(10).unwrap(),
                row.get::<_, f64>(11).unwrap(),
                row.get::<_, f64>(12).unwrap(),
                row.get::<_, i64>(8).unwrap(),
                row.get::<_, i64>(9).unwrap(),
            )
        },
    );
    assert_eq!(threads.iter().map(|row| row.0).sum::<f64>(), reference.0);
    assert!((threads.iter().map(|row| row.1).sum::<f64>() - reference.1).abs() < 1e-12);
    assert!((threads.iter().map(|row| row.2).sum::<f64>() - reference.2).abs() < 1e-12);
    assert_eq!(threads.iter().map(|row| row.3).sum::<i64>(), reference.3);
    assert_eq!(threads.iter().map(|row| row.4).sum::<i64>(), reference.4);
}

#[test]
fn oversized_families_are_capped_before_json_serialization() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    db.execute_batch(
        "INSERT INTO dim_t3_thread
        SELECT * REPLACE ('manager' AS thread_id, 'top_level' AS thread_role)
        FROM dim_t3_thread WHERE machine_key = ' Host-A ';
        INSERT INTO dim_t3_thread
        SELECT t.* REPLACE ('child-' || lpad(i::VARCHAR, 5, '0') AS thread_id,
            epoch_ms(i) AS updated_at, 'manager' AS parent_thread_id)
        FROM dim_t3_thread t CROSS JOIN range(10000) r(i)
        WHERE t.machine_key = ' Host-A ' AND t.thread_id = 'child';",
    )
    .unwrap();
    let request = spend_request(
        &[
            json!({"task_index": 0, "host": "host-a", "family": "manager",
        "opened": 0, "ended": 2 * DAY_MS}),
        ],
        "[]",
    );
    let rows = query_rows(&db, &request, |row| {
        (
            row.get::<_, String>(12).unwrap(),
            row.get::<_, i64>(14).unwrap(),
        )
    });
    let refs: Vec<Value> = serde_json::from_str(&rows[0].0).unwrap();
    assert_eq!(refs.len(), 128);
    assert_eq!(rows[0].1, 10003);
    assert_eq!(refs[0]["threadId"], "manager");
    assert_eq!(refs[1]["threadId"], "child-09999");
    assert!(rows[0].0.len() < 32 * 1024);
    let opening = message("task", 0);
    let evidence = TaskEvidence {
        replies: &Replies::new(),
        extracts: &Extracts::new(),
        waits: &[],
        threads: &Threads::default(),
        chief: None,
    };
    let mut task = lifecycle("task", ("host-a", &opening), "sample", &evidence, 100);
    task.thread_ref_count = rows[0].1 as u64;
    task.thread_refs = Arc::new(refs);
    assert_eq!(task.render()["threadRefCount"], 10003);
    assert_eq!(task.render()["threadRefsTruncated"], true);
}

#[test]
fn continuation_keeps_the_501st_thread_when_wall_clock_advances() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    db.execute_batch(
        "DELETE FROM dim_t3_thread;
        DELETE FROM fact_t3_run;
        DELETE FROM agg_task_usage;
        ALTER TABLE fact_t3_run ADD COLUMN started_at TIMESTAMP;
        ALTER TABLE fact_t3_run ADD COLUMN completed_at TIMESTAMP;
        ALTER TABLE fact_t3_run ADD COLUMN status VARCHAR;
        INSERT INTO dim_t3_thread
        SELECT 'host-a', 'thread-' || lpad(i::VARCHAR, 3, '0'), NULL, epoch_ms(0),
            '/work/project', 'org/project', NULL, 'top_level' FROM range(501) r(i);
        INSERT INTO fact_t3_run
        SELECT 'host-a', 'codex', NULL, thread_id, thread_id, 0, epoch_ms(0), epoch_ms(0),
            epoch_ms(1), 'completed' FROM dim_t3_thread;",
    )
    .unwrap();
    let first_now = DAY_MS;
    let first = thread_request(first_now - DAY_MS, first_now, "[]", ("", ""));
    let ids = |request: &Request| query_rows(&db, request, |row| row.get::<_, String>(1).unwrap());
    let page1 = ids(&first);
    assert_eq!(page1.len(), 500);
    let params = BTreeMap::from([
        ("asOfMs".into(), first_now.to_string()),
        ("afterHost".into(), "host-a".into()),
        ("afterThreadId".into(), page1[499].clone()),
    ]);
    let later_now = first_now + 60_000;
    let frozen_now = evaluation_time(&params, later_now).unwrap();
    let page2 = ids(&thread_request(
        frozen_now - DAY_MS,
        frozen_now,
        "[]",
        ("host-a", &page1[499]),
    ));
    assert_eq!(page2, ["thread-500"]);
    assert_eq!(
        page1
            .into_iter()
            .chain(page2)
            .collect::<BTreeSet<_>>()
            .len(),
        501
    );
    // A rolling cutoff would remove the run before the continuation request.
    assert!(
        ids(&thread_request(
            later_now - DAY_MS,
            later_now,
            "[]",
            ("", "")
        ))
        .is_empty()
    );
    db.execute_batch(
        "INSERT INTO dim_t3_thread VALUES
            ('host-0', 'z', NULL, epoch_ms(0), '/work/project', 'org/project', NULL, 'top_level'),
            ('host-b', 'a', NULL, epoch_ms(0), '/work/project', 'org/project', NULL, 'top_level');
         INSERT INTO fact_t3_run
         SELECT machine_key, 'codex', NULL, thread_id, thread_id, 0, epoch_ms(0), epoch_ms(0),
             epoch_ms(1), 'completed' FROM dim_t3_thread WHERE machine_key <> 'host-a';",
    )
    .unwrap();
    let across_hosts = query_rows(
        &db,
        &thread_request(0, first_now, "[]", ("host-a", "thread-499")),
        |row| {
            (
                row.get::<_, String>(0).unwrap(),
                row.get::<_, String>(1).unwrap(),
            )
        },
    );
    assert_eq!(
        across_hosts,
        [
            ("host-a".to_owned(), "thread-500".to_owned()),
            ("host-b".to_owned(), "a".to_owned())
        ]
    );
    assert!(
        evaluation_time(
            &BTreeMap::from([("afterTaskId".into(), "task".into())]),
            later_now
        )
        .is_err()
    );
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
            assert!((a.proxy - b.proxy).abs() < 1e-9, "{a:?} vs {b:?}");
            assert!((a.listed - b.listed).abs() < 1e-9);
            assert_eq!(
                (a.cache, a.unpriced, a.metered_rows, a.subscription_rows),
                (b.cache, b.unpriced, b.metered_rows, b.subscription_rows)
            );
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
    assert!((first[0].proxy - 0.3).abs() < 1e-9);

    assert!((first[0].listed - 0.28).abs() < 1e-9);
    assert_eq!((first[0].cache, first[0].unpriced), (5, 10));
    assert_eq!((first[0].metered_rows, first[0].subscription_rows), (6, 2));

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
    assert!((after[0].proxy - 0.3).abs() < 1e-9);
}

#[test]
fn task_rate_families_preserve_all_token_components() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(
        "DELETE FROM dim_price;
         DELETE FROM agg_task_usage WHERE attributed_at <> epoch_ms(86399998);
         UPDATE agg_task_usage SET model_key = 'reasoning', model_alias = 'reasoning',
             input_tokens = 1000000, output_tokens = 1000000, cache_read_tokens = 1000000,
             cache_write_5m_tokens = 1000000, cache_write_1h_tokens = 1000000, tokens = 5000000;
         INSERT INTO dim_price
         SELECT 'openai', 'reasoning', 'reasoning', false, NULL, kind, tier, 100,
                base * factor, epoch_ms(0), NULL, speed, 'fast_rates', NULL, 'available', 'fixture'
         FROM (VALUES ('input', 2.0), ('output', 3.0), ('cache_read', 0.5),
                      ('cache_write_5m', 2.5), ('cache_write_1h', 4.0)) k(kind, base)
         CROSS JOIN (VALUES (NULL, NULL, 1), (NULL, 'long_context', 2),
                            ('fast', NULL, 10), ('fast', 'long_context', 20)) r(speed, tier, factor);",
    )
    .unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    let request = spend_request(
        &[
            json!({"task_index": 0, "host": "host-a", "family": "manager",
            "opened": 86399998, "ended": 86399998}),
        ],
        r#"[{"machine_key":"origin-a","host":"host-a"}]"#,
    );
    semon_asi::query::check_sql(&db, &request.query).unwrap();
    for (speed, mode, prompt, expected) in [
        (None, "fast_rates", 100, 12.0),
        (None, "fast_rates", 101, 24.0),
        (Some("fast"), "fast_rates", 100, 120.0),
        (Some("fast"), "fast_rates", 101, 240.0),
        (Some("fast"), "fast_multiplier", 100, 36.0),
        (Some("fast"), "fast_multiplier", 101, 72.0),
        (Some("fast"), "standard", 100, 0.0),
    ] {
        db.execute(
            "UPDATE agg_task_usage SET speed = ?, prompt_size_tokens = ?",
            semon_asi::read_pricing::params![speed, prompt],
        )
        .unwrap();
        db.execute(
            "UPDATE dim_price SET fast_mode = ?, fast_multiplier = 3",
            [mode],
        )
        .unwrap();
        let result = run(&db, &request).remove(0);
        assert_eq!(result.exact, expected, "{speed:?}, {mode}, {prompt}");
        assert_eq!(result.rows, 1);
    }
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
        assert_eq!(row.proxy, 0.0);
        assert_eq!(row.listed, 0.0);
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

#[test]
fn thread_spend_preserves_child_units_and_root_overhead() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    // Copy only the native step: the partial turn also has 4 fresh input tokens.
    db.execute_batch("ALTER TABLE fact_t3_run ADD COLUMN started_at TIMESTAMP;
        ALTER TABLE fact_t3_run ADD COLUMN completed_at TIMESTAMP;
        ALTER TABLE fact_t3_run ADD COLUMN status VARCHAR;
        UPDATE fact_t3_run SET started_at = requested_at, completed_at = requested_at, status = 'completed';
        INSERT INTO dim_t3_thread SELECT * REPLACE ('manager' AS thread_id, 'top_level' AS thread_role)
            FROM dim_t3_thread WHERE thread_id = 'child' AND machine_key = ' Host-A ';
        INSERT INTO fact_t3_run SELECT * REPLACE ('manager' AS thread_id, 'root-native' AS native_session_id,
            'root-run' AS run_id, epoch_ms(129600001) AS requested_at,
            epoch_ms(129600001) AS completed_at)
            FROM fact_t3_run WHERE run_id = 'new';
        INSERT INTO agg_task_usage SELECT * REPLACE ('root-native' AS native_session_id,
            20 AS input_tokens, 20 AS tokens, epoch_ms(129600001) AS attributed_at,
            epoch_ms(129600001) AS as_of) FROM agg_task_usage WHERE NOT is_turn AND input_tokens = 4;").unwrap();
    let request = thread_request(
        86_399_998,
        129_600_003,
        r#"[{"machine_key":"origin-a","host":"host-a"}]"#,
        ("", ""),
    );
    assert!(request.query.len() <= semon_asi::query::MAX_SQL_BYTES);
    semon_asi::query::check_sql(&db, &request.query).unwrap();
    let mut stmt = db.prepare(&request.query).unwrap();
    for (index, param) in request.params.iter().enumerate() {
        match param {
            Value::String(value) => stmt.raw_bind_parameter(index + 1, value),
            Value::Number(value) => stmt.raw_bind_parameter(index + 1, value.as_i64().unwrap()),
            _ => unreachable!(),
        }
        .unwrap();
    }
    stmt.raw_execute().unwrap();
    let mut cursor = stmt.raw_query();
    let mut totals = LaneSpend::default();
    let mut seen = BTreeSet::new();
    while let Some(row) = cursor.next().unwrap() {
        let host: String = row.get(0).unwrap();
        let thread: String = row.get(1).unwrap();
        let root: String = row.get(2).unwrap();
        let role: String = row.get(4).unwrap();
        let linked: bool = row.get(5).unwrap();
        assert!(seen.insert((host.clone(), thread.clone())));
        let spend = Spend {
            tokens: row.get::<_, i64>(6).unwrap() as u64,
            priced_tokens: row.get::<_, i64>(7).unwrap() as u64,
            cache_unknown_tokens: row.get::<_, i64>(8).unwrap() as u64,
            unpriced_tokens: row.get::<_, i64>(9).unwrap() as u64,
            metered_exact_usd: row.get(10).unwrap(),
            metered_proxy_usd: row.get(11).unwrap(),
            subscription_list_usd: row.get(12).unwrap(),
            metered_usage_rows: row.get::<_, i64>(13).unwrap() as u64,
            subscription_usage_rows: row.get::<_, i64>(14).unwrap() as u64,
            ..Spend::default()
        };
        assert_eq!(root, "manager");
        if host == "host-a" && thread == "child" {
            assert_eq!(role, "delegated_child");
            assert_eq!(spend.tokens, 32);
            assert!(linked);
            assert_eq!(spend.coverage(), "partial");
        }
        if thread == "manager" {
            assert_eq!(role, "root");
            assert_eq!(spend.tokens, 20);
            assert_eq!(spend.metered_exact_usd, 4.0);
        }
        totals.add(&spend, role == "delegated_child", linked);
    }
    assert_eq!(seen.len(), 5);
    let report = totals.render();
    assert_eq!(report["threadCount"], 5);
    assert_eq!(report["delegatedChildThreadCount"], 4);
    assert_eq!(report["rootThreadCount"], 1);
    assert_eq!(report["rootOverheadSpend"]["tokens"], 20);
    assert_eq!(report["delegatedChildSpend"]["tokens"], 84);
    assert_eq!(report["unlinkedThreadCount"], 1);
    assert!(report["coverageShares"]["unpriced"]["meteredExactUsd"].is_null());
}

#[test]
fn task_refs_are_deduplicated_and_windows_are_diagnostic() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    db.execute_batch(
        "INSERT INTO dim_t3_thread SELECT * FROM dim_t3_thread;
        UPDATE dim_t3_thread SET parent_thread_id = 'manager' WHERE thread_id = 'child';",
    )
    .unwrap();
    let request = spend_request(
        &[
            json!({"task_index": 0, "host": "host-a", "family": "manager",
        "opened": 86_399_998, "ended": 129_600_002}),
        ],
        r#"[{"machine_key":"origin-a","host":"host-a"}]"#,
    );
    semon_asi::query::check_sql(&db, &request.query).unwrap();
    let mut stmt = db.prepare(&request.query).unwrap();
    for (index, param) in request.params.iter().enumerate() {
        stmt.raw_bind_parameter(index + 1, param.as_str().unwrap())
            .unwrap();
    }
    stmt.raw_execute().unwrap();
    let mut cursor = stmt.raw_query();
    let row = cursor.next().unwrap().unwrap();
    let refs: Vec<Value> = serde_json::from_str(&row.get::<_, String>(12).unwrap()).unwrap();
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[1]["threadId"], "child");
    assert_eq!(refs[1]["parentThreadId"], "manager");
    assert_eq!(refs[1]["threadRole"], "delegated_child");
    let opening = message("task", 0);
    let evidence = TaskEvidence {
        replies: &Replies::new(),
        extracts: &Extracts::new(),
        waits: &[],
        threads: &Threads::default(),
        chief: None,
    };
    let mut task = lifecycle("task", ("host-a", &opening), "sample", &evidence, 100);
    task.thread_ref_count = refs.len() as u64;
    task.thread_refs = Arc::new(refs);
    task.native_linked = true;
    task.overlap = true;
    let rendered = task.render();
    assert_eq!(rendered["rootThreadId"], "manager");
    assert_eq!(
        rendered["attribution"],
        json!({"method": "thread_family_window", "diagnosticOnly": true,
        "overlap": true, "nativeSessionLinked": true})
    );
    assert_eq!(rendered["threadRefs"].as_array().unwrap().len(), 2);
}

#[test]
fn coverage_and_rollups_keep_all_money_classes_separate() {
    let mut spend = Spend::default();
    assert_eq!(spend.coverage(), "none");
    spend.metered_usage_rows = 1;
    spend.tokens = 10;
    spend.unpriced_tokens = 10;
    assert_eq!(spend.coverage(), "unpriced");
    spend.unpriced_tokens = 0;
    spend.priced_tokens = 10;
    assert_eq!(spend.coverage(), "complete");
    spend.cache_unknown_tokens = 10;
    assert_eq!(spend.coverage(), "partial");
    spend.metered_exact_usd = 1.0;
    spend.metered_proxy_usd = 2.0;
    spend.subscription_list_usd = 30.0;
    let mut total = Spend::default();
    total.add(&spend);
    total.add(&spend);
    let rendered = json!(total);
    assert_eq!(rendered["meteredExactUsd"], 2.0);
    assert_eq!(rendered["meteredProxyUsd"], 4.0);
    assert_eq!(rendered["subscriptionListUsd"], 60.0);
    assert_eq!(rendered.as_object().unwrap().len(), 10);
}

#[test]
fn thread_sql_and_response_pages_have_independent_bounds() {
    let request = thread_request(DAY_MS, 2 * DAY_MS, "[]", ("host-a", "thread-500"));
    assert_eq!(request.limit, 501);
    assert!(request.max_bytes < semon_asi::query::MAX_RESPONSE_BYTES);
    assert_eq!(request.params[5], "host-a");
    assert_eq!(request.params[6], "thread-500");
    assert!(request.query.contains("LIMIT 500"));
    assert!(request.query.contains("GROUP BY host, thread_id"));
    assert!(
        request
            .query
            .contains("u.at_ms >= since_ms AND u.at_ms < now_ms")
    );
    assert_eq!(request.params[2], "1970-01-02");
    assert_eq!(request.params[3], "1970-01-03");
}

#[test]
fn repeated_family_refs_bound_task_pages_by_bytes() {
    let opening = message("task", 0);
    let evidence = TaskEvidence {
        replies: &Replies::new(),
        extracts: &Extracts::new(),
        waits: &[],
        threads: &Threads::default(),
        chief: None,
    };
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let mut task = lifecycle("task", ("host-a", &opening), "sample", &evidence, 100);
            task.thread_refs = Arc::new(
                (0..4_000)
                    .map(|i| {
                        json!({"host": "host-a", "threadId": format!("child-{i}"),
            "parentThreadId": "root-demo", "threadRole": "delegated_child"})
                    })
                    .collect(),
            );
            task
        })
        .collect();
    let length = task_page_len(&tasks);
    assert_eq!(length, 2);
    let bytes: usize = tasks[..length]
        .iter()
        .map(|task| serde_json::to_vec(&task.render()).unwrap().len())
        .sum();
    assert!(bytes <= 1024 * 1024);
    assert_eq!(task_page_len(&[]), 0);
}

#[test]
fn documented_payload_matches_current_spend_and_thread_contracts() {
    let doc = include_str!("../../../docs/reference/analytics-tasks.md");
    let example = doc
        .split("```json\n")
        .nth(1)
        .unwrap()
        .split("\n```")
        .next()
        .unwrap();
    let payload: Value = serde_json::from_str(example).unwrap();
    assert_eq!(payload["schema"], "semon-analytics-tasks/v2");
    assert_eq!(payload["taskRollupScope"], "page");
    assert_eq!(payload["windowEndMs"], payload["asOfMs"]);
    assert_eq!(payload["pagination"]["threads"]["nextCursor"], Value::Null);
    for thread in payload["threads"].as_array().unwrap() {
        let spend: Spend = serde_json::from_value(thread["spend"].clone()).unwrap();
        assert_eq!(thread["costAttributionCoverage"], spend.coverage());
        assert!(matches!(
            thread["threadRole"].as_str(),
            Some("root" | "delegated_child")
        ));
        assert_eq!(thread["spend"].as_object().unwrap().len(), 10);
    }
    for task in payload["tasks"].as_array().unwrap() {
        assert_eq!(
            task["threadRefCount"],
            task["threadRefs"].as_array().unwrap().len()
        );
        assert_eq!(task["threadRefsTruncated"], false);
        assert_eq!(task["attribution"]["diagnosticOnly"], true);
        assert_eq!(task["attribution"]["method"], "thread_family_window");
        let _: Spend = serde_json::from_value(task["spend"].clone()).unwrap();
    }
}

fn thread_fixture() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(FIXTURE).unwrap();
    db.execute_batch(&format!("CREATE VIEW v_price_wide AS {V_PRICE_WIDE_SQL}"))
        .unwrap();
    db.execute_batch("ALTER TABLE fact_t3_run ADD COLUMN started_at TIMESTAMP;
        ALTER TABLE fact_t3_run ADD COLUMN completed_at TIMESTAMP;
        ALTER TABLE fact_t3_run ADD COLUMN status VARCHAR;
        UPDATE fact_t3_run SET completed_at = requested_at, status = 'completed';
        INSERT INTO agg_task_usage SELECT * REPLACE (
            attributed_at + INTERVAL 1 DAY AS attributed_at,
            as_of + INTERVAL 1 DAY AS as_of, '1970-01-03' AS dt)
        FROM agg_task_usage WHERE dt = '1970-01-02';
        INSERT INTO agg_task_usage SELECT * REPLACE (
            attributed_at + INTERVAL 2 DAY AS attributed_at,
            as_of + INTERVAL 2 DAY AS as_of, '1970-01-04' AS dt)
        FROM agg_task_usage WHERE dt = '1970-01-02';
        INSERT INTO dim_t3_thread SELECT * REPLACE ('idle' AS thread_id, 'idle' AS root_thread_id,
            'top_level' AS thread_role) FROM dim_t3_thread WHERE thread_id = 'agy';
        INSERT INTO fact_t3_run SELECT * REPLACE ('idle' AS thread_id, NULL::VARCHAR AS native_session_id,
            'idle-run' AS run_id, 'running' AS status, NULL::TIMESTAMP AS completed_at)
        FROM fact_t3_run WHERE run_id = 'new';
        INSERT INTO fact_t3_run SELECT * FROM fact_t3_run WHERE run_id = 'idle-run';").unwrap();
    db
}

fn thread_query(db: &Connection, request: &Request) -> QueryResult {
    assert!(request.query.len() <= semon_asi::query::MAX_SQL_BYTES);
    assert!(
        request
            .params
            .iter()
            .all(|value| matches!(value, Value::Null | Value::String(_) | Value::Number(_)))
    );
    semon_asi::query::check_sql(db, &request.query).unwrap();
    let rows: Vec<Vec<Value>> = query_rows(db, request, |row| {
        let string = |i: usize| json!(row.get::<_, Option<String>>(i).unwrap());
        let number = |i: usize| json!(row.get::<_, i64>(i).unwrap());
        if request.query.contains("FROM families f LEFT JOIN") {
            (0..7)
                .map(string)
                .chain([
                    json!(row.get::<_, bool>(7).unwrap()),
                    json!(row.get::<_, bool>(8).unwrap()),
                ])
                .collect()
        } else if request.query.contains("FROM native_links\nWHERE") {
            (0..4).map(string).collect()
        } else {
            vec![
                string(0),
                string(1),
                json!(row.get::<_, bool>(2).unwrap()),
                string(3),
                string(4),
                number(5),
                number(6),
                number(7),
                number(8),
                json!(row.get::<_, f64>(9).unwrap()),
                json!(row.get::<_, f64>(10).unwrap()),
                json!(row.get::<_, f64>(11).unwrap()),
                number(12),
                number(13),
            ]
        }
    });
    QueryResult {
        asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
        snapshot: "fixture".into(),
        row_count: rows.len(),
        rows,
        columns: Vec::new(),
        truncated: false,
        elapsed_ms: 0,
        data_notice: String::new(),
    }
}

fn direct_threads(db: &Connection, since: i64, now: i64, hosts: &str) -> ThreadTotals {
    let mut totals = BTreeMap::new();
    let mut after = (String::new(), String::new());
    loop {
        let rows = query_rows(
            db,
            &thread_request(since, now, hosts, (&after.0, &after.1)),
            |row| {
                let string = |i: usize| json!(row.get::<_, Option<String>>(i).unwrap());
                let key = (
                    row.get::<_, String>(0).unwrap(),
                    row.get::<_, String>(1).unwrap(),
                );
                let metadata = [
                    string(2),
                    string(3),
                    string(4),
                    string(15),
                    string(16),
                    json!(row.get::<_, bool>(5).unwrap()),
                    Value::Null,
                ];
                let spend = Spend {
                    tokens: row.get::<_, i64>(6).unwrap() as u64,
                    priced_tokens: row.get::<_, i64>(7).unwrap() as u64,
                    cache_unknown_tokens: row.get::<_, i64>(8).unwrap() as u64,
                    unpriced_tokens: row.get::<_, i64>(9).unwrap() as u64,
                    metered_exact_usd: row.get(10).unwrap(),
                    metered_proxy_usd: row.get(11).unwrap(),
                    subscription_list_usd: row.get(12).unwrap(),
                    metered_usage_rows: row.get::<_, i64>(13).unwrap() as u64,
                    subscription_usage_rows: row.get::<_, i64>(14).unwrap() as u64,
                    ..Spend::default()
                };
                (key, (metadata, spend))
            },
        );
        let size = rows.len();
        for (key, value) in rows {
            after = key.clone();
            totals.insert(key, value);
        }
        if size < THREAD_BATCH {
            break;
        }
    }
    totals
}

fn assert_thread_parity(actual: &ThreadTotals, expected: &ThreadTotals) {
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    let mut actual_lane = LaneSpend::default();
    let mut expected_lane = LaneSpend::default();
    for (key, (metadata, spend)) in actual {
        let (reference_metadata, reference) = &expected[key];
        assert_eq!(&metadata[..6], &reference_metadata[..6]);
        let mut actual = json!(spend);
        let mut expected = json!(reference);
        // Daily regrouping can change DOUBLE sum order; integer fields remain exact.
        for field in ["meteredExactUsd", "meteredProxyUsd", "subscriptionListUsd"] {
            assert!(
                (actual[field].as_f64().unwrap() - expected[field].as_f64().unwrap()).abs() <= 1e-9,
                "{key:?} {field}: {} != {}",
                actual[field],
                expected[field]
            );
            actual.as_object_mut().unwrap().remove(field);
            expected.as_object_mut().unwrap().remove(field);
        }
        assert_eq!(actual, expected);
        actual_lane.add(spend, metadata[2] == "delegated_child", metadata[5] == true);
        expected_lane.add(
            reference,
            reference_metadata[2] == "delegated_child",
            reference_metadata[5] == true,
        );
    }
    for field in [
        "threadCount",
        "delegatedChildThreadCount",
        "rootThreadCount",
        "unlinkedThreadCount",
        "unpricedThreadCount",
    ] {
        assert_eq!(actual_lane.render()[field], expected_lane.render()[field]);
    }
    // Public ordering, page boundaries and continuation keys remain identical.
    let cursors = |rows: &ThreadTotals| {
        rows.keys()
            .collect::<Vec<_>>()
            .chunks(THREAD_BATCH)
            .map(|page| (**page.last().unwrap()).clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(cursors(actual), cursors(expected));
}

#[test]
fn thread_daily_slices_match_single_window_and_deduplicate_active_threads() {
    let db = thread_fixture();
    let since = DAY_MS / 2;
    let now = 3 * DAY_MS + DAY_MS / 2;
    let hosts = r#"[{"machine_key":"origin-a","host":"host-a"}]"#;
    let cache = TaskCache::default();
    let actual = thread_totals(&cache, &Manifest::empty(), since, now, hosts, |request| {
        Ok(thread_query(&db, request))
    })
    .unwrap();
    assert_thread_parity(&actual, &direct_threads(&db, since, now, hosts));
    let idle = &actual[&("host-a".into(), "idle".into())];
    assert_eq!(idle.1.tokens, 0);
    assert_eq!(
        idle.1.metered_usage_rows + idle.1.subscription_usage_rows,
        0
    );
    assert_eq!(cache.thread_days.lock().unwrap().len(), 2);
}

#[test]
fn closed_usage_survives_lineage_ticks_and_reflects_latest_metadata_and_links() {
    let db = thread_fixture();
    let cache = TaskCache::default();
    let mut manifest = Manifest::empty();
    let hosts = r#"[{"machine_key":"origin-a","host":"host-a"}]"#;
    let run = |manifest: &Manifest, expected_days: usize| {
        let calls = std::cell::Cell::new(0);
        let totals = thread_totals(
            &cache,
            manifest,
            DAY_MS / 2,
            3 * DAY_MS + DAY_MS / 2,
            hosts,
            |request| {
                if request.query.contains("FROM grouped")
                    && request.params[2].as_str().unwrap().contains("1970-01-02")
                {
                    calls.set(calls.get() + 1);
                }
                Ok(thread_query(&db, request))
            },
        )
        .unwrap();
        assert_eq!(calls.get(), expected_days);
        assert_thread_parity(
            &totals,
            &direct_threads(&db, DAY_MS / 2, 3 * DAY_MS + DAY_MS / 2, hosts),
        );
        totals
    };
    run(&manifest, 1);
    db.execute_batch(
        "UPDATE dim_t3_thread SET root_thread_id = 'new-root',
        parent_thread_id = 'new-parent', workspace_root = '/work/updated', repo_key = 'org/updated',
        updated_at = epoch_ms(1) WHERE thread_id = 'child';
        INSERT INTO fact_t3_run SELECT * REPLACE ('outside' AS thread_id, 'latest' AS run_id,
            epoch_ms(250000000) AS requested_at, epoch_ms(250000000) AS completed_at)
        FROM fact_t3_run WHERE run_id = 'new';",
    )
    .unwrap();
    manifest.generation += 1;
    manifest.global_files = vec![
        day_file("dim_t3_thread", "dim_t3_thread/new.parquet"),
        day_file("fact_t3_run", "fact_t3_run/new.parquet"),
    ];
    let updated = run(&manifest, 0);
    let child = &updated[&("host-a".into(), "child".into())].0;
    assert_eq!(child[0], "new-root");
    assert_eq!(child[1], "new-parent");
    assert_eq!(child[3], "/work/updated");
    assert_eq!(child[4], "org/updated");
}

fn day_file(table: &str, path: &str) -> semon_asi::FileEntry {
    super::tests::published(table, path, 1)
}

#[test]
fn closed_day_usage_invalidates_only_for_its_usage_hosts_and_pricing_inputs() {
    let db = thread_fixture();
    let cache = TaskCache::default();
    let mut manifest = Manifest::empty();
    for (table, path) in [
        ("agg_task_usage", "agg_task_usage/dt=1970-01-02/g1.parquet"),
        ("agg_task_usage", "agg_task_usage/dt=1970-01-03/g1.parquet"),
        ("dim_machine", "dim_machine/g1.parquet"),
        ("dim_price", "dim_price/g1.parquet"),
        ("dim_price_override", "dim_price_override/g1.parquet"),
    ] {
        manifest.global_files.push(day_file(table, path));
    }
    let run = |manifest: &Manifest, hosts: &str, expected: usize| {
        let calls = std::cell::Cell::new(0);
        thread_day(
            &cache,
            manifest,
            DAY_MS,
            2 * DAY_MS,
            hosts,
            true,
            &|request| {
                calls.set(calls.get() + 1);
                Ok(thread_query(&db, request))
            },
        )
        .unwrap();
        assert_eq!(calls.get(), expected);
    };
    run(&manifest, "[]", 1);
    run(&manifest, "[]", 0);
    manifest.generation += 1;
    manifest.global_files[1].generation += 1; // Another UTC day is independent.
    run(&manifest, "[]", 0);
    for index in [0, 2, 3, 4] {
        manifest.global_files[index].generation += 1;
        run(&manifest, "[]", 1);
        run(&manifest, "[]", 0);
    }
    manifest.active_price_version = Some("new-price".into());
    run(&manifest, "[]", 1);
    run(&manifest, "[]", 0);
    run(
        &manifest,
        r#"[{"machine_key":"origin-a","host":"host-a"}]"#,
        1,
    );
}

#[test]
fn thread_internal_keysets_cross_worker_batches_without_losing_public_cursors() {
    let db = thread_fixture();
    db.execute_batch(
        "INSERT INTO dim_t3_thread
        SELECT t.* REPLACE ('bulk-' || lpad(i::VARCHAR, 5, '0') AS thread_id)
        FROM dim_t3_thread t CROSS JOIN range(4001) r(i)
        WHERE t.thread_id = 'child' AND t.machine_key = ' Host-A ';
        INSERT INTO fact_t3_run
        SELECT t.* REPLACE ('bulk-' || lpad(i::VARCHAR, 5, '0') AS thread_id,
            'bulk-' || lpad(i::VARCHAR, 5, '0') AS native_session_id,
            'bulk-' || lpad(i::VARCHAR, 5, '0') AS run_id)
        FROM fact_t3_run t CROSS JOIN range(4001) r(i) WHERE t.run_id = 'new';
        INSERT INTO agg_task_usage
        SELECT u.* REPLACE ('bulk-' || lpad(i::VARCHAR, 5, '0') AS native_session_id)
        FROM agg_task_usage u CROSS JOIN range(4001) r(i)
        WHERE NOT u.is_turn AND u.input_tokens = 4 AND u.dt = '1970-01-01';
        INSERT INTO agg_task_usage SELECT * REPLACE (
            attributed_at + INTERVAL 1 DAY AS attributed_at,
            as_of + INTERVAL 1 DAY AS as_of, '1970-01-02' AS dt)
        FROM agg_task_usage WHERE dt = '1970-01-01' AND native_session_id LIKE 'bulk-%';",
    )
    .unwrap();
    let hosts = r#"[{"machine_key":"origin-a","host":"host-a"}]"#;
    let requests = std::cell::RefCell::new(Vec::new());
    let actual = thread_totals(
        &TaskCache::default(),
        &Manifest::empty(),
        0,
        2 * DAY_MS,
        hosts,
        |request| {
            if request.query.contains("FROM families f LEFT JOIN") {
                assert_eq!(request.limit, THREAD_FAMILY_BATCH);
            } else {
                assert_eq!(request.limit, THREAD_SQL_BATCH + 1);
            }
            assert!(request.max_bytes < semon_asi::query::MAX_RESPONSE_BYTES);
            let result = thread_query(&db, request);
            assert!(result.rows.len() <= request.limit);
            requests.borrow_mut().push(result.rows.len());
            Ok(result)
        },
    )
    .unwrap();
    assert!(
        requests
            .borrow()
            .iter()
            .filter(|size| **size == THREAD_SQL_BATCH)
            .count()
            >= 2
    );
    assert!(
        requests
            .borrow()
            .iter()
            .filter(|size| **size == THREAD_FAMILY_BATCH)
            .count()
            >= 8
    );
    assert_eq!(
        actual
            .keys()
            .filter(|(_, id)| id.starts_with("bulk-"))
            .count(),
        4001
    );
    assert_thread_parity(&actual, &direct_threads(&db, 0, 2 * DAY_MS, hosts));
}

#[test]
fn thread_families_long_paths_fit_worker_wire_budget_across_pages() {
    let db = thread_fixture();
    db.execute_batch(
        "INSERT INTO dim_t3_thread
         SELECT t.* REPLACE (
             'bulk-' || lpad(i::VARCHAR, 5, '0') AS thread_id,
             'bulk-' || lpad(i::VARCHAR, 5, '0') AS root_thread_id,
             repeat('x', 1100) AS workspace_root,
             'top_level' AS thread_role)
         FROM dim_t3_thread t CROSS JOIN range(4100) r(i)
         WHERE t.thread_id = 'agy' AND t.machine_key = 'host-a';
         INSERT INTO fact_t3_run
         SELECT t.* REPLACE (
             'bulk-' || lpad(i::VARCHAR, 5, '0') AS thread_id,
             'bulk-' || lpad(i::VARCHAR, 5, '0') AS native_session_id,
             'bulk-' || lpad(i::VARCHAR, 5, '0') AS run_id)
         FROM fact_t3_run t CROSS JOIN range(4100) r(i)
         WHERE t.run_id = 'new';",
    )
    .unwrap();

    let requests = std::cell::Cell::new(0);
    let rows = std::cell::Cell::new(0);
    let families = thread_totals(
        &TaskCache::default(),
        &Manifest::empty(),
        0,
        DAY_MS,
        "[]",
        |request| {
            let result = semon_asi::query::execute_snapshot(
                &db,
                &Manifest::empty(),
                request,
                std::time::Instant::now(),
            )
            .map_err(|failure| ReportError::Unavailable(unavailable(&failure.error.code)))?;
            if request.query.contains("FROM families f LEFT JOIN") {
                assert_eq!(request.limit, 500);
                assert!(!result.truncated);
                assert!(result.rows.len() <= request.limit);
                let bytes = serde_json::to_vec(&result).unwrap().len();
                assert!(
                    bytes <= request.max_bytes,
                    "worker response used {bytes} bytes"
                );
                requests.set(requests.get() + 1);
                rows.set(rows.get() + result.rows.len());
                Ok(result)
            } else {
                Ok(result)
            }
        },
    )
    .unwrap();

    assert_eq!(requests.get(), 9);
    assert_eq!(rows.get(), 4106);
    assert_eq!(
        families
            .keys()
            .filter(|(_, id)| id.starts_with("bulk-"))
            .count(),
        4100
    );
}

#[test]
fn thread_day_cache_bounds_empty_days_and_keeps_partial_boundaries_live() {
    let cache = TaskCache::default();
    let manifest = Manifest::empty();
    let calls = std::cell::Cell::new(0);
    let query = |_: &Request| {
        calls.set(calls.get() + 1);
        Ok(QueryResult {
            asi_schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
            snapshot: "fixture".into(),
            row_count: 0,
            rows: Vec::new(),
            columns: Vec::new(),
            truncated: false,
            elapsed_ms: 0,
            data_notice: String::new(),
        })
    };
    let first = thread_day(&cache, &manifest, 0, DAY_MS, "[]", true, &query).unwrap();
    let hit = thread_day(&cache, &manifest, 0, DAY_MS, "[]", true, &query).unwrap();
    assert!(Arc::ptr_eq(&first, &hit));
    assert_eq!(calls.get(), 1);
    for day in 1..129 {
        thread_day(
            &cache,
            &manifest,
            day * DAY_MS,
            (day + 1) * DAY_MS,
            "[]",
            true,
            &query,
        )
        .unwrap();
    }
    assert_eq!(cache.thread_days.lock().unwrap().len(), 128);
    thread_day(&cache, &manifest, 0, DAY_MS, "[]", true, &query).unwrap();
    assert_eq!(calls.get(), 130);
    for _ in 0..2 {
        thread_day(&cache, &manifest, 1, DAY_MS, "[]", false, &query).unwrap();
    }
    assert_eq!(calls.get(), 132);
    assert_eq!(cache.thread_days.lock().unwrap().len(), 128);
}

#[test]
fn published_usage_skips_absent_closed_and_partial_days_without_queries() {
    let cache = TaskCache::default();
    let mut manifest = Manifest::empty();
    manifest.global_files.push(day_file(
        "agg_task_usage",
        "agg_task_usage/dt=1970-02-01/g1.parquet",
    ));
    for (start, end, closed) in [
        (0, DAY_MS, true),
        (DAY_MS / 2, DAY_MS, false),
        (DAY_MS, DAY_MS + DAY_MS / 2, false),
    ] {
        let rows = thread_day(&cache, &manifest, start, end, "[]", closed, &|_| {
            panic!("absent partitions must not query DuckDB");
        })
        .unwrap();
        assert!(rows.is_empty());
    }
    assert!(cache.thread_days.lock().unwrap().is_empty());
    let db = thread_fixture();
    let calls = std::cell::Cell::new(0);
    thread_totals(
        &cache,
        &manifest,
        DAY_MS / 2,
        30 * DAY_MS + DAY_MS / 2,
        "[]",
        |request| {
            assert!(!request.query.contains("FROM grouped"));
            calls.set(calls.get() + 1);
            Ok(thread_query(&db, request))
        },
    )
    .unwrap();
    // Family and native-link queries remain, but none of the 31 dates query usage.
    assert_eq!(calls.get(), 2);
}

#[test]
fn missing_closed_days_batch_and_cache_individually_across_windows() {
    let db = thread_fixture();
    let cache = TaskCache::default();
    let manifest = Manifest::empty();
    let hosts = "[]";
    let run = |since, now, expected: Vec<Vec<&str>>| {
        let requested = std::cell::RefCell::new(Vec::new());
        let actual = thread_totals(&cache, &manifest, since, now, hosts, |request| {
            if request.query.contains("FROM grouped") {
                requested.borrow_mut().push(
                    serde_json::from_str::<Vec<String>>(request.params[2].as_str().unwrap())
                        .unwrap(),
                );
            }
            Ok(thread_query(&db, request))
        })
        .unwrap();
        assert_eq!(*requested.borrow(), expected);
        assert_thread_parity(&actual, &direct_threads(&db, since, now, hosts));
    };
    run(
        0,
        5 * DAY_MS,
        vec![vec![
            "1970-01-01",
            "1970-01-02",
            "1970-01-03",
            "1970-01-04",
            "1970-01-05",
        ]],
    );
    {
        let entries = cache.thread_days.lock().unwrap();
        assert_eq!(entries.len(), 5);
        assert!(
            entries
                .iter()
                .find(|entry| entry.key.dt == "1970-01-05")
                .unwrap()
                .rows
                .is_empty()
        );
    }
    run(0, 5 * DAY_MS + DAY_MS / 2, vec![vec!["1970-01-06"]]);
    run(0, 5 * DAY_MS + DAY_MS / 2 + 1, vec![vec!["1970-01-06"]]);
    run(DAY_MS, 5 * DAY_MS, vec![]);
    assert_eq!(cache.thread_days.lock().unwrap().len(), 5);
}

#[test]
fn batched_closed_days_exclude_absent_partitions_and_refresh_one_changed_day() {
    let db = thread_fixture();
    // Match the published manifest: boundary dates have no usage files.
    db.execute_batch("DELETE FROM agg_task_usage WHERE dt NOT IN ('1970-01-02', '1970-01-03');")
        .unwrap();
    let cache = TaskCache::default();
    let mut manifest = Manifest::empty();
    manifest.global_files = vec![
        day_file("agg_task_usage", "agg_task_usage/dt=1970-01-02/g1.parquet"),
        day_file("agg_task_usage", "agg_task_usage/dt=1970-01-03/g1.parquet"),
    ];
    let run = |manifest: &Manifest, expected: Vec<Vec<&str>>| {
        let requested = std::cell::RefCell::new(Vec::new());
        let actual = thread_totals(
            &cache,
            manifest,
            DAY_MS / 2,
            3 * DAY_MS + DAY_MS / 2,
            "[]",
            |request| {
                if request.query.contains("FROM grouped") {
                    requested.borrow_mut().push(
                        serde_json::from_str::<Vec<String>>(request.params[2].as_str().unwrap())
                            .unwrap(),
                    );
                }
                Ok(thread_query(&db, request))
            },
        )
        .unwrap();
        assert_eq!(*requested.borrow(), expected);
        assert_thread_parity(
            &actual,
            &direct_threads(&db, DAY_MS / 2, 3 * DAY_MS + DAY_MS / 2, "[]"),
        );
    };
    run(&manifest, vec![vec!["1970-01-02", "1970-01-03"]]);
    run(&manifest, vec![]);
    manifest.global_files[1].generation += 1;
    run(&manifest, vec![vec!["1970-01-03"]]);
    assert_eq!(cache.thread_days.lock().unwrap().len(), 2);
}

fn response_key(generation: u64) -> ResponseKey {
    ResponseKey {
        params: BTreeMap::from([("days".into(), "7".into())]),
        generation,
        schema_version: semon_asi::schema::ASI_SCHEMA_VERSION,
        config: vec![None, None],
        snapshots: Vec::new(),
        day: 0,
    }
}

#[test]
fn response_cache_hits_and_invalidates_inputs() {
    let cache = Mutex::new(ResponseCache::default());
    let body =
        ResponseCache::load(&cache, response_key(1), 0, || Ok(json!({"asOfMs": 0}))).unwrap();
    assert_eq!(
        ResponseCache::load(&cache, response_key(1), 1, || panic!("cache miss")).unwrap(),
        body
    );
    let mut changed = response_key(2);
    assert_eq!(
        ResponseCache::load(&cache, response_key(2), 2, || Ok(json!(2))).unwrap(),
        b"2"
    );
    changed.params.insert("status".into(), "open".into());
    assert_eq!(
        ResponseCache::load(&cache, changed, 3, || Ok(json!(3))).unwrap(),
        b"3"
    );
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("lanes.json");
    std::fs::write(&path, b"{}").unwrap();
    let mut changed = response_key(1);
    changed.config[0] = Some(FileStamp::regular(&std::fs::metadata(&path).unwrap()).unwrap());
    assert_eq!(
        ResponseCache::load(&cache, changed, 4, || Ok(json!(4))).unwrap(),
        b"4"
    );
    let mut changed = response_key(1);
    changed.schema_version += 1;
    assert_eq!(
        ResponseCache::load(&cache, changed, 5, || Ok(json!(5))).unwrap(),
        b"5"
    );
    let snapshot = Arc::new(semon_asi::projection::t3::Snapshot::default());
    let mut changed = response_key(1);
    changed
        .snapshots
        .push(("host-a".into(), Arc::downgrade(&snapshot)));
    assert_eq!(
        ResponseCache::load(&cache, changed, 6, || Ok(json!(6))).unwrap(),
        b"6"
    );
    assert_eq!(
        ResponseCache::load(&cache, response_key(1), RESPONSE_TTL_MS, || Ok(json!(7))).unwrap(),
        b"7"
    );
    let mut midnight = response_key(1);
    midnight.day = 1;
    assert_eq!(
        ResponseCache::load(&cache, midnight, DAY_MS, || Ok(json!(8))).unwrap(),
        b"8"
    );
    assert_eq!(cache.lock().unwrap().entries.len(), 1);
}

#[test]
fn response_cache_evicts_by_entry_and_byte_limits_and_skips_errors() {
    let cache = Mutex::new(ResponseCache::default());
    for generation in 0..=RESPONSE_MAX_ENTRIES as u64 {
        ResponseCache::load(&cache, response_key(generation), 0, || {
            Ok(json!(generation))
        })
        .unwrap();
    }
    assert_eq!(cache.lock().unwrap().entries.len(), RESPONSE_MAX_ENTRIES);
    assert!(
        cache
            .lock()
            .unwrap()
            .entries
            .iter()
            .all(|entry| entry.key.generation != 0)
    );
    ResponseCache::load(&cache, response_key(100), 0, || {
        Ok(json!("x".repeat(RESPONSE_MAX_BYTES / 2)))
    })
    .unwrap();
    ResponseCache::load(&cache, response_key(101), 0, || {
        Ok(json!("x".repeat(RESPONSE_MAX_BYTES / 2)))
    })
    .unwrap();
    assert_eq!(cache.lock().unwrap().entries.len(), 1);
    assert!(
        cache
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry.body.len())
            .sum::<usize>()
            <= RESPONSE_MAX_BYTES
    );
    ResponseCache::load(&cache, response_key(102), 0, || {
        Ok(json!("x".repeat(RESPONSE_MAX_BYTES)))
    })
    .unwrap();
    assert_eq!(
        cache.lock().unwrap().entries.len(),
        1,
        "oversized bodies are not retained"
    );
    assert!(
        ResponseCache::load(&cache, response_key(103), 0, || Err(
            ReportError::SnapshotDrift
        ))
        .is_err()
    );
    assert!(
        cache
            .lock()
            .unwrap()
            .entries
            .iter()
            .all(|entry| entry.key.generation != 103)
    );
}

#[test]
fn response_cache_coalesces_concurrent_loaders() {
    use std::sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    let cache = Mutex::new(ResponseCache::default());
    let calls = AtomicUsize::new(0);
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    ResponseCache::load(&cache, response_key(1), 0, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"asOfMs": 0}))
                    })
                    .unwrap()
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().unwrap(), br#"{"asOfMs":0}"#);
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn response_cache_panic_cleans_up_flight_without_poisoning_mutex() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let cache = Mutex::new(ResponseCache::default());
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _ = ResponseCache::load(&cache, response_key(1), 0, || panic!("render panic"));
        }))
        .is_err()
    );
    assert!(!cache.is_poisoned());
    assert_eq!(
        ResponseCache::load(&cache, response_key(1), 0, || Ok(json!("recovered"))).unwrap(),
        br#""recovered""#
    );
}
