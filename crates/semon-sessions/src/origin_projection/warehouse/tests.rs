use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use semon_asi::{Store, Versions, project, publish_cycle};
use serde_json::json;

use super::*;
use crate::origin_projection::SqliteAnalyticsInput;

const NAMESPACE: &str = "fixture";
const BUDGET: InputBudget = InputBudget {
    max_sessions: 1,
    max_steps: 1,
};

#[test]
fn magpie_feed_values_only_unique_measured_prospective_responses() {
    use crate::magpie::tests::{fixture_refusal, fixture_row, fixture_sync};
    use crate::magpie::{Evidence, Match};
    use semon_asi::Cell;

    let millis = |timestamp: &str| {
        chrono::DateTime::parse_from_rfc3339(timestamp)
            .unwrap()
            .timestamp_millis()
    };
    let boundary = "2026-11-24T00:00:55.124Z";
    let _prices = crate::pricing::runtime::fixture_price_history(Some(millis(boundary) as u64));
    let fixture = Fixture::new("magpie");
    let path = fixture.seed("a");
    fixture.seed_codex("codex-fixture", None);
    let append_response = |id: &str, time: &str, native_session: Option<&str>, write_1h| {
        let mut usage = json!({
            "input_tokens":10, "output_tokens":5,
            "cache_read_input_tokens":0, "cache_creation_input_tokens":write_1h,
            "cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":write_1h},
            "service_tier":"standard"
        });
        if id == "missing-counters" {
            usage.as_object_mut().unwrap().remove("output_tokens");
        }
        match id {
            "fast-before" | "fast-at" => usage["speed"] = json!("fast"),
            "missing-speed" => {}
            _ => usage["speed"] = json!("standard"),
        }
        let model = match id {
            "historical" => "onsager/auto/claude-sonnet-4-5",
            "route-without-session"
            | "route-without-feed"
            | "route-without-gateway-ids"
            | "missing-speed" => "onsager/auto/claude-opus-5-5",
            "direct" => "claude-sonnet-4-5[1m]",
            _ => "auto-default",
        };
        let mut record = json!({
            "type":"assistant", "uuid":id, "timestamp":time,
            "message":{"id":id,"role":"assistant","model":model,"usage":usage,
                        "content":[{"type":"text","text":"PRIVATE-P4-FIXTURE"}]}
        });
        if let Some(session) = native_session {
            record["sessionId"] = json!(session);
        }
        writeln!(
            OpenOptions::new().append(true).open(&path).unwrap(),
            "{record}"
        )
        .unwrap();
    };
    append_response("historical", "2026-11-24T00:00:25Z", Some("a"), 0);
    for id in [
        "reported",
        "requested-only",
        "ambiguous",
        "unknown-cache",
        "mismatch",
        "missing-tier",
        "standard",
        "fast-before",
        "fast-at",
        "missing-speed",
        "route-without-feed",
        "route-without-gateway-ids",
        "direct",
    ] {
        append_response(id, "2026-11-24T00:03:00Z", Some("a"), 0);
    }
    append_response("route-without-session", "2026-11-24T00:03:00Z", None, 0);
    append_response("missing-counters", "2026-11-24T00:03:00Z", Some("a"), 0);
    append_response("bundled-ttl", "2026-11-24T00:03:00Z", Some("a"), 10);
    fixture.admit();
    let index = crate::analytics_index_path(&fixture.options.cache);

    let mut pre_cutover = fixture_row(1, "a", "historical");
    pre_cutover["t"] = json!("2026-11-24T00:00:29.999999999Z");
    let mut codex = fixture_row(3, "session", "response");
    codex["provider"] = json!("codex");
    codex["served"] = json!("gpt-6.1-sol");
    codex["tier_served"] = json!("priority");
    codex["in"] = json!(7);
    codex["out"] = json!(0);
    let mut intermediate = codex.clone();
    intermediate["id"] = json!("u_00000000000000000004");
    intermediate["seq"] = json!(4);
    intermediate["handed_on"] = json!(true);
    let mut reported = fixture_row(5, "a", "reported");
    reported["origin"] = json!("reported");
    let mut requested_only = fixture_row(6, "a", "requested-only");
    requested_only.as_object_mut().unwrap().remove("served");
    let mut unknown_cache = fixture_row(9, "a", "unknown-cache");
    unknown_cache["cache_unknown"] = json!(true);
    let mut mismatch = fixture_row(10, "a", "mismatch");
    mismatch["out"] = json!(6);
    let mut bundled_ttl = fixture_row(12, "a", "bundled-ttl");
    bundled_ttl["cache_write"] = json!(10);
    bundled_ttl["cache_write_1h"] = json!(10);
    let mut missing_tier = fixture_row(13, "a", "missing-tier");
    missing_tier.as_object_mut().unwrap().remove("tier_served");

    let fast_before = fixture_row(16, "a", "fast-before");
    let mut fast_at = fixture_row(17, "a", "fast-at");
    fast_at["t"] = json!(boundary);
    let mut missing_gateway_ids = fixture_row(19, "a", "route-without-gateway-ids");
    missing_gateway_ids
        .as_object_mut()
        .unwrap()
        .remove("original_ids");
    fixture_sync(&index, "now", "c1.cutover", vec![], vec![]);
    fixture_sync(
        &index,
        "c1.cutover",
        "c1.ingested",
        vec![
            pre_cutover,
            fixture_row(2, "a", "standard"),
            codex.clone(),
            intermediate,
            reported,
            requested_only,
            fixture_row(7, "a", "ambiguous"),
            fixture_row(8, "a", "ambiguous"),
            unknown_cache,
            mismatch,
            fixture_row(11, "a", "route-without-session"),
            bundled_ttl,
            missing_tier,
            fixture_row(14, "a", "missing-counters"),
            fast_before,
            fast_at,
            fixture_row(18, "a", "missing-speed"),
            missing_gateway_ids,
        ],
        vec![],
    );
    let rows = drain(&mut fixture.open());
    let claude = project(&rows["fixture/claude/a"]).unwrap().tables;
    let claude_step = |id: &str| {
        claude["fact_step"]
            .iter()
            .find(|row| {
                row["step_uid"] == Cell::Text(Some(format!("fixture/claude/a/s/claude/{id}")))
            })
            .unwrap()
    };
    let usd = |value: &Cell, expected: f64| {
        let Cell::Float(Some(amount)) = value else {
            panic!("missing estimate: {value:?}")
        };
        assert!((amount - expected).abs() < 1e-12, "{amount} != {expected}");
    };
    usd(&claude_step("historical")["usd_est"], 105.0e-6);
    usd(&claude_step("a-1")["usd_est"], 105.0e-6);
    usd(&claude_step("direct")["usd_est"], 105.0e-6);
    usd(&claude_step("standard")["usd_est"], 140.0e-6);
    usd(&claude_step("fast-before")["usd_est"], 280.0e-6);
    usd(&claude_step("fast-at")["usd_est"], 560.0e-6);
    let applied = |step: &str, executed_at: &str, service_tier: &str, speed: &str| {
        assert!(
            matches!(&claude_step(step)["price_version"], Cell::Text(Some(version))
            if version.ends_with(&format!(":v1:{}:{service_tier}:{speed}", millis(executed_at))))
        );
    };
    applied(
        "standard",
        crate::magpie::tests::EXECUTED,
        "standard",
        "standard",
    );
    applied(
        "fast-before",
        crate::magpie::tests::EXECUTED,
        "standard",
        "fast",
    );
    applied("fast-at", boundary, "standard", "fast");
    assert_eq!(
        claude_step("fast-before")["ts"],
        Cell::Timestamp(Some(millis("2026-11-24T00:03:00Z")))
    );
    assert_eq!(
        claude_step("standard")["model_key"],
        Cell::Text(Some("models.dev/anthropic/claude-opus-5-5".into()))
    );
    for id in [
        "reported",
        "requested-only",
        "ambiguous",
        "unknown-cache",
        "mismatch",
        "route-without-session",
        "route-without-feed",
        "route-without-gateway-ids",
        "missing-speed",
        "bundled-ttl",
        "missing-tier",
        "missing-counters",
    ] {
        assert_eq!(claude_step(id)["usd_est"], Cell::Float(None), "{id}");
    }

    let codex_projected = project(&rows["fixture/codex/codex-fixture"])
        .unwrap()
        .tables;
    let codex_step = &codex_projected["fact_step"][0];
    usd(&codex_step["usd_est"], 28.0e-6);
    let Cell::Text(Some(version)) = &codex_step["price_version"] else {
        panic!("missing Codex price version");
    };
    let (catalog_version, inputs) = version.split_once(":v1:").unwrap();
    assert!(catalog_version.starts_with("magpie-list:models.dev:"));
    assert_eq!(
        inputs,
        format!("{}:priority:fast", millis(crate::magpie::tests::EXECUTED))
    );
    assert_eq!(codex_step["service_tier"], Cell::Text(None));
    assert_eq!(codex_step["speed"], Cell::Text(None));
    assert_eq!(
        codex_projected["fact_session"][0]["reported_usd"],
        Cell::Float(None)
    );
    assert!(
        codex_projected["dim_price"]
            .iter()
            .any(|rate| rate["price_version"] == Cell::Text(Some(catalog_version.into())))
    );
    let custody = fs::read(
        index
            .with_file_name("magpie-execution")
            .join("requests.sqlite3"),
    )
    .unwrap();
    for excluded in [
        b"SYNTHETIC-ACCOUNT".as_slice(),
        b"SYNTHETIC-KEY",
        b"987654.321",
    ] {
        assert!(
            !custody
                .windows(excluded.len())
                .any(|window| window == excluded)
        );
    }

    let analytics = fixture.root.join("magpie-analytics");
    let mut store = Store::open(&analytics).unwrap();
    {
        let mut input = fixture.open();
        while !publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            Versions::default(),
            BUDGET,
        )
        .unwrap()
        .complete
        {}
    }
    assert_eq!(store.live_map().len(), 2);

    fixture_sync(
        &index,
        "c1.ingested",
        "c1.deleted",
        vec![],
        vec![json!({"id": codex["id"], "seq": 20})],
    );
    fixture_sync(&index, "c1.deleted", "c1.replayed", vec![codex], vec![]);
    let replayed = drain(&mut fixture.open());
    assert_eq!(
        replayed["fixture/codex/codex-fixture"].steps[0]
            .cost
            .usd_est,
        None
    );
    assert_eq!(replayed["fixture/claude/a"], rows["fixture/claude/a"]);

    // Native retention has already withdrawn the source from the inventory.
    // The ASI store still has its own committed facts and source witness.
    let namespace = Namespace::new("local").unwrap();
    let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
    producer.begin_full_scan().unwrap();
    fs::remove_file(&path).unwrap();
    fs::remove_file(
        fixture
            .options
            .codex_home
            .join("sessions/rollout-codex-fixture.jsonl"),
    )
    .unwrap();
    producer.retain(&BTreeSet::new(), &mut false);
    let codex_uid = "fixture/codex/codex-fixture";
    let claude_uid = "fixture/claude/a";
    let before = semon_asi::provenance::read(&analytics, store.manifest()).unwrap();
    assert_eq!(before[codex_uid].1.price_evidence.len(), 1);
    // Reopen to show that the custody journal, not an in-memory notification,
    // carries the already-consumed gateway tombstone to publication.
    drop(store);
    let mut store = Store::open(&analytics).unwrap();
    let mut input = fixture.open();
    assert!(
        !publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            Versions::default(),
            BUDGET
        )
        .unwrap()
        .complete
    );
    let after = semon_asi::provenance::read(&analytics, store.manifest()).unwrap();
    assert_eq!(after[claude_uid], before[claude_uid]);
    assert!(after[codex_uid].0 > before[codex_uid].0);
    assert_eq!(
        after[codex_uid].1.source_witness,
        before[codex_uid].1.source_witness
    );
    assert!(after[codex_uid].1.price_evidence.is_empty());
    assert!(
        publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            Versions::default(),
            BUDGET
        )
        .unwrap()
        .complete
    );
    assert!(store.manifest().source_missing.contains_key(codex_uid));
    assert_eq!(store.live_map()[codex_uid], after[codex_uid].0);
    drop(input);

    let original = fixture_row(2, "a", "standard");
    let mut canceled = original.clone();
    canceled["seq"] = json!(21);
    canceled["canceled"] = json!(true);
    fixture_sync(&index, "c1.replayed", "c1.canceled", vec![canceled], vec![]);
    fixture_sync(
        &index,
        "c1.canceled",
        "c1.canceled-replay",
        vec![original],
        vec![],
    );

    assert!(store.manifest().source_missing.contains_key(claude_uid));
    assert!(
        !publish_cycle(
            &mut store,
            &mut fixture.open(),
            NAMESPACE,
            Versions::default(),
            BUDGET
        )
        .unwrap()
        .complete
    );
    let corrected = semon_asi::provenance::read(&analytics, store.manifest()).unwrap();
    let mut retained = after[claude_uid].1.clone();
    assert!(
        retained
            .price_evidence
            .remove("fixture/claude/a/s/claude/standard")
            .is_some()
    );
    assert_eq!(corrected[claude_uid].1, retained);
    assert!(corrected[claude_uid].0 > after[claude_uid].0);
    assert_eq!(corrected[codex_uid], after[codex_uid]);
    assert!(store.manifest().source_missing.contains_key(claude_uid));

    // A distinct request shares fast-at's response pair and fast-before's route.
    let mut collision = fixture_row(22, "a", "fast-at");
    collision["route_id"] = json!(16);
    let collision_id = collision["id"].clone();
    fixture_sync(
        &index,
        "c1.canceled-replay",
        "c1.collision",
        vec![collision],
        vec![],
    );
    {
        let mut input = fixture.open();
        for _ in 0..2 {
            assert!(
                !publish_cycle(
                    &mut store,
                    &mut input,
                    NAMESPACE,
                    Versions::default(),
                    BUDGET
                )
                .unwrap()
                .complete
            );
        }
        assert!(
            publish_cycle(
                &mut store,
                &mut input,
                NAMESPACE,
                Versions::default(),
                BUDGET
            )
            .unwrap()
            .complete
        );
    }
    let ambiguous = semon_asi::provenance::read(&analytics, store.manifest()).unwrap();
    assert!(
        retained
            .price_evidence
            .remove("fixture/claude/a/s/claude/fast-before")
            .is_some()
    );
    assert!(
        retained
            .price_evidence
            .remove("fixture/claude/a/s/claude/fast-at")
            .is_some()
    );
    assert_eq!(ambiguous[claude_uid].1, retained);
    assert_eq!(ambiguous[codex_uid], corrected[codex_uid]);

    fixture_sync(
        &index,
        "c1.collision",
        "c1.requalified",
        vec![],
        vec![json!({"id": collision_id, "seq": 23})],
    );
    {
        let evidence = Evidence::open(&index).unwrap().unwrap();
        assert!(matches!(
            evidence.lookup("a", "standard").unwrap(),
            Match::Unqualified
        ));
        for response in ["fast-at", "fast-before"] {
            let Match::Executed(_, binding) = evidence.lookup("a", response).unwrap() else {
                panic!("the remaining request should qualify");
            };
            let previously_priced = &corrected[claude_uid].1.price_evidence
                [&format!("fixture/claude/a/s/claude/{response}")];
            assert_eq!(binding.id, previously_priced.id);
            assert!(binding.withdrawal_ordinal > previously_priced.withdrawal_ordinal);
        }
    }
    fixture_refusal(&index, "c1.requalified");
}

#[test]
fn magpie_does_not_value_a_codex_pair_shared_by_native_tuples() {
    use crate::magpie::tests::{fixture_row, fixture_sync};

    let _prices = crate::pricing::runtime::fixture_prices();
    let fixture = Fixture::new("magpie-codex-ambiguous");
    fixture.seed_codex("first", None);
    fixture.seed_codex("second", None);
    fixture.admit();
    let index = crate::analytics_index_path(&fixture.options.cache);
    let mut row = fixture_row(1, "session", "response");
    row["provider"] = json!("codex");
    row["served"] = json!("gpt-6.1-sol");
    row["tier_served"] = json!("default");
    row["in"] = json!(7);
    row["out"] = json!(0);
    fixture_sync(&index, "now", "c1.cutover", vec![], vec![]);
    fixture_sync(&index, "c1.cutover", "c1.ingested", vec![row], vec![]);
    let sessions = drain(&mut fixture.open());
    assert_eq!(sessions.len(), 2);
    for session in sessions.values() {
        assert_eq!(session.steps.len(), 1);
        assert_eq!(session.steps[0].cost.usd_est, None);
    }
}

struct Fixture {
    root: PathBuf,
    options: Options,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("semon-p4-{}-{name}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dir = &root;
        let options = Options {
            claude_home: dir.join("claude"),
            claude_json: dir.join("claude.json"),
            codex_home: dir.join("codex"),
            copilot_home: dir.join("copilot"),
            cache: dir.join("state/index.json"),
            proc_root: dir.join("proc"),
            annotations: dir.join("annotations"),
            all: true,
            ..Options::default()
        };
        // Runtime data is irrelevant even when present. An empty ordinary
        // home still lets the legacy oracle publish its native rows.
        fs::create_dir_all(&options.proc_root).unwrap();
        Self { root, options }
    }

    fn seed(&self, id: &str) -> PathBuf {
        let path = self
            .options
            .claude_home
            .join(format!("projects/-work-fixture/{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "{}\n",
                json!({
                    "type":"user", "uuid":format!("{id}-prompt"), "sessionId":id,
                    "timestamp":"2026-11-24T00:00:00Z",
                    "message":{"role":"user","content":"PRIVATE-P4-FIXTURE"}
                })
            ),
        )
        .unwrap();
        append(&path, id, 1);
        path
    }

    fn seed_codex(&self, id: &str, parent: Option<&str>) {
        let path = self
            .options
            .codex_home
            .join(format!("sessions/rollout-{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let records = [
            json!({"type":"session_meta", "timestamp":"2026-11-24T00:00:00Z", "payload":{
                "id":id, "cwd":"/work/synthetic", "originator":"codex_exec",
                "thread_source":if parent.is_some() { "subagent" } else { "user" },
                "parent_thread_id":parent, "agent_path":parent.map(|_| "root/worker")
            }}),
            json!({"type":"turn_context", "timestamp":"2026-11-24T00:00:01Z", "payload":{"model":"gpt-6-sol"}}),
            json!({"type":"token_usage_record", "timestamp":"2026-11-24T00:01:00Z", "payload":{
                "thread_id":id, "session_id":"session", "turn_id":"turn", "response_id":"response",
                "usage":{"input_tokens":7,"output_tokens":0,"total_tokens":7,"cached_input_tokens":0,
                         "cache_write_input_tokens":0,"reasoning_output_tokens":0}
            }}),
        ];
        let mut file = fs::File::create(path).unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    }

    fn admit(&self) {
        admit_warehouse(&self.options, || false).unwrap();
    }

    fn open(&self) -> WarehouseAnalyticsInput {
        WarehouseAnalyticsInput::open(&self.options, NAMESPACE).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn append(path: &Path, id: &str, index: u32) {
    let native_id = format!("{id}-{index}");
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    writeln!(
        file,
        "{}",
        json!({
            "type":"assistant", "uuid":native_id, "sessionId":id,
            "timestamp":format!("2026-11-24T00:{index:02}:00Z"),
            "message":{"id":native_id,"role":"assistant","model":"claude-sonnet-4-5",
                       "content":[{"type":"text","text":"PRIVATE-P4-FIXTURE"}],
                       "usage":{"input_tokens":10,"output_tokens":5}}
        })
    )
    .unwrap();
}

fn drain(
    input: &mut impl AnalyticsInput<Error = rusqlite::Error>,
) -> BTreeMap<String, semon_asi::AdmittedSession> {
    let mut checkpoint = None;
    let mut sessions = BTreeMap::new();
    for _ in 0..16 {
        let batch = input.read_admitted(checkpoint.as_deref(), BUDGET).unwrap();
        checkpoint = Some(batch.checkpoint);
        for change in batch.changes {
            match change {
                SessionChange::Admitted(session) => {
                    assert!(
                        sessions
                            .insert(session.session_uid.clone(), *session)
                            .is_none()
                    );
                }
                SessionChange::SourceRestored { .. } => {}
                other => panic!("unexpected change {other:?}"),
            }
        }
        if batch.complete {
            assert_eq!(
                batch.reconciliation,
                Reconciliation::ReplaceNamespace {
                    session_uids: sessions.keys().cloned().collect(),
                }
            );
            return sessions;
        }
    }
    panic!("inventory did not terminate");
}

fn logical_rows(
    rows: &BTreeMap<String, semon_asi::AdmittedSession>,
) -> Vec<semon_asi::ProjectedSession> {
    rows.values()
        .map(|session| project(session).unwrap())
        .collect()
}

#[test]
fn cold_start_warehouse_matches_semantic_origin() {
    let fixture = Fixture::new("cold");
    fixture.seed("a");
    fixture.seed_codex("codex-fixture", None);
    let capture = crate::test_hooks::register(&fixture.options.cache, |point| {
        assert_ne!(
            point, "runtime_captured",
            "warehouse admission captured runtime"
        );
    });
    fixture.admit();
    drop(capture);
    let path = crate::analytics_index_path(&fixture.options.cache);
    let db = Connection::open(&path).unwrap();
    let (catalog, journal, captures): (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM session_catalog),(SELECT count(*) FROM silver_change),
                (SELECT count(*) FROM fact_process_observation)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((catalog, journal, captures), (0, 0, 0));

    let actual = drain(&mut fixture.open());
    assert_eq!(actual.len(), 2);
    assert_eq!(actual["fixture/codex/codex-fixture"].steps.len(), 1);
    assert!(actual.values().all(|session| session.steps.len() == 1));
    // Exercise the real writer and its manifest checkpoint through several batches.
    let mut input = fixture.open();
    let mut store = Store::open(&fixture.root.join("warehouse-analytics")).unwrap();
    assert!(
        !publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            Versions::default(),
            BUDGET
        )
        .unwrap()
        .complete
    );
    assert!(
        publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            Versions::default(),
            BUDGET
        )
        .unwrap()
        .complete
    );
    assert_eq!(store.live_map().len(), 2);
    let projected = logical_rows(&actual);
    assert!(!format!("{projected:?}").contains("PRIVATE-P4-FIXTURE"));

    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let expected = drain(&mut SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap());
    assert_eq!(projected, logical_rows(&expected));
}

#[test]
fn copilot_session_fact_requires_committed_start_evidence() {
    use semon_asi::Cell;

    let fixture = Fixture::new("copilot-session");
    let id = "00000000-0000-4000-8000-000000000003";
    let path = fixture
        .options
        .copilot_home
        .join(format!("session-state/{id}/events.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::File::create(path).unwrap();
    for record in [
        json!({
            "type":"session.start", "id":"copilot-start", "timestamp":"2026-10-03T08:00:00Z",
            "data":{"sessionId":id, "version":1, "copilotVersion":"1.0.91", "selectedModel":"gpt-test"}
        }),
        json!({
            "type":"session.shutdown", "id":"copilot-stop", "timestamp":"2026-10-03T08:00:01Z",
            "data":{"modelMetrics":{"gpt-test":{"usage":{
                "inputTokens":11,"outputTokens":3,"cacheReadTokens":2,"cacheWriteTokens":0,"reasoningTokens":1
            }}}}
        }),
    ] {
        writeln!(file, "{record}").unwrap();
    }
    drop(file);
    fixture.admit();

    let uid = format!("{NAMESPACE}/copilot/{id}");
    let sessions = drain(&mut fixture.open());
    assert_eq!(sessions.len(), 1);
    let session = &sessions[&uid];
    assert_eq!(session.session.native_session_id, id);
    let rows = project(session).unwrap().tables;
    assert_eq!(rows["fact_session"].len(), 1);
    let row = &rows["fact_session"][0];
    assert_eq!(row["session_uid"], Cell::Text(Some(uid.clone())));
    assert_eq!(row["step_count"], Cell::Integer(Some(0)));
    assert_eq!(row["input_tokens"], Cell::Integer(Some(0)));
    assert_eq!(row["output_tokens"], Cell::Integer(Some(0)));
    assert_eq!(row["usd_est"], Cell::Float(None));
    assert_eq!(row["reported_usd"], Cell::Float(None));
    for table in ["fact_step", "fact_turn", "fact_tool_call"] {
        assert!(!rows.contains_key(table));
    }

    // Leave the inventory and ledger intact, but remove the committed identity proof.
    let db = Connection::open(crate::analytics_index_path(&fixture.options.cache)).unwrap();
    assert_eq!(
        db.execute(
            "DELETE FROM fact_session_observation WHERE kind='session-id' AND native_id=?1",
            [id],
        )
        .unwrap(),
        1
    );
    let batch = fixture.open().read_admitted(None, BUDGET).unwrap();
    assert!(batch.complete);
    assert!(matches!(
        batch.changes.as_slice(),
        [SessionChange::Pending { session_uid }] if session_uid == &uid
    ));
}

#[test]
fn both_harnesses_preserve_evidence_turns_and_usage() {
    use semon_asi::input::UsageOwner::{Copied, Exclusive};

    let fixture = Fixture::new("usage");
    let first = fixture.seed("a");
    let second = fixture.seed("b");
    for (file, session) in [(&first, "a"), (&second, "b")] {
        let mut file = OpenOptions::new().append(true).open(file).unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type":"assistant", "uuid":"copy-uuid", "sessionId":session,
                "timestamp":"2026-11-24T00:02:00Z", "message":{
                    "id":"copied-message", "role":"assistant", "model":"claude-sonnet-4-5",
                    "content":[{"type":"text","text":"PRIVATE-P4-FIXTURE"}],
                    "usage":{"input_tokens":20,"output_tokens":5}
                }
            })
        )
        .unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type":"system", "subtype":"compact_boundary", "uuid":"compact-audit",
                "sessionId":session, "timestamp":"2026-11-24T00:03:00Z",
                "compactMetadata":{"trigger":"auto","preTokens":155000}
            })
        )
        .unwrap();
    }
    fixture.seed_codex("codex-root", None);
    fixture.seed_codex("codex-child", Some("codex-root"));
    fixture.admit();
    let actual = drain(&mut fixture.open());
    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let path = crate::analytics_index_path(&fixture.options.cache);
    let expected = drain(&mut SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap());
    assert_eq!(actual.len(), 4);
    assert_eq!(logical_rows(&actual), logical_rows(&expected));
    let repeated = drain(&mut fixture.open());
    for (uid, session) in &actual {
        // The semantic digest includes Catalog role metadata. Compare the
        // portable source evidence, and check the warehouse digest separately.
        assert_eq!(
            session.source_witness.sources,
            expected[uid].source_witness.sources
        );
        assert_eq!(session.source_witness, repeated[uid].source_witness);
        assert_eq!(session.steps, expected[uid].steps);
        assert_eq!(session.compactions, expected[uid].compactions);
    }

    let claude = &actual["fixture/claude/a"];
    assert_eq!(claude.steps[0].usage_owner, Exclusive);
    assert_eq!(claude.steps[1].usage_owner, Copied);
    assert_eq!(claude.steps[0].turn_uid, "fixture/claude/a/t/a-prompt");
    assert_eq!(claude.steps[1].turn_uid, claude.steps[0].turn_uid);
    assert_eq!(claude.compactions.len(), 1);
    let child = &actual["fixture/codex/codex-child"];
    let root = &actual["fixture/codex/codex-root"];
    assert_eq!(
        child.session.parent_session_uid.as_deref(),
        Some(root.session_uid.as_str())
    );
    assert_eq!(child.steps[0].turn_uid, "fixture/codex/codex-child/t/turn");
    assert_eq!(child.steps[0].usage_owner, Exclusive);
    let family_costs = |rows: &BTreeMap<String, semon_asi::AdmittedSession>| {
        crate::causal_trace::family_costs(rows.values().map(|session| {
            let cost = session
                .steps
                .iter()
                .filter(|step| step.usage_owner == Exclusive)
                .map(|step| step.cost.usd_est)
                .sum::<Option<f64>>();
            (
                session.session_uid.as_str(),
                session.session.parent_session_uid.as_deref(),
                cost,
            )
        }))
        .into_iter()
        .map(|(uid, cost)| (uid.to_owned(), cost))
        .collect::<BTreeMap<_, _>>()
    };
    let totals = family_costs(&actual);
    assert_eq!(totals, family_costs(&expected));
    assert_eq!(root.steps[0].cost.usd_est, None);
    assert_eq!(child.steps[0].cost.usd_est, None);
    assert_eq!(totals[&root.session_uid], None);
}

#[test]
fn claude_agent_without_sidecar_keeps_storage_parent() {
    let fixture = Fixture::new("storage-parent");
    let parent = fixture.seed("parent");
    let child = parent
        .parent()
        .unwrap()
        .join("parent/subagents/agent-child.jsonl");
    fs::create_dir_all(child.parent().unwrap()).unwrap();
    fs::write(&child, []).unwrap();
    append(&child, "child", 2);

    fixture.admit();
    let actual = drain(&mut fixture.open());
    assert_eq!(actual.len(), 2);
    let child = &actual["fixture/claude/child"];
    assert_eq!(
        child.session.parent_session_uid.as_deref(),
        Some("fixture/claude/parent")
    );
    assert_eq!(child.session.parent_method, ParentMethod::Native);

    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let path = crate::analytics_index_path(&fixture.options.cache);
    let expected = drain(&mut SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap());
    assert_eq!(logical_rows(&actual), logical_rows(&expected));
}

#[test]
fn watch_rescan_pins_a_drain_and_sees_next_append() {
    let fixture = Fixture::new("watch");
    fixture.seed("a");
    let path = fixture.seed("b");
    fixture.admit();
    let mut input = fixture.open();
    let first = input.read_admitted(None, BUDGET).unwrap();
    assert!(!first.complete);
    assert_eq!(input.read_admitted(None, BUDGET).unwrap(), first);
    append(&path, "b", 2);
    fixture.admit();
    let pinned = input
        .read_admitted(Some(&first.checkpoint), BUDGET)
        .unwrap();
    assert!(pinned.complete);
    let [
        SessionChange::SourceRestored { .. },
        SessionChange::Admitted(session),
    ] = pinned.changes.as_slice()
    else {
        panic!("unexpected watch continuation {:?}", pinned.changes);
    };
    assert_eq!(
        (session.session_uid.as_str(), session.steps.len()),
        ("fixture/claude/b", 1)
    );
    drop(input);
    let updated = drain(&mut fixture.open());
    assert_eq!(updated["fixture/claude/b"].steps.len(), 2);
}

#[test]
fn concurrent_admission_matches_single_run() {
    let fixture = Fixture::new("race");
    let path = fixture.seed("race");
    fixture.admit();
    let count = || {
        drain(&mut fixture.open())["fixture/claude/race"]
            .steps
            .len()
    };
    assert_eq!(count(), 1);
    append(&path, "race", 2);
    let (parsed, ready) = mpsc::channel();
    let (release, continue_scan) = mpsc::channel();
    std::thread::scope(|scope| {
        let options = &fixture.options;
        let stale = scope.spawn(move || {
            events::BEFORE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    parsed.send(()).unwrap();
                    continue_scan.recv_timeout(Duration::from_secs(20)).unwrap();
                }))
            });
            admit_warehouse(options, || false).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(20)).unwrap();
        append(&path, "race", 3);
        fixture.admit();
        assert_eq!(count(), 3);
        release.send(()).unwrap();
        stale.join().unwrap();
        assert_eq!(count(), 3);
    });
    let baseline = Fixture::new("baseline");
    let path = baseline.seed("race");
    append(&path, "race", 2);
    append(&path, "race", 3);
    baseline.admit();
    assert_eq!(
        logical_rows(&drain(&mut fixture.open())),
        logical_rows(&drain(&mut baseline.open()))
    );
}

#[test]
fn next_inventory_reflects_replacement_and_committed_withdrawal() {
    let fixture = Fixture::new("withdrawal");
    let path = fixture.seed("replace");
    fixture.admit();
    let mut store = Store::open(&fixture.root.join("warehouse-analytics")).unwrap();
    let publish = |store: &mut Store| {
        let mut input = fixture.open();
        assert!(
            publish_cycle(store, &mut input, NAMESPACE, Versions::default(), BUDGET)
                .unwrap()
                .complete
        );
    };
    publish(&mut store);
    let initial = drain(&mut fixture.open());
    let uid = "fixture/claude/replace";
    let replacement = path.with_extension("tmp");
    fs::write(&replacement, []).unwrap();
    append(&replacement, "replace", 2);
    fs::rename(&replacement, &path).unwrap();
    fixture.admit();
    let replaced = drain(&mut fixture.open());
    assert_eq!(replaced[uid].steps.len(), 1);
    assert_ne!(
        replaced[uid].steps[0].step_uid,
        initial[uid].steps[0].step_uid
    );
    assert_ne!(replaced[uid].source_witness, initial[uid].source_witness);
    publish(&mut store);

    // The regular Index owns withdrawals. Source disappearance alone does
    // not let the reader erase or mark a still-admitted warehouse identity.
    let namespace = Namespace::new("local").unwrap();
    let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
    producer.begin_full_scan().unwrap();
    fs::remove_file(path).unwrap();
    fixture.admit();
    assert_eq!(drain(&mut fixture.open()).len(), 1);
    producer.retain(&BTreeSet::new(), &mut false);
    publish(&mut store);
    assert!(store.live_map().contains_key(uid));
    assert!(store.manifest().source_missing.contains_key(uid));
}
