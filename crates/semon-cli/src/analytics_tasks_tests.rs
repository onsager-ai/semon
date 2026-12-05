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
            ('host-a', 'claude', 'native', 'child',   'kiro', 2),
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
