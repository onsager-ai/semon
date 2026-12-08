use std::fs;

use semon_asi::{Manifest, WriterLock, query, read_pricing::Connection};

use super::*;

const DAY: &str = include_str!("../../../docs/reference/fixtures/context-alerts-v1/24h-utc.json");
const WEEK: &str = include_str!("../../../docs/reference/fixtures/context-alerts-v1/7d-utc.json");
const AS_OF: &str = "2026-01-02T12:00:00.000Z";

fn fixture() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("context_alerts_fixture.sql"))
        .unwrap();
    db
}

fn args(params: &[(&str, &str)]) -> Result<Params, Value> {
    Params::parse(
        &params
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect(),
    )
}

fn query_rows(db: &Connection, params: &Params) -> Value {
    let request = params.request(
        millis(AS_OF).unwrap(),
        BTreeMap::from([("origin~override/fixture", " Example-Override ".into())]),
    );
    assert!(request.query.len() <= query::MAX_SQL_BYTES);
    query::check_sql(db, &request.query).unwrap();
    let mut statement = db.prepare(&request.query).unwrap();
    assert_eq!(statement.parameter_count(), request.params.len());
    for (i, param) in request.params.iter().enumerate() {
        match param {
            Value::String(text) => statement.raw_bind_parameter(i + 1, text.as_str()),
            Value::Null => statement.raw_bind_parameter(i + 1, None::<i64>),
            value => statement.raw_bind_parameter(i + 1, value.as_i64().unwrap()),
        }
        .unwrap();
    }
    statement.raw_execute().unwrap();
    let mut cursor = statement.raw_query();
    let row = cursor.next().unwrap().unwrap();
    let mut values: Vec<_> = (0..10)
        .map(|i| json!(row.get::<_, i64>(i).unwrap()))
        .collect();
    values.extend((10..12).map(|i| json!(row.get::<_, String>(i).unwrap())));
    assert!(cursor.next().unwrap().is_none());
    rows(QueryResult {
        asi_schema_version: ASI_SCHEMA_VERSION,
        snapshot: "1".into(),
        columns: Vec::new(),
        rows: vec![values],
        row_count: 1,
        truncated: false,
        elapsed_ms: 0,
        data_notice: String::new(),
    })
    .unwrap()
}

#[test]
fn validates_params_and_only_canonicalizes_window_aliases() {
    assert!(args(&[]).unwrap().is_canonical());
    for range in ["24h", "7d"] {
        assert!(args(&[("window", range)]).unwrap().is_canonical());
    }
    for pair in [
        ("host", " EXAMPLE-HOST "),
        ("limit", "100"),
        ("limit", "200"),
        ("harness", "codex"),
        ("min_context_tokens", "0"),
    ] {
        assert!(!args(&[pair]).unwrap().is_canonical());
    }
    for pair in [
        ("window", "30d"),
        ("host", " "),
        ("harness", "Claude"),
        ("min_context_tokens", "-1"),
        ("min_context_tokens", "0.5"),
        ("limit", "0"),
        ("limit", "201"),
        ("tz", "UTC"),
    ] {
        assert!(args(&[pair]).is_err(), "{pair:?}");
    }
}

#[test]
fn filters_resolved_hosts_and_latest_context_before_counting_and_capping() {
    let db = fixture();
    let matched = query_rows(&db, &args(&[("host", " EXAMPLE-OVERRIDE ")]).unwrap());
    assert_eq!(matched["summary"]["alerting_sessions"], 1);
    assert_eq!(matched["summary"]["compactions"], 1);
    assert_eq!(matched["sessions"][0]["thread_id"], "Example-Child");
    assert_eq!(matched["compactions"][0]["thread_id"], "Example-Child");
    let fallback = query_rows(&db, &args(&[("host", "Example-Host")]).unwrap());
    assert_eq!(fallback["summary"]["compactions"], 4);

    let capped = query_rows(&db, &args(&[("limit", "1")]).unwrap());
    assert_eq!(capped["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(capped["compactions"].as_array().unwrap().len(), 1);
    assert_eq!(capped["summary"]["alerting_sessions"], 2);
    assert_eq!(capped["summary"]["compactions"], 5);
    assert_eq!(
        capped["sessions"][0]["last_compaction"]["compaction_uid"],
        "c-codex"
    );
    assert_eq!(capped["compactions"][0]["compaction_uid"], "c-c");

    let managed = query_rows(&db, &args(&[("harness", "antigravity")]).unwrap());
    assert_eq!(managed["sessions"], json!([]));
    assert_eq!(managed["compactions"], json!([]));
    assert_eq!(managed["coverage"]["antigravity"]["observed_sessions"], 1);
    let filtered = query_rows(&db, &args(&[("min_context_tokens", "100001")]).unwrap());
    assert_eq!(filtered["summary"]["alerting_sessions"], 1);
    assert_eq!(filtered["summary"]["compactions"], 1);
    assert_eq!(filtered["coverage"]["antigravity"]["observed_sessions"], 0);
    assert_eq!(filtered["coverage"]["copilot"]["observed_sessions"], 0);
}

#[test]
fn claude_strong_run_attributes_sessions_and_compactions() {
    let db = fixture();
    let report = query_rows(&db, &args(&[("harness", "claude")]).unwrap());
    let session = report["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["session_uid"] == "example-claude")
        .unwrap();
    assert_eq!(session["thread_id"], "claude-thread");
    assert_eq!(session["last_compaction"]["thread_id"], "claude-thread");
    assert_eq!(report["compactions"][0]["thread_id"], "claude-thread");
}

#[test]
fn provider_filter_and_cross_attribution_are_enforced() {
    let db = fixture();
    db.execute_batch(
        "UPDATE fact_t3_run SET provider = 'claude' WHERE run_id = 'r5';
         INSERT INTO fact_t3_run VALUES
           ('example-host', 'wrong-claude-harness', 'wrong-claude-harness', 'claude-native', 'codex',
            TIMESTAMPTZ '2026-01-02T11:20:00Z'),
           ('example-override', 'wrong-codex-harness', 'wrong-codex-harness', 'codex-native', 'claudeAgent',
            TIMESTAMPTZ '2026-01-02T11:30:00Z'),
           ('example-host', 'copilot-run', 'copilot-thread', 'copilot-native', 'copilot',
            TIMESTAMPTZ '2026-01-02T11:10:00Z');
         INSERT INTO dim_t3_thread VALUES
           ('example-host', 'wrong-claude-harness', 'wrong-claude-harness', TIMESTAMPTZ '2026-01-02T11:20:00Z'),
           ('example-override', 'wrong-codex-harness', 'wrong-codex-harness', TIMESTAMPTZ '2026-01-02T11:30:00Z'),
           ('example-host', 'copilot-thread', 'copilot-thread', TIMESTAMPTZ '2026-01-02T11:10:00Z');",
    )
    .unwrap();
    let claude = query_rows(&db, &args(&[("harness", "claude")]).unwrap());
    let session = claude["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["session_uid"] == "example-claude")
        .unwrap();
    assert_eq!(session["thread_id"], "claude-thread");
    assert!(!claude["compactions"].as_array().unwrap().is_empty());
    assert!(
        claude["compactions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|compaction| compaction["thread_id"] == "claude-thread")
    );

    let reverse = fixture();
    reverse
        .execute_batch(
            "DELETE FROM fact_t3_run WHERE run_id = 'r5';
         INSERT INTO fact_t3_run VALUES
           ('example-host', 'codex-on-claude-id', 'wrong-thread', 'claude-native', 'codex',
            TIMESTAMPTZ '2026-01-02T11:10:00Z');
         INSERT INTO dim_t3_thread VALUES
           ('example-host', 'wrong-thread', 'wrong-thread', TIMESTAMPTZ '2026-01-02T11:10:00Z');",
        )
        .unwrap();
    let claude = query_rows(&reverse, &args(&[("harness", "claude")]).unwrap());
    let session = claude["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["session_uid"] == "example-claude")
        .unwrap();
    assert_eq!(session["thread_id"], Value::Null);
    let compactions = claude["compactions"].as_array().unwrap();
    assert!(!compactions.is_empty());
    assert!(
        compactions
            .iter()
            .all(|compaction| compaction["thread_id"] == Value::Null)
    );

    let copilot = query_rows(&db, &args(&[("harness", "copilot")]).unwrap());
    let compactions = copilot["compactions"].as_array().unwrap();
    assert_eq!(compactions.len(), 1);
    assert!(
        compactions
            .iter()
            .all(|compaction| compaction["thread_id"] == Value::Null)
    );
    let managed = query_rows(&db, &args(&[("harness", "antigravity")]).unwrap());
    assert_eq!(managed["sessions"], json!([]));
    assert_eq!(managed["compactions"], json!([]));

    let reverse_claude = query_rows(&db, &args(&[("harness", "codex")]).unwrap());
    let codex = reverse_claude["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["session_uid"] == "example-codex")
        .unwrap();
    assert_eq!(codex["thread_id"], "Example-Child");
}

#[test]
fn storm_stops_at_the_closed_boundary_and_early_math_accepts_bigints() {
    let db = fixture();
    db.execute_batch(
        "UPDATE fact_compaction SET ts = TIMESTAMPTZ '2026-01-02T11:55:00.001Z'
         WHERE compaction_uid = 'c-c';
         UPDATE fact_compaction SET pre_tokens = 9223372036854775807 WHERE compaction_uid = 'c-b';",
    )
    .unwrap();
    let rows = query_rows(&db, &Params::canonical(Range::Day));
    assert_eq!(rows["summary"]["storm_sessions"], 0);
    assert_eq!(rows["summary"]["early_compactions"], 1);
    assert_eq!(rows["compactions"][1]["early"], false);
}

#[test]
fn blank_catalog_label_falls_back_to_machine_key() {
    let db = fixture();
    db.execute_batch(
        "UPDATE dim_machine SET display_name = '   ' WHERE machine_key = 'origin-primary'",
    )
    .unwrap();
    let report = query_rows(&db, &args(&[("host", "origin-primary")]).unwrap());
    assert_eq!(report["summary"]["compactions"], 4);
}

#[test]
fn renders_both_goldens_and_validates_the_wire_schema() {
    let db = fixture();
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
    let lock = WriterLock::acquire(root.path()).unwrap();
    let as_of = millis(AS_OF).unwrap();
    lock.write_materialize_watermark(as_of).unwrap();
    let watermark = MaterializeWatermark::matched(root.path(), &manifest)
        .unwrap()
        .unwrap();
    let reports = Range::ALL
        .into_iter()
        .map(|range| (range, query_rows(&db, &Params::canonical(range))))
        .collect();
    publish(root.path(), &watermark, as_of + 5000, as_of + 6000, reports).unwrap();
    let dir = snapshots::directory(root.path(), REPORT);
    let schema: Value = serde_json::from_str(include_str!(
        "../../../docs/reference/schemas/analytics-context-alerts-v1.schema.json"
    ))
    .unwrap();
    for (range, expected) in Range::ALL.into_iter().zip([DAY, WEEK]) {
        let actual: Value =
            serde_json::from_slice(&fs::read(dir.join(range.file())).unwrap()).unwrap();
        let expected: Value = serde_json::from_str(expected).unwrap();
        assert_eq!(actual, expected, "{}", range.label());
        let envelope: Envelope = serde_json::from_value(actual.clone()).unwrap();
        assert_eq!(envelope.validate(range), Some(as_of));
        assert!(crate::test_json_schema::matches_schema(
            &actual["payload"],
            &schema,
            &schema
        ));
        let stored = Published::default()
            .serve(root.path(), range, as_of + 6000)
            .unwrap();
        assert_eq!(stored, actual["payload"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(dir.join(range.file()))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}

#[test]
fn cached_fallback_is_stale_even_for_a_recent_valid_copy() {
    let root = tempfile::tempdir().unwrap();
    let dir = snapshots::directory(root.path(), REPORT);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(Range::Day.file());
    fs::write(&path, DAY).unwrap();
    let cache = Published::default();
    let as_of = millis(AS_OF).unwrap();
    let serve = |now| cache.serve(root.path(), Range::Day, now).unwrap();
    assert_eq!(serve(as_of - 1)["snapshot_age_seconds"], 0);
    assert_eq!(serve(as_of + 900_999)["stale"], false);
    assert_eq!(serve(as_of + 901_000)["stale"], true);

    let first = cache.slots[0].lock().unwrap().as_ref().cloned().unwrap();
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, WEEK).unwrap();
    fs::rename(&temporary, &path).unwrap();
    let fallback = serve(as_of + 1000);
    assert_eq!(fallback["stale"], true);
    assert_eq!(fallback["snapshot_age_seconds"], 1);
    let last = cache.slots[0].lock().unwrap().as_ref().cloned().unwrap();
    assert!(Arc::ptr_eq(&first, &last));
    fs::remove_file(&path).unwrap();
    assert_eq!(serve(as_of + 1000), fallback);
    fs::write(&temporary, DAY).unwrap();
    fs::rename(&temporary, &path).unwrap();
    assert_eq!(serve(as_of + 1000)["stale"], false);
}

#[test]
fn limits_live_admission_to_one_and_keeps_canonical_reads_independent() {
    let root = tempfile::tempdir().unwrap();
    let dir = snapshots::directory(root.path(), REPORT);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(Range::Day.file()), DAY).unwrap();
    let cache = Published::default();
    let held = cache.live().unwrap();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let error = cache.live().err().unwrap();
                assert_eq!(error["error"]["code"], "capability_unavailable");
                assert_eq!(error["error"]["detail"], "store_busy");
                assert!(
                    cache
                        .serve(root.path(), Range::Day, millis(AS_OF).unwrap())
                        .is_ok()
                );
            })
            .join()
            .unwrap();
    });
    drop(held);
    assert!(cache.live().is_ok());
}
