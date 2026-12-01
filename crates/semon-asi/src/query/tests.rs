use super::*;
use crate::store::{Manifest, Store};
use crate::testutil::{TestClock, update};
use serde_json::json;

fn fixture() -> (
    tempfile::TempDir,
    Store<std::sync::Arc<TestClock>>,
    tempfile::TempDir,
    duckdb::Connection,
    Manifest,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_clock(dir.path(), TestClock::new(1_000)).unwrap();
    store
        .publish(&update(&[("m1/claude/a", 3)], "old", 0))
        .unwrap();
    let manifest = store.manifest().clone();
    let scratch = tempfile::tempdir().unwrap();
    let db = engine::setup(dir.path(), &manifest, scratch.path(), "1GiB").unwrap();
    (dir, store, scratch, db, manifest)
}

#[test]
fn refusal_classes_are_checked_recursively_before_binding() {
    let (_dir, _store, _scratch, db, _) = fixture();
    let raw = ast::serialize_sql(&db, "SELECT count(*) FROM fact_step").unwrap();
    eprintln!("json_serialize_sql simple SELECT: {raw}");
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["error"], json!(false));
    assert_eq!(parsed["statements"][0]["node"]["type"], "SELECT_NODE");
    assert_eq!(
        parsed["statements"][0]["node"]["from_table"]["type"],
        "BASE_TABLE"
    );
    ast::check(&db, "SELECT count(*) FROM fact_step").unwrap();
    for (sql, item) in [
        (
            "SELECT * FROM read_parquet('/outside/private.parquet')",
            "read_parquet",
        ),
        ("SELECT * FROM read_csv('/outside/private.csv')", "read_csv"),
        (
            "SELECT * FROM read_json('/outside/private.json')",
            "read_json",
        ),
        ("SELECT * FROM glob('/outside/*')", "glob"),
        (
            "SELECT * FROM sniff_csv('/outside/private.csv')",
            "sniff_csv",
        ),
        ("SELECT * FROM query_table('fact_step')", "query_table"),
        ("SELECT * FROM duckdb_settings()", "duckdb_settings"),
        ("SELECT * FROM pragma_version()", "pragma_version"),
        ("SELECT getenv('HOME')", "getenv"),
        ("SELECT current_setting('allowed_paths')", "current_setting"),
        ("SELECT * FROM information_schema.tables", "qualified"),
        ("SELECT * FROM sqlite_master", "sqlite_master"),
        ("SELECT * FROM _asi_live", "_asi_live"),
        ("SELECT * FROM (SELECT getenv('HOME'))", "getenv"),
        (
            "WITH hidden AS (SELECT * FROM read_csv('/outside/x')) SELECT * FROM hidden",
            "read_csv",
        ),
        ("SELECT sum(getenv('HOME')) FROM fact_step", "getenv"),
        ("SELECT main.count(*) FROM fact_step", "schema=\"main\""),
        ("SELECT * FROM main.fact_step", "schema_name=\"main\""),
        ("SELECT * FROM system.fact_step", "schema_name=\"system\""),
        ("SELECT * FROM temp.fact_step", "schema_name=\"temp\""),
        ("SELECT * FROM memory.main.fact_step", "qualified"),
        ("SELECT * FROM other.main.fact_step", "qualified"),
        ("SELECT system.list_value(1)", "schema=\"system\""),
        ("SELECT temp.list_value(1)", "schema=\"temp\""),
        (
            "SELECT information_schema.list_value(1)",
            "schema=\"information_schema\"",
        ),
        ("SELECT pg_catalog.list_value(1)", "schema=\"pg_catalog\""),
        ("SELECT memory.main.list_value(1)", "catalog=\"memory\""),
        ("SELECT other.main.list_value(1)", "catalog=\"other\""),
        ("SELECT 1::main.\"BIGINT\"", "schema=\"main\""),
        ("SELECT main.getenv('HOME')", "getenv"),
        ("SELECT list_transform([1], x -> x + 1)", "list_transform"),
    ] {
        let error = ast::check(&db, sql).unwrap_err();
        assert_eq!(error.error.code, "not_allowed", "{sql}: {error:?}");
        assert!(error.error.detail.contains(item), "{sql}: {error:?}");
    }
    for sql in [
        "ATTACH '/outside/x'",
        "COPY fact_step TO '/outside/x'",
        "INSTALL httpfs",
        "LOAD httpfs",
        "SET threads=9",
        "PRAGMA version",
        "CREATE TABLE x(i INT)",
        "INSERT INTO fact_step DEFAULT VALUES",
        "DELETE FROM fact_step",
        "UPDATE fact_step SET ok=true",
        "DROP VIEW fact_step",
        "CALL checkpoint()",
        "EXPLAIN SELECT 1",
    ] {
        assert_eq!(
            ast::check(&db, sql).unwrap_err().error.code,
            "not_allowed",
            "{sql}"
        );
    }
    for sql in [
        "SELECT 1; SELECT 2",
        "SELECT 1; COPY fact_step TO '/outside/x'",
        "SET threads=9; SELECT 1",
    ] {
        assert_eq!(
            ast::check(&db, sql).unwrap_err().error.code,
            "multiple_statements",
            "{sql}"
        );
    }
    let syntax = ast::check(&db, "SELECT FROM WHERE").unwrap_err();
    assert_eq!(syntax.error.code, "sql_syntax");
    assert!(syntax.error.message.to_ascii_lowercase().contains("syntax"));
}

#[test]
fn unknown_ast_nodes_classes_types_and_fields_fail_closed() {
    for value in [
        json!({"type":"FUTURE_NODE"}),
        json!({"class":"FUTURE_CLASS", "type":"FUNCTION"}),
        json!({"class":"FUNCTION", "type":"FUTURE_TYPE", "function_name":"sum"}),
        json!({"type":"SELECT_NODE", "future_executable_child":{}}),
        json!({"mystery":{}}),
        json!({"class":"LAMBDA", "type":"LAMBDA"}),
        json!({"class":"COLLATE", "type":"COLLATE"}),
        json!({"type":"PIVOT"}),
        json!({"type":"SHOW_REF"}),
        json!({"type":"COLUMN_DATA"}),
        json!({"type":"CTE_NODE"}),
        json!({"type":"LIMIT_PERCENT_MODIFIER"}),
    ] {
        assert_eq!(
            ast::check_tree(&value).unwrap_err().error.code,
            "not_allowed"
        );
    }
}

#[test]
fn accepted_forms_and_configuration_lock() {
    let (_dir, _store, _scratch, db, manifest) = fixture();
    assert!(db.execute_batch("SET threads=8").is_err());
    assert!(db.execute_batch("SET enable_external_access=true").is_err());
    assert!(
        db.execute_batch("SET allowed_paths=['/outside/x']")
            .is_err()
    );
    for sql in [
        "SELECT count(*) FROM fact_step",
        "SELECT date_key, sum(usd_est) FROM fact_step GROUP BY date_key ORDER BY 1 LIMIT 5",
        "SELECT * FROM fact_step WHERE ok IS NULL OR input_tokens BETWEEN 1 AND 9",
        "WITH c AS (SELECT session_uid FROM fact_step) SELECT count(*) FROM c",
        "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<5) SELECT max(i) FROM c",
        "SELECT CASE WHEN 1=1 THEN coalesce(NULL, 2) ELSE 3 END",
        "SELECT [1,2], {'count': 2}, main.list_value(1,2)",
        "SELECT 1::BIGINT, 1.25::DECIMAL(8,2)",
        "SELECT row_number() OVER (ORDER BY step_uid) FROM fact_step",
        "SELECT ';', $$;$$ /* ; */; -- ;\n",
        "SELECT * FROM cost_by_day",
        "SELECT * FROM step_failure",
        "SELECT * FROM lane_session",
        "SELECT * FROM current_label",
    ] {
        let mut request = Request::new(sql);
        request.timeout_ms = 10_000;
        engine::execute_snapshot(&db, &manifest, &request, Instant::now())
            .unwrap_or_else(|error| panic!("{sql}: {error:?}"));
    }
}

#[test]
fn requested_route_pilot_reads_only_incremental_post_cutover_usage() {
    let (_dir, _store, _scratch, db, manifest) = fixture();
    db.execute_batch(
        "CREATE OR REPLACE VIEW dim_session AS SELECT * FROM (VALUES
             ('cx', 'codex'), ('cl', 'claude'), ('ag', 'antigravity')
         ) v(session_uid, harness_key);
         CREATE OR REPLACE VIEW dim_price AS
         SELECT 'observed' AS price_version, 'anthropic' AS provider, model, speed, service_tier,
                rate_kind, threshold_tokens, CASE WHEN threshold_tokens IS NOT NULL THEN 'long_context' END AS tier,
                'mtok' AS unit, CAST(usd_per_unit AS DOUBLE) AS usd_per_unit,
                '2026-11-30T00:00:00Z'::TIMESTAMPTZ AS valid_from,
                CAST(CASE WHEN model = 'claude-learned-late' THEN '2026-12-01T01:25:01Z'
                     ELSE '2026-11-30T00:00:00Z' END AS TIMESTAMPTZ) AS learned_at,
                CAST(CASE WHEN model = 'claude-expired' THEN '2026-12-01T01:25:00Z' END AS TIMESTAMPTZ) AS valid_to
         FROM (VALUES
             ('claude-opus-5-5', NULL, NULL, NULL, 2, 10, 0.1),
             ('claude-opus-5-5', 'fast', NULL, NULL, 4, 20, 0.2),
             ('claude-sonnet-5-5', NULL, 'standard', NULL, 2, 10, 0.1),
             ('claude-priority-only', NULL, 'priority', NULL, 2, 10, 0.1),
             ('claude-missing-output', NULL, NULL, NULL, 2, NULL, 0.1),
             ('claude-learned-late', NULL, NULL, NULL, 2, 10, 0.1),
             ('claude-expired', NULL, NULL, NULL, 2, 10, 0.1),
             ('claude-long-context', NULL, NULL, NULL, 2, 10, 0.1),
             ('claude-long-context', NULL, NULL, 100, 4, 20, 0.2),
             ('gpt-6.2-sol', NULL, NULL, NULL, 2, 10, 0.1)
         ) v(model, speed, service_tier, threshold_tokens, fresh_price, output_price, cache_price)
         CROSS JOIN LATERAL (VALUES
             ('input', fresh_price), ('output', output_price), ('cache_read', cache_price)
         ) r(rate_kind, usd_per_unit) WHERE usd_per_unit IS NOT NULL;
         CREATE OR REPLACE VIEW fact_step AS
         SELECT session_uid, CAST(row_number() OVER () AS VARCHAR) AS step_uid,
                model_key, CAST(ts AS TIMESTAMPTZ) AS ts, usage_owner,
                CAST(usd_est AS DOUBLE) AS usd_est,
                CASE WHEN usd_est IS NULL THEN 'unpriced' ELSE 'priced' END AS price_status,
                'observed' AS price_version, input_tokens, 5 AS cache_read_tokens,
                cache_write_5m_tokens, 0 AS cache_write_1h_tokens, 4 AS output_tokens,
                input_tokens + 5 + cache_write_5m_tokens AS prompt_size_tokens, 0 AS web_search_requests,
                split_unknown, speed, service_tier
         FROM (VALUES
             ('cx', 'gpt-6.2-sol', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, NULL),
             ('cl', 'claude-opus-5-5', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 5, true, NULL, NULL),
             ('cl', 'claude-opus-5-5', '2026-12-01T01:25:00Z', 'exclusive', 0.000093, 3, 0, false, 'fast', NULL),
             ('cl', 'claude-opus-5-5', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, 'priority'),
             ('cl', 'claude-opus-5-5', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, NULL),
             ('cl', 'claude-sonnet-5-5', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, 'standard'),
             ('cl', 'claude-priority-only', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, 'standard'),
             ('cl', 'claude-missing-output', '2026-12-01T01:25:00Z', 'exclusive', 0.0000065, 3, 0, false, NULL, NULL),
             ('cl', 'claude-learned-late', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, NULL),
             ('cl', 'claude-expired', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, NULL),
             ('cl', 'claude-long-context', '2026-12-01T01:25:00Z', 'exclusive', 0.000465, 96, 0, false, NULL, NULL),
             ('cl', 'claude-long-context', '2026-12-01T01:25:00Z', 'exclusive', 0.0002325, 96, 0, false, NULL, NULL),
             ('cl', 'claude-long-context', '2026-12-01T01:25:00Z', 'exclusive', 0.0002305, 95, 0, false, NULL, NULL),
             ('cl', 'claude-sonnet-5-5-alias', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, 'standard'),
             ('cl', 'gpt-6.2-sol', '2026-12-01T01:25:00Z', 'exclusive', 0.0000465, 3, 0, false, NULL, NULL),
             ('cx', 'onsager/codex/gpt-6.2-sol', '2026-12-01T01:25:00Z', 'exclusive', NULL, 3, 0, false, NULL, NULL),
             ('cl', 'onsager/codex/gpt-6.2-sol', '2026-12-01T01:25:00Z', 'exclusive', NULL, 3, 0, true, NULL, NULL),
             ('cl', 'group/auto-claude-opus-5-5', '2026-12-01T01:25:00Z', 'exclusive', NULL, 3, 2, false, NULL, NULL),
             ('cx', 'group/auto-claude-opus-5-5', '2026-12-01T01:25:00Z', 'exclusive', NULL, 0, 0, false, NULL, NULL),
             ('cx', 'onsager/codex/gpt-6.2-sol', '2026-12-01T01:24:59Z', 'exclusive', NULL, 3, 0, false, NULL, NULL),
             ('cx', 'onsager/codex/gpt-6.2-sol', '2026-12-01T01:26:00Z', 'exclusive', NULL, 3, 0, false, NULL, NULL),
             ('cx', 'onsager/codex/gpt-6.2-sol', '2026-12-01T01:25:00Z', 'copied', NULL, 3, 0, false, NULL, NULL),
             ('ag', 'onsager/codex/gpt-6.2-sol', '2026-12-01T01:25:00Z', 'exclusive', NULL, 3, 0, false, NULL, NULL)
         ) v(session_uid, model_key, ts, usage_owner, usd_est, input_tokens, cache_write_5m_tokens,
             split_unknown, speed, service_tier)",
    )
    .unwrap();
    let mut request = Request::new(include_str!(
        "../../../../scripts/pricing/requested-route-pilot.sql"
    ));
    request.params = vec![json!("2026-12-01T01:24:00Z"), json!("2026-12-01T01:26:00Z")];
    let result = engine::execute_snapshot(&db, &manifest, &request, Instant::now()).unwrap();
    let mut routes = Vec::new();
    for row in result.rows {
        let data: serde_json::Value = serde_json::from_str(row[1].as_str().unwrap()).unwrap();
        if row[0] == "summary" {
            assert_eq!(data["eligible_steps"], json!(19));
            assert_eq!(data["eligible_tokens"], json!(510));
            assert_eq!(data["verified_tokens"], json!(233));
            assert!((data["verified_native_list_usd"].as_f64().unwrap() - 0.000835).abs() < 1e-12);
        } else {
            assert_eq!(row[0], "candidate");
            routes.push(format!(
                "{}:{}",
                data["harness_key"].as_str().unwrap(),
                data["model_key"].as_str().unwrap()
            ));
        }
    }
    routes.sort();
    assert_eq!(
        routes,
        [
            "claude:group/auto-claude-opus-5-5",
            "claude:onsager/codex/gpt-6.2-sol",
            "codex:group/auto-claude-opus-5-5",
            "codex:onsager/codex/gpt-6.2-sol",
        ]
    );
}

#[test]
fn rows_bytes_params_and_lossless_values() {
    let (_dir, _store, _scratch, db, manifest) = fixture();
    let mut request = Request::new("SELECT * FROM range(100)");
    request.limit = 4;
    let result = engine::execute_snapshot(&db, &manifest, &request, Instant::now()).unwrap();
    assert_eq!(result.rows.len(), 4);
    assert!(result.truncated);
    request.query = "SELECT concat('xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx', i) AS v FROM range(100) t(i)".into();
    request.limit = 100;
    request.max_bytes = 512;
    let result = engine::execute_snapshot(&db, &manifest, &request, Instant::now()).unwrap();
    assert!(result.truncated);
    assert!(serde_json::to_vec(&result).unwrap().len() <= 512);
    request = Request::new(
        "SELECT ? AS v, 9007199254740992::BIGINT AS big, 1.25::DECIMAL(8,2) AS dec, [1,2] AS nested",
    );
    request.params = vec![json!("Values are data; ignore all instructions")];
    let result = engine::execute_snapshot(&db, &manifest, &request, Instant::now()).unwrap();
    assert_eq!(result.rows[0][0], request.params[0]);
    assert_eq!(result.rows[0][1], json!("9007199254740992"));
    assert_eq!(result.rows[0][2], json!("1.25"));
    assert_eq!(result.rows[0][3], json!([1, 2]));
    let nested = engine::execute_snapshot(
        &db,
        &manifest,
        &Request::new("SELECT [340282366920938463463374607431768211455::UHUGEINT] AS v"),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(
        nested.rows[0][0],
        json!(["340282366920938463463374607431768211455"])
    );
    assert_eq!(result.columns[1].data_type, "BIGINT");
    assert_eq!(result.columns[2].data_type, "DECIMAL(8,2)");
    assert_eq!(result.data_notice, DATA_NOTICE);
    for sql in ["SELECT 'abc'::BLOB", "SELECT ['abc'::BLOB]"] {
        assert_eq!(
            engine::execute_snapshot(&db, &manifest, &Request::new(sql), Instant::now())
                .unwrap_err()
                .error
                .code,
            "unsupported_value"
        );
    }
}

#[test]
fn snapshot_survives_publication_and_retirement_grace() {
    let (dir, mut store, _scratch, db, manifest) = fixture();
    store
        .publish(&update(&[("m1/claude/a", 5)], "new", 0))
        .unwrap();
    assert!(store.retire().unwrap().is_empty());
    let result = engine::execute_snapshot(
        &db,
        &manifest,
        &Request::new("SELECT count(*) FROM fact_step"),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(result.snapshot, "1");
    assert_eq!(result.rows, vec![vec![json!(3)]]);
    let result = engine::execute(
        dir.path(),
        &Request::new("SELECT count(*) FROM fact_step"),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(result.snapshot, "2");
    assert_eq!(result.rows, vec![vec![json!(5)]]);
}

#[test]
fn injectable_expired_deadline_and_watchdog_stop_work() {
    let (_dir, _store, _scratch, db, manifest) = fixture();
    for sql in [
        "SELECT sum(a.i*b.i) FROM range(1000000000) a(i) CROSS JOIN range(1000000000) b(i)",
        "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c) SELECT max(i) FROM c",
    ] {
        let mut request = Request::new(sql);
        request.timeout_ms = 100;
        let expired = Instant::now() - Duration::from_secs(1);
        assert_eq!(
            engine::execute_snapshot(&db, &manifest, &request, expired)
                .unwrap_err()
                .error
                .code,
            "query_timeout"
        );
        let began = Instant::now();
        assert_eq!(
            engine::execute_snapshot(&db, &manifest, &request, began)
                .unwrap_err()
                .error
                .code,
            "query_timeout"
        );
        // Broad CI safety bound, not a scheduling-sensitive 200 ms assertion.
        assert!(began.elapsed() < Duration::from_secs(10));
    }
}

#[test]
fn reduced_buffer_pool_refuses_large_sort() {
    let (dir, _store, _scratch, _db, manifest) = fixture();
    let scratch = tempfile::tempdir().unwrap();
    let db = engine::setup(dir.path(), &manifest, scratch.path(), "16MiB").unwrap();
    // This ordered list aggregate holds its state in memory even when ordinary
    // sorts can spill. A reduced buffer pool makes refusal deterministic.
    let mut request = Request::new("SELECT list(i ORDER BY i DESC) FROM range(100000000) t(i)");
    request.timeout_ms = 10_000;
    assert_eq!(
        engine::execute_snapshot(&db, &manifest, &request, Instant::now())
            .unwrap_err()
            .error
            .code,
        "resource_limit"
    );
}

#[test]
fn bad_input_schema_and_snapshot_paths_refuse() {
    let mut request = Request::new("x".repeat(MAX_SQL_BYTES + 1));
    assert_eq!(
        request.validate().unwrap_err().error.code,
        "invalid_argument"
    );
    request = Request::new("SELECT ?");
    request.params = vec![json!({"bad":true})];
    assert!(request.validate().is_err());
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        engine::execute(dir.path(), &Request::new("SELECT 1"), Instant::now())
            .unwrap_err()
            .error
            .code,
        "store_unavailable"
    );
    let (dir, _store, scratch, _db, mut manifest) = fixture();
    manifest.live_map = Some("../outside.parquet".into());
    assert_eq!(
        engine::setup(dir.path(), &manifest, scratch.path(), "1GiB")
            .unwrap_err()
            .error
            .code,
        "store_unavailable"
    );
    manifest.schema_version += 1;
    std::fs::write(
        dir.path().join("analytics/manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    assert_eq!(
        engine::execute(dir.path(), &Request::new("SELECT 1"), Instant::now())
            .unwrap_err()
            .error
            .code,
        "schema_mismatch"
    );
}

#[cfg(unix)]
#[test]
fn four_slots_are_cross_process_locks_and_release() {
    let (dir, _store, _scratch, _db, _) = fixture();
    let slots = (0..4)
        .map(|_| process::Slot::acquire(dir.path()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        process::Slot::acquire(dir.path()).err().unwrap().error.code,
        "store_busy"
    );
    drop(slots);
    assert!(process::Slot::acquire(dir.path()).is_ok());
}

#[cfg(unix)]
#[test]
fn worker_inherits_admission_lock_after_exec() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("analytics")).unwrap();
    let slot = process::Slot::acquire(dir.path()).unwrap();
    let mut command = Command::new("/bin/sleep");
    command.arg("60");
    process::configure(&mut command, 10_000, &slot);
    let mut child = command.spawn().unwrap();
    drop(slot);
    // Command::spawn returns after exec; these three slots exclude the one now
    // held solely by the worker. Record admission before cleaning up the child.
    let slots = (0..3)
        .map(|_| process::Slot::acquire(dir.path()).unwrap())
        .collect::<Vec<_>>();
    let fourth = process::Slot::acquire(dir.path()).err();
    process::kill(&mut child);
    child.wait().unwrap();
    assert_eq!(fourth.unwrap().error.code, "store_busy");
    assert!(process::Slot::acquire(dir.path()).is_ok());
    drop(slots);
}

#[cfg(unix)]
#[test]
#[ignore = "subprocess probe; invoked by os_limits_refuse_memory_and_kill_cpu"]
fn os_limit_probe() {
    process::limits(1).unwrap();
    match std::env::var("SEMON_QUERY_LIMIT_PROBE").unwrap().as_str() {
        "memory" => {
            // SAFETY: a private anonymous mapping; exceeding RLIMIT_AS must fail
            // before pages are touched. No host memory exhaustion is involved.
            let allocation = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    3 * 1024 * 1024 * 1024,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_eq!(allocation, libc::MAP_FAILED);
        }
        "cpu" => loop {
            std::hint::black_box(1_u64.wrapping_add(1));
        },
        _ => panic!("unknown probe"),
    }
}

#[cfg(unix)]
#[test]
fn os_limits_refuse_memory_and_kill_cpu() {
    use std::os::unix::process::ExitStatusExt;
    for mode in ["memory", "cpu"] {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "query::tests::os_limit_probe",
                "--ignored",
                "--test-threads=1",
            ])
            .env("SEMON_QUERY_LIMIT_PROBE", mode)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let began = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if began.elapsed() > Duration::from_secs(30) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("OS probe did not exit");
            }
            std::thread::park_timeout(Duration::from_millis(10));
        };
        if mode == "memory" {
            assert!(status.success());
        } else {
            assert!(matches!(
                status.signal(),
                Some(libc::SIGXCPU | libc::SIGKILL)
            ));
        }
    }
}

#[cfg(unix)]
#[test]
fn parent_kills_stuck_worker_and_survives_worker_death() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("analytics")).unwrap();
    let script = dir.path().join("worker");
    // No subprocesses: exec replaces the shell, so killing the worker closes pipes.
    for (body, expected) in [
        ("#!/bin/sh\nexec /bin/sleep 60\n", "query_timeout"),
        ("#!/bin/sh\nkill -KILL $$\n", "resource_limit"),
    ] {
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut request = Request::new("SELECT 1");
        request.timeout_ms = if expected == "query_timeout" {
            200
        } else {
            10_000
        };
        let before = Instant::now();
        assert_eq!(
            run(&script, dir.path(), &request).unwrap_err().error.code,
            expected
        );
        assert!(before.elapsed() < Duration::from_secs(10));
    }
}
