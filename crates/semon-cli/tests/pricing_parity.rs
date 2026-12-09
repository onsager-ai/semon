#![cfg(feature = "asi-query")]

use std::sync::Arc;

use semon_asi::{
    Cell, Row,
    historical_prices::step_evidence_sha256,
    input::{ManagedUsage, pricing_model_alias},
    read_pricing::{
        Connection, V_PRICE_WIDE_SQL, V_SESSION_COST_SQL, V_STEP_COST_SQL,
        V_TRANSCRIPT_STEP_COST_SQL, V_TURN_COST_SQL, params,
    },
};
use semon_sessions::pricing::parity::{
    BillingUsage, CostBuild, EffectiveTable, StepCost, adapt, add_bundled_google_history,
    normalize_recorded_rates, recorded_rates, recorded_snapshot, supplement_v2, turn_cost,
};
use serde_json::{Value, json};

const V1: &[u8] = include_bytes!("../../semon-sessions/src/pricing/fixtures/models-dev.json");
const V2: &[u8] = include_bytes!("../../semon-sessions/src/pricing/fixtures/models-dev-v2.json");
const ARGON_CHANGE: i64 = 1_796_083_200_000;

// SQL-only inputs let the differential cases cover incomplete usage too.
// The publication test below exercises the real store and query worker.
const INPUTS: &str = "
CREATE TABLE _asi_active_price (
    price_version VARCHAR, provider VARCHAR, model VARCHAR, model_alias VARCHAR, is_proxy BOOLEAN,
    rate_kind VARCHAR, tier VARCHAR, speed VARCHAR, service_tier VARCHAR, threshold_tokens BIGINT,
    unit VARCHAR, usd_per_unit DOUBLE, valid_from TIMESTAMP, valid_to TIMESTAMP,
    rate_status VARCHAR, fast_mode VARCHAR, fast_multiplier DOUBLE, source VARCHAR
);
CREATE TABLE fact_step (
    step_uid VARCHAR, session_uid VARCHAR, model_key VARCHAR, model_alias VARCHAR, provider VARCHAR,
    ts TIMESTAMP, speed VARCHAR, service_tier VARCHAR, prompt_size_tokens BIGINT,
    split_unknown BOOLEAN, cache_unknown BOOLEAN, usage_owner VARCHAR, evidence_sha256 VARCHAR,
    input_tokens BIGINT, cache_read_tokens BIGINT, cache_write_5m_tokens BIGINT,
    cache_write_1h_tokens BIGINT, output_tokens BIGINT, web_search_requests BIGINT,
    dt VARCHAR DEFAULT '1970-01-01', date_key BIGINT, repo_key VARCHAR DEFAULT 'unknown',
    context_tokens BIGINT, reasoning_tokens BIGINT
);
CREATE TABLE dim_price_override (
    step_uid VARCHAR, evidence_sha256 VARCHAR, usd_est DOUBLE, input_usd DOUBLE, cache_read_usd DOUBLE,
    cache_write_usd DOUBLE, output_usd DOUBLE, override_version VARCHAR, override_source VARCHAR
);
CREATE TABLE dim_session (session_uid VARCHAR, harness_key VARCHAR, reported_usd DOUBLE);
CREATE TABLE fact_turn (
    turn_uid VARCHAR, session_uid VARCHAR, run_id VARCHAR, selected_model VARCHAR, executed_model VARCHAR,
    started_at TIMESTAMP, ended_at TIMESTAMP, usage_status VARCHAR, input_tokens BIGINT,
    cached_input_tokens BIGINT, output_tokens BIGINT, cache_creation_tokens BIGINT, reasoning_tokens BIGINT,
    provider VARCHAR DEFAULT 'google', dt VARCHAR DEFAULT '2026-11-28',
    initiator VARCHAR, step_count BIGINT, provider_turn_id VARCHAR, thread_id VARCHAR,
    provider_instance_id VARCHAR, duration_ms BIGINT, usage_scope VARCHAR, has_subagents BOOLEAN,
    model_alias VARCHAR, speed VARCHAR, service_tier VARCHAR DEFAULT 'standard',
    prompt_size_tokens BIGINT, _gen BIGINT
);
CREATE TABLE fact_antigravity_transcript_step (
    session_uid VARCHAR, step_index BIGINT, observed_at TIMESTAMP, step_kind VARCHAR,
    executed_model VARCHAR, input_tokens BIGINT, cache_read_tokens BIGINT, output_tokens BIGINT,
    cache_write_tokens BIGINT, dt VARCHAR DEFAULT '2026-11-28', provider VARCHAR DEFAULT 'google',
    model_alias VARCHAR, speed VARCHAR, service_tier VARCHAR DEFAULT 'standard',
    prompt_size_tokens BIGINT
);";

fn catalog() -> EffectiveTable {
    let mut v1: Value = serde_json::from_slice(V1).unwrap();
    let mut v2: Value = serde_json::from_slice(V2).unwrap();
    let anthropic = v1["anthropic"]["models"].as_object_mut().unwrap();
    anthropic.insert(
        "claude-new".into(),
        json!({
            "id": "claude-new",
            "cost": {
                "input": 3, "output": 15, "cache_read": 0.3,
                "tiers": [{"tier": {"type": "context", "size": 272000}, "input": 6, "output": 30, "cache_read": 0.6}]
            },
            "experimental": {"modes": {"fast": {"cost": {"input": 8, "output": 40, "cache_read": 0.8}}}}
        }),
    );
    for (provider, id) in [
        ("openai", "amb-20260101"),
        ("openai", "amb-20260102"),
        ("openai", "routed"),
        ("anthropic", "routed-20260101"),
        ("openai", "boundary-20260101"),
    ] {
        v1[provider]["models"][id] =
            json!({"id": id, "cost": {"input": 1, "output": 2, "cache_read": 0.1}});
    }
    for id in ["boundary", "sentinel"] {
        v1["openai"]["models"][id] = json!({
            "id": id, "cost": {"tiers": [{"tier": {"type": "context", "size": 100}}]}
        });
    }
    v1["openai"]["models"]["sentinel"]["cost"]["input"] = json!(2);
    v1["google"] = json!({"id": "google", "models": {
        "gemini-4-neon": {"id": "gemini-4-neon", "cost": {"input": 3, "output": 15}},
        "gemini-4-carbon": {"id": "gemini-4-carbon", "cost": {"input": 4, "cache_read": 0.20, "output": 20}}
    }});

    let observe = |v1: &Value, v2: &Value, at, previous: Option<&EffectiveTable>| {
        let base = serde_json::to_vec(v1).unwrap();
        let mut table = adapt(&base, at).unwrap();
        supplement_v2(
            &mut table,
            &base,
            &serde_json::to_vec(v2).unwrap(),
            at,
            previous,
        )
        .unwrap();
        table.observe_rates(previous).unwrap();
        table
    };
    let first = observe(&v1, &v2, 100, None);
    v1["anthropic"]["models"]["claude-new"]["cost"]["input"] = json!(4);
    let second = observe(&v1, &v2, 200, Some(&first));
    v2["anthropic"]["models"]["claude-new"]["cost"]["text"]["input"]["cache"]["write"]["1h"] =
        json!(8);
    let third = observe(&v1, &v2, 300, Some(&second));
    v1["anthropic"]["models"]["claude-new"]["cost"]["tiers"][0]["output"] = json!(35);
    let mut table = observe(&v1, &v2, 400, Some(&third));
    add_bundled_google_history(&mut table);

    let snapshot = recorded_snapshot(&table);
    let recorded = recorded_rates(&snapshot, &table.fingerprint).unwrap();
    assert!(recorded.iter().any(|r| r.source == "bundled_google"));
    // The live Rust evaluator supports a dated web-request rate. models.dev's
    // v1/v2 adapters cannot author it, so add this synthetic history directly.
    let mut fixture: Value = serde_json::from_str(&snapshot).unwrap();
    fixture["history"]["anthropic"]["claude-new"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "selector": {"fast": false, "threshold": null, "kind": "web_search"},
            "intervals": [
                {"valid_from": 250, "valid_to": null, "learned_at": 250,
                 "amount": 10.0, "source": "models_dev"}
            ]
        }));
    for (provider, intervals) in [
        (
            "openai",
            json!([
                {"valid_from": 100, "valid_to": 300, "learned_at": 100,
                 "amount": 1.0, "source": "models_dev"},
                {"valid_from": 500, "valid_to": null, "learned_at": 500,
                 "amount": 3.0, "source": "models_dev"}
            ]),
        ),
        (
            "anthropic",
            json!([
                {"valid_from": 200, "valid_to": 400, "learned_at": 200,
                 "amount": 2.0, "source": "models_dev"}
            ]),
        ),
    ] {
        fixture["history"][provider]["dated-overlap"] = json!([{
            "selector": {"fast": false, "threshold": null, "kind": "input"},
            "intervals": intervals
        }]);
    }
    serde_json::from_value(fixture).unwrap()
}

struct Fixture {
    db: Connection,
    table: Arc<EffectiveTable>,
}

impl Fixture {
    fn new() -> Self {
        let table = Arc::new(catalog());
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(INPUTS).unwrap();
        {
            let mut insert = db
                .prepare(
                    "INSERT INTO _asi_active_price VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                    epoch_ms(CAST(? AS BIGINT)), epoch_ms(CAST(? AS BIGINT)), ?, ?, ?, ?)",
                )
                .unwrap();
            for row in normalize_recorded_rates(&table) {
                insert
                    .execute(params![
                        row.fingerprint,
                        row.provider,
                        row.model,
                        row.model_alias,
                        row.is_proxy,
                        row.kind,
                        row.tier,
                        row.speed,
                        row.service_tier,
                        row.threshold_tokens,
                        row.unit,
                        row.usd_per_unit,
                        row.valid_from,
                        row.valid_to,
                        row.rate_status,
                        row.fast_mode,
                        row.fast_multiplier,
                        row.source
                    ])
                    .unwrap();
            }
        }
        for (name, sql) in [
            ("v_price_wide", V_PRICE_WIDE_SQL),
            ("v_step_cost", V_STEP_COST_SQL),
            ("v_turn_cost", V_TURN_COST_SQL),
            ("v_transcript_step_cost", V_TRANSCRIPT_STEP_COST_SQL),
            ("v_session_cost", V_SESSION_COST_SQL),
        ] {
            db.execute_batch(&format!("CREATE VIEW {name} AS {sql}"))
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        Self { db, table }
    }

    fn add_step(&self, id: &str, provider: &str, model: &str, u: &BillingUsage) {
        self.db.execute(
            "INSERT INTO fact_step (step_uid, session_uid, model_key, model_alias, provider, ts,
                speed, service_tier, prompt_size_tokens, split_unknown, cache_unknown, usage_owner,
                evidence_sha256, input_tokens, cache_read_tokens, cache_write_5m_tokens,
                cache_write_1h_tokens, output_tokens, web_search_requests)
             VALUES (?, 'claude', ?, ?, ?, epoch_ms(CAST(? AS BIGINT)), ?, ?, ?, ?, ?,
                'exclusive', NULL, ?, ?, ?, ?, ?, ?)",
            params![id, model, pricing_model_alias(model), provider, u.timestamp, u.speed, u.service_tier,
                u.prompt_size, u.split_unknown, u.cache_unknown, u.input, u.cache_read,
                u.cache_write_5m, u.cache_write_1h, u.output, u.web_search_requests],
        ).unwrap();
    }

    fn rust(&self, provider: &str, model: &str, usage: &BillingUsage) -> StepCost {
        let mut cost = CostBuild::with_table(self.table.clone());
        cost.observe(provider, Some(model), usage);
        cost.finish_step()
    }

    fn step(&self, id: &str) -> StepCost {
        self.db
            .query_row(
                "SELECT usd_est, input_usd, cache_read_usd, cache_write_usd, output_usd
             FROM v_step_cost WHERE step_uid = ?",
                [id],
                cost_columns,
            )
            .unwrap()
    }

    fn classification(&self, id: &str) -> (String, Option<String>, Option<f64>, Option<f64>) {
        self.db.query_row(
            "SELECT price_basis, unpriced_reason, exact_usd, proxy_usd FROM v_step_cost WHERE step_uid = ?",
            [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap()
    }

    fn assert_step(
        &self,
        id: &str,
        provider: &str,
        model: &str,
        usage: &BillingUsage,
        priced: bool,
    ) {
        self.add_step(id, provider, model, usage);
        let rust = self.rust(provider, model, usage);
        assert_eq!(rust.list.is_some(), priced, "{id} Rust fixture");
        same_cost(id, rust, self.step(id));
    }
}

fn cost_columns(
    row: &semon_asi::read_pricing::DuckdbRow<'_>,
) -> Result<StepCost, semon_asi::read_pricing::DuckdbError> {
    Ok(StepCost {
        list: row.get(0)?,
        fresh_input: row.get(1)?,
        cache_read: row.get(2)?,
        cache_write: row.get(3)?,
        output: row.get(4)?,
    })
}

fn same_cost(label: &str, rust: StepCost, sql: StepCost) {
    for (kind, rust, sql) in [
        ("total", rust.list, sql.list),
        ("input", rust.fresh_input, sql.fresh_input),
        ("cache_read", rust.cache_read, sql.cache_read),
        ("cache_write", rust.cache_write, sql.cache_write),
        ("output", rust.output, sql.output),
    ] {
        same_amount(&format!("{label} {kind}"), rust, sql);
    }
}

fn same_amount(label: &str, rust: Option<f64>, sql: Option<f64>) {
    assert_eq!(
        rust.is_some(),
        sql.is_some(),
        "{label}: Rust {rust:?}, SQL {sql:?}"
    );
    if let (Some(rust), Some(sql)) = (rust, sql) {
        assert!((rust - sql).abs() < 1e-6, "{label}: Rust {rust}, SQL {sql}");
    }
}

#[test]
fn claude_and_staggered_changes_match_rust_at_every_endpoint() {
    let fixture = Fixture::new();
    let mut usage = BillingUsage {
        input: 100_000,
        output: 20_000,
        cache_read: 15_000,
        cache_write_5m: 5_000,
        cache_write_1h: 6_000,
        prompt_size: 140_000,
        ..Default::default()
    };
    for at in [99, 100, 199, 200, 249, 250, 299, 300, 399, 400, 401] {
        usage.timestamp = Some(at);
        usage.web_search_requests = u64::from(at >= 250) * 3;
        fixture.assert_step(
            &format!("ordinary-{at}"),
            "anthropic",
            "claude-new[1m]",
            &usage,
            at >= 100,
        );
    }
    usage.timestamp = Some(400);
    usage.prompt_size = 272_000;
    fixture.assert_step("exact-threshold", "anthropic", "claude-new", &usage, true);
    usage.prompt_size += 1;
    fixture.assert_step("long", "anthropic", "claude-new", &usage, true);
    usage.speed = Some("fast".into());
    fixture.assert_step(
        "fast-over-standard-threshold",
        "anthropic",
        "claude-new",
        &usage,
        false,
    );
    assert_eq!(
        fixture
            .classification("fast-over-standard-threshold")
            .1
            .as_deref(),
        Some("missing_long_context_rate")
    );
    usage.prompt_size = 272_000;
    usage.cache_write_5m = 0;
    usage.cache_write_1h = 0;
    fixture.assert_step("fast-short", "anthropic", "claude-new", &usage, true);
    usage.timestamp = None;
    fixture.assert_step("missing-ts", "anthropic", "claude-new", &usage, false);
}

#[test]
fn codex_gateway_and_per_provider_alias_precedence_match_rust() {
    let fixture = Fixture::new();
    let usage = BillingUsage {
        timestamp: Some(300),
        input: 90_000,
        cache_read: 10_000,
        output: 3_000,
        ..Default::default()
    };
    for (id, model, priced) in [
        ("codex", "gpt-6.1-sol", true),
        ("gateway", "onsager/codex/gpt-6.1-sol", true),
        ("nested", "onsager/codex/a/gpt-6.1-sol", false),
        ("ambiguous", "amb", false),
        ("exact", "amb-20260101", true),
        ("cross-provider", "gateway/routed", false),
        ("boundary-only", "boundary", true),
    ] {
        fixture.assert_step(id, "openai", model, &usage, priced);
    }
    for id in ["ambiguous", "cross-provider"] {
        assert_eq!(
            fixture.classification(id).1.as_deref(),
            Some("ambiguous_model")
        );
    }
    let (basis, _, exact, proxy) = fixture.classification("gateway");
    assert_eq!(basis, "proxy_gateway");
    assert_eq!(exact, None);
    same_amount(
        "gateway proxy",
        fixture.rust("openai", "gpt-6.1-sol", &usage).list,
        proxy,
    );

    for (id, model) in [
        ("auto-group", "group/auto-gpt-6.1-sol"),
        ("auto-onsager", "onsager/auto/gpt-6.1-sol"),
    ] {
        fixture.add_step(id, "openai", model, &usage);
        let (basis, reason, exact, proxy) = fixture.classification(id);
        assert_eq!(
            (basis.as_str(), reason, exact),
            ("proxy_gateway", None, None)
        );
        same_amount(
            id,
            fixture.rust("openai", "gpt-6.1-sol", &usage).list,
            proxy,
        );
    }

    let mut empty = BillingUsage {
        timestamp: Some(300),
        prompt_size: 101,
        ..Default::default()
    };
    fixture.assert_step("sentinel", "openai", "sentinel", &empty, false);
    assert_eq!(
        fixture.classification("sentinel").1.as_deref(),
        Some("missing_long_context_rate")
    );
    empty.prompt_size = 100;
    fixture.assert_step("zero-priced", "openai", "sentinel", &empty, true);
    fixture.assert_step("zero-no-rate", "openai", "nonexistent", &empty, false);
    empty.speed = Some("fast".into());
    fixture.assert_step("zero-no-fast-rate", "openai", "sentinel", &empty, false);
}

#[test]
fn dated_provider_overlap_and_gap_match_rust_at_each_boundary() {
    let fixture = Fixture::new();
    let cases = [
        (99, None, Some("missing_model")),
        (100, Some(1.0), None),
        (199, Some(1.0), None),
        (200, None, Some("ambiguous_model")),
        (299, None, Some("ambiguous_model")),
        (300, Some(2.0), None),
        (399, Some(2.0), None),
        (400, None, Some("missing_model")),
        (499, None, Some("missing_model")),
        (500, Some(3.0), None),
    ];
    for (at, usd, reason) in cases {
        let id = format!("dated-overlap-{at}");
        fixture.assert_step(
            &id,
            "openai",
            "gateway/dated-overlap",
            &BillingUsage {
                timestamp: Some(at),
                input: 1_000_000,
                ..Default::default()
            },
            usd.is_some(),
        );
        let (_, actual_reason, exact_usd, proxy_usd) = fixture.classification(&id);
        assert_eq!(actual_reason.as_deref(), reason, "{id}");
        same_amount(&id, usd, exact_usd);
        assert_eq!(proxy_usd, None, "{id}");
    }
    let rows: usize = fixture
        .db
        .query_row("SELECT count(*) FROM v_step_cost", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, cases.len());
}

#[test]
fn google_step_gates_and_argon_change_match_rust() {
    let fixture = Fixture::new();
    let mut usage = BillingUsage {
        timestamp: Some(ARGON_CHANGE - 1),
        input: 30_000,
        cache_read: 10_000,
        output: 2_000,
        service_tier: Some("standard".into()),
        ..Default::default()
    };
    fixture.assert_step(
        "argon-before",
        "google",
        "google/gemini-4-argon",
        &usage,
        true,
    );
    usage.timestamp = Some(ARGON_CHANGE);
    fixture.assert_step("argon-after", "google", "gemini-4-argon", &usage, true);
    assert!(fixture.step("argon-after").list.unwrap() > fixture.step("argon-before").list.unwrap());
    fixture.assert_step(
        "no-google-alias",
        "google",
        "gemini-4-argon[1m]",
        &usage,
        false,
    );
    fixture.assert_step(
        "no-cross-provider",
        "openai",
        "google/gemini-4-argon",
        &usage,
        false,
    );
    usage.speed = Some("fast".into());
    fixture.assert_step("no-google-fast", "google", "gemini-4-argon", &usage, false);
    usage.speed = None;
    usage.split_unknown = true;
    fixture.assert_step(
        "no-google-unknown-split",
        "google",
        "gemini-4-argon",
        &usage,
        false,
    );
    usage.split_unknown = false;
    usage.service_tier = None;
    fixture.assert_step(
        "requires-standard",
        "google",
        "gemini-4-argon",
        &usage,
        false,
    );
    usage.service_tier = Some("standard".into());
    usage.cache_write_5m = 5;
    fixture.assert_step(
        "unsupported-write-5m",
        "google",
        "gemini-4-argon",
        &usage,
        false,
    );
    usage.cache_write_5m = 0;
    usage.cache_write_1h = 5;
    fixture.assert_step(
        "unsupported-write-1h",
        "google",
        "gemini-4-argon",
        &usage,
        false,
    );
    usage.cache_write_1h = 0;
    usage.cache_unknown = true;
    fixture.assert_step(
        "no-google-unknown-cache",
        "google",
        "gemini-4-argon",
        &usage,
        false,
    );
}

#[test]
fn managed_turns_match_rust_across_the_argon_change_and_reject_invalid_usage() {
    let fixture = Fixture::new();
    fixture.db.execute_batch("INSERT INTO dim_session VALUES ('ag', 'antigravity', NULL), ('other', 'copilot', NULL)").unwrap();
    let complete = ManagedUsage {
        status: Some("complete"),
        input_tokens: Some(40_000),
        cached_input_tokens: Some(10_000),
        output_tokens: Some(3_000),
        reasoning_tokens: Some(1_000),
        ..Default::default()
    };
    type TurnCase<'a> = (
        &'a str,
        Option<&'a str>,
        Option<i64>,
        Option<i64>,
        ManagedUsage,
        bool,
    );
    let cases: Vec<TurnCase<'_>> = vec![
        (
            "carbon",
            Some("google/gemini-4-carbon"),
            Some(ARGON_CHANGE),
            None,
            complete.clone(),
            true,
        ),
        (
            "spans-boundary",
            Some("google/gemini-4-argon"),
            Some(ARGON_CHANGE - 1),
            Some(ARGON_CHANGE),
            complete.clone(),
            true,
        ),
        (
            "use-start",
            None,
            Some(ARGON_CHANGE - 1),
            None,
            complete.clone(),
            true,
        ),
        (
            "unknown-model",
            Some("gemini-unknown"),
            Some(ARGON_CHANGE),
            None,
            complete.clone(),
            false,
        ),
        (
            "partial",
            None,
            Some(ARGON_CHANGE),
            None,
            ManagedUsage {
                status: Some("partial"),
                ..complete.clone()
            },
            false,
        ),
        (
            "cache-creation",
            None,
            Some(ARGON_CHANGE),
            None,
            ManagedUsage {
                cache_creation_tokens: Some(1),
                ..complete.clone()
            },
            false,
        ),
        (
            "missing-input",
            None,
            Some(ARGON_CHANGE),
            None,
            ManagedUsage {
                input_tokens: None,
                ..complete.clone()
            },
            false,
        ),
        (
            "missing-cache",
            None,
            Some(ARGON_CHANGE),
            None,
            ManagedUsage {
                cached_input_tokens: None,
                ..complete.clone()
            },
            false,
        ),
        (
            "missing-output",
            None,
            Some(ARGON_CHANGE),
            None,
            ManagedUsage {
                output_tokens: None,
                ..complete.clone()
            },
            false,
        ),
        (
            "inconsistent-input",
            None,
            Some(ARGON_CHANGE),
            None,
            ManagedUsage {
                input_tokens: Some(5),
                ..complete.clone()
            },
            false,
        ),
        (
            "inconsistent-output",
            None,
            Some(ARGON_CHANGE),
            None,
            ManagedUsage {
                output_tokens: Some(5),
                ..complete.clone()
            },
            false,
        ),
        (
            "missing-timestamp",
            None,
            None,
            None,
            complete.clone(),
            false,
        ),
        (
            "missing-rate",
            Some("gemini-4-neon"),
            Some(200),
            None,
            complete,
            false,
        ),
    ];
    for (id, executed, start, end, usage, priced) in cases {
        let selected = "gemini-4-argon";
        fixture.db.execute(
            "INSERT INTO fact_turn (turn_uid, session_uid, run_id, selected_model, executed_model, started_at, ended_at, usage_status, input_tokens, cached_input_tokens, output_tokens, cache_creation_tokens, reasoning_tokens) VALUES (?, 'ag', 'run', ?, ?, epoch_ms(CAST(? AS BIGINT)), epoch_ms(CAST(? AS BIGINT)), ?, ?, ?, ?, ?, ?)",
            params![id, selected, executed, start, end, usage.status, usage.input_tokens,
                usage.cached_input_tokens, usage.output_tokens, usage.cache_creation_tokens, usage.reasoning_tokens],
        ).unwrap();
        let rust = end
            .or(start)
            .and_then(|at| turn_cost(&fixture.table, executed.unwrap_or(selected), at, &usage));
        assert_eq!(rust.is_some(), priced, "{id}");
        let expected = if let Some(total) = rust {
            let input = usage.input_tokens.unwrap() as u64;
            let cached = usage.cached_input_tokens.unwrap() as u64;
            let mut cost = fixture.rust(
                "google",
                executed.unwrap_or(selected),
                &BillingUsage {
                    timestamp: end.or(start),
                    input: input - cached,
                    cache_read: cached,
                    output: usage.output_tokens.unwrap() as u64,
                    prompt_size: input,
                    service_tier: Some("standard".into()),
                    ..Default::default()
                },
            );
            cost.list = Some(total);
            cost
        } else {
            StepCost::default()
        };
        let sql = fixture.db.query_row(
            "SELECT usd_est, input_usd, cache_read_usd, cache_write_usd, output_usd FROM v_turn_cost WHERE turn_uid = ?",
            [id], cost_columns,
        ).unwrap();
        same_cost(id, expected, sql);
    }

    fixture.db.execute_batch(
        "INSERT INTO fact_turn (turn_uid, session_uid, run_id, selected_model, executed_model, started_at, ended_at, usage_status, input_tokens, cached_input_tokens, output_tokens, cache_creation_tokens, reasoning_tokens) SELECT 'unlinked', 'ag', NULL, selected_model, executed_model,
            started_at, ended_at, usage_status, input_tokens, cached_input_tokens, output_tokens,
            cache_creation_tokens, reasoning_tokens FROM fact_turn WHERE turn_uid = 'spans-boundary';
         INSERT INTO fact_turn (turn_uid, session_uid, run_id, selected_model, executed_model, started_at, ended_at, usage_status, input_tokens, cached_input_tokens, output_tokens, cache_creation_tokens, reasoning_tokens, provider) SELECT 'unmanaged', 'other', run_id, selected_model, executed_model,
            started_at, ended_at, usage_status, input_tokens, cached_input_tokens, output_tokens,
            cache_creation_tokens, reasoning_tokens, 'copilot' FROM fact_turn WHERE turn_uid = 'spans-boundary';"
    ).unwrap();
    let excluded: i64 = fixture
        .db
        .query_row(
            "SELECT count(*) FROM v_turn_cost WHERE turn_uid IN ('unlinked', 'unmanaged')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(excluded, 0);
    let (session, turns): (Option<f64>, Option<f64>) = fixture.db.query_row(
        "SELECT usd_est, (SELECT sum(usd_est) FROM v_turn_cost) FROM v_session_cost WHERE session_uid = 'ag'",
        [], |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    assert!(turns.is_some());
    same_amount("managed session", turns, session);
}

#[test]
fn transcript_steps_match_google_step_pricing_with_native_selector_defaults() {
    let fixture = Fixture::new();
    fixture.db.execute(
        "INSERT INTO fact_antigravity_transcript_step
            (session_uid, step_index, observed_at, step_kind, executed_model, input_tokens, cache_read_tokens,
             output_tokens, cache_write_tokens, model_alias, prompt_size_tokens)
        VALUES
            ('ag', 1, epoch_ms(CAST(? AS BIGINT)), 'planner_response', 'google/gemini-4-argon', 8000, 1000, 600, NULL, 'google/gemini-4-argon', 9000),
            ('ag', 2, epoch_ms(CAST(? AS BIGINT)), 'checkpoint', 'google/gemini-4-argon', 8000, 1000, 600, NULL, 'google/gemini-4-argon', 9000),
            ('ag', 3, epoch_ms(CAST(? AS BIGINT)), 'planner_response', 'google/gemini-4-argon', 8000, NULL, 600, NULL, 'google/gemini-4-argon', NULL)",
        [ARGON_CHANGE; 3],
    ).unwrap();
    let usage = BillingUsage {
        timestamp: Some(ARGON_CHANGE),
        input: 8_000,
        cache_read: 1_000,
        output: 600,
        prompt_size: 9_000,
        service_tier: Some("standard".into()),
        ..Default::default()
    };
    let cost = fixture.rust("google", "google/gemini-4-argon", &usage);
    assert!(cost.list.is_some());
    for (index, expected) in [
        (1, cost),
        (2, StepCost::default()),
        (3, StepCost::default()),
    ] {
        let sql = fixture
            .db
            .query_row(
                "SELECT usd_est, input_usd, cache_read_usd, cache_write_usd, output_usd
             FROM v_transcript_step_cost WHERE step_index = ?",
                [index],
                cost_columns,
            )
            .unwrap();
        same_cost("transcript", expected, sql);
    }
}

fn custody_evidence(input: i64) -> Row {
    Row::from([
        ("session_uid", Cell::Text(Some("claude".into()))),
        ("ts", Cell::Timestamp(Some(300))),
        ("model_key", Cell::Text(Some("unknown".into()))),
        ("usage_owner", Cell::Text(Some("exclusive".into()))),
        ("input_tokens", Cell::Integer(Some(input))),
        ("output_tokens", Cell::Integer(Some(0))),
        ("cache_read_tokens", Cell::Integer(Some(0))),
        ("cache_write_5m_tokens", Cell::Integer(Some(0))),
        ("cache_write_1h_tokens", Cell::Integer(Some(0))),
        ("reasoning_tokens", Cell::Integer(None)),
        ("web_search_requests", Cell::Integer(Some(0))),
        ("speed", Cell::Text(None)),
        ("service_tier", Cell::Text(None)),
        ("prompt_size_tokens", Cell::Integer(Some(0))),
        ("split_unknown", Cell::Boolean(Some(false))),
    ])
}

#[test]
fn kiro_proxy_and_custody_do_not_override_exact_or_unverifiable_costs() {
    let fixture = Fixture::new();
    let u = BillingUsage {
        timestamp: Some(300),
        input: 19_000,
        output: 1_000,
        cache_read: 500,
        cache_unknown: true,
        ..Default::default()
    };
    fixture.add_step("kiro", "anthropic", "claude-new", &u);
    let (basis, reason, exact, proxy) = fixture.classification("kiro");
    assert_eq!(basis, "proxy_cache_50_50");
    assert_eq!(reason, None);
    assert_eq!(exact, fixture.rust("anthropic", "claude-new", &u).list);
    same_cost(
        "Kiro exact components",
        fixture.rust("anthropic", "claude-new", &u),
        fixture.step("kiro"),
    );
    let rust_proxy = fixture.rust(
        "anthropic",
        "claude-new",
        &BillingUsage {
            input: u.input / 2,
            cache_read: u.cache_read + u.input / 2,
            cache_unknown: false,
            ..u
        },
    );
    assert!(rust_proxy.list.is_some());
    same_amount("Kiro proxy", rust_proxy.list, proxy);
    fixture.add_step(
        "kiro-zero",
        "anthropic",
        "claude-new",
        &BillingUsage {
            timestamp: Some(300),
            cache_unknown: true,
            ..Default::default()
        },
    );
    assert_eq!(fixture.classification("kiro-zero").3, None);

    let hash = step_evidence_sha256(&custody_evidence(50)).unwrap();
    for (id, input, cache_unknown, model) in [
        ("verified", 50, false, "unknown"),
        ("tampered", 51, false, "unknown"),
        ("unknown-cache", 50, true, "unknown"),
        ("exact-wins", 50, false, "claude-new"),
    ] {
        let usage = BillingUsage {
            timestamp: Some(300),
            input,
            cache_unknown,
            ..Default::default()
        };
        fixture.add_step(id, "anthropic", model, &usage);
        let evidence = step_evidence_sha256(&custody_evidence(input as i64)).unwrap();
        fixture
            .db
            .execute(
                "UPDATE fact_step SET evidence_sha256 = ? WHERE step_uid = ?",
                params![evidence, id],
            )
            .unwrap();
        fixture.db.execute(
            "INSERT INTO dim_price_override VALUES (?, ?, 1.75, 1.0, 0.25, 0.5, NULL, 'custody-v5:old', 'custody_v5')",
            params![id, hash],
        ).unwrap();
        let cost = if id == "verified" {
            assert_eq!(fixture.classification(id).0, "custody");
            StepCost {
                list: Some(1.75),
                fresh_input: Some(1.0),
                cache_read: Some(0.25),
                cache_write: Some(0.5),
                output: None,
            }
        } else {
            fixture.rust("anthropic", model, &usage)
        };
        same_cost(id, cost, fixture.step(id));
    }
}

#[test]
fn session_rollup_preserves_reported_cost_and_excludes_copied_usage() {
    let fixture = Fixture::new();
    fixture.db.execute_batch(
        "INSERT INTO dim_session VALUES ('claude', 'claude', 0.75), ('copilot', 'copilot', 0.41), ('t3', 't3', NULL)"
    ).unwrap();
    let usage = BillingUsage {
        timestamp: Some(300),
        input: 100_000,
        output: 10_000,
        ..Default::default()
    };
    fixture.add_step("exclusive", "anthropic", "claude-new", &usage);
    fixture.add_step("copied", "anthropic", "claude-new", &usage);
    fixture.add_step("t3", "t3", "gpt-6.1-sol", &usage);
    fixture
        .db
        .execute_batch(
            "UPDATE fact_step SET usage_owner = 'copied' WHERE step_uid = 'copied';
         UPDATE fact_step SET session_uid = 't3' WHERE step_uid = 't3';",
        )
        .unwrap();
    for (id, reported, cost) in [
        (
            "claude",
            Some(0.75),
            fixture.rust("anthropic", "claude-new", &usage).list,
        ),
        ("copilot", Some(0.41), None),
        ("t3", None, None),
    ] {
        let (sql_cost, sql_reported) = fixture
            .db
            .query_row(
                "SELECT usd_est, reported_usd FROM v_session_cost WHERE session_uid = ?",
                [id],
                |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<f64>>(1)?)),
            )
            .unwrap();
        same_amount(id, cost, sql_cost);
        assert_eq!(reported, sql_reported);
    }
}

#[test]
fn published_catalog_and_overrides_power_the_query_worker() {
    use semon_asi::{
        Store, Versions,
        historical_prices::PriceOverrideRow,
        input::{
            AdmittedBatch, AdmittedSession, AnalyticsInput, BillingUsage, ContextBand, Coverage,
            InputBudget, Model, ParentMethod, Reconciliation, RecordedVersions, Repo, Role,
            Session, SessionChange, Status, Step, StepCoverage, UsageCoverage, UsageOwner,
        },
        project, publish_cycle, query,
    };

    struct Input(Option<AdmittedSession>);
    impl AnalyticsInput for Input {
        type Error = std::convert::Infallible;

        fn read_admitted(
            &mut self,
            _checkpoint: Option<&str>,
            _budget: InputBudget,
        ) -> Result<AdmittedBatch, Self::Error> {
            Ok(AdmittedBatch {
                namespace: "fixture".into(),
                checkpoint: "native:1".into(),
                complete: true,
                reconciliation: Reconciliation::Incremental,
                changes: vec![SessionChange::Admitted(Box::new(self.0.take().unwrap()))],
            })
        }
    }

    let uid = "fixture/codex/native";
    let at = 300;
    let session = AdmittedSession {
        session_uid: uid.into(),
        last_event_at_ms: Some(at),
        source_witness: Default::default(),
        derivation: Default::default(),
        versions: RecordedVersions {
            transform: semon_asi::ANALYTICS_TRANSFORM_VERSION,
            rules: 1,
            taxonomy: None,
            coverage: Coverage {
                session_count: 1,
                step_count: 4,
                exclusive_step_count: 4,
                ..Default::default()
            },
        },
        session: Session {
            machine: "fixture".into(),
            machine_display_name: None,
            harness: "codex".into(),
            native_session_id: "native".into(),
            role: Role::Solo,
            parent_session_uid: None,
            parent_method: ParentMethod::None,
            lane_root_uid: None,
            repo: Repo {
                key: "unknown".into(),
                repo_id: None,
                local_path: None,
                display_name: "unknown".into(),
            },
            branch: None,
            status: Status::Ended,
            started_at: Some(at),
            ended_at: Some(at),
            reported_usd: Some(7.0),
        },
        managed_antigravity: None,
        steps: [
            ("01", "gpt-6.1-sol"),
            ("02", "group/auto-gpt-6.1-sol"),
            ("03", "onsager/auto/gpt-6.1-sol"),
            ("04", "unknown-custody"),
        ]
        .into_iter()
        .map(|(id, model)| Step {
            step_uid: format!("{uid}/s/{id}"),
            turn_uid: format!("{uid}/t/{id}"),
            model: Model {
                key: model.into(),
                alias: pricing_model_alias(model).into(),
                name: model.into(),
                provider: Some("openai".into()),
            },
            timestamp: Some(at),
            billing: BillingUsage {
                input_tokens: 90_000,
                prompt_size_tokens: 90_000,
                ..Default::default()
            },
            usage_owner: UsageOwner::Exclusive,
            context_tokens: 90_000,
            context_band: ContextBand::Over150k,
            model_ms: None,
            tool_ms: None,
            activity: None,
            waste_kind: None,
            trigger: None,
            ok: None,
            tool_calls: Vec::new(),
        })
        .collect(),
        compactions: Vec::new(),
        step_coverage: StepCoverage::Response,
        usage_coverage: UsageCoverage::Response,
    };
    let projected = project(&session).unwrap();
    let evidence_sha256 = step_evidence_sha256(&projected.tables["fact_step"][3]).unwrap();
    let mut input = Input(Some(session));
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path()).unwrap();
    publish_cycle(
        &mut store,
        &mut input,
        "fixture",
        Versions::default(),
        InputBudget::default(),
    )
    .unwrap();

    let table = catalog();
    let rates = semon_sessions::pricing::to_asi_prices(normalize_recorded_rates(&table)).unwrap();
    store.publish_prices(&table.fingerprint, &rates).unwrap();
    store
        .publish_price_overrides(&[PriceOverrideRow {
            step_uid: format!("{uid}/s/04"),
            evidence_sha256,
            usd_est: 2.5,
            input_usd: Some(2.5),
            cache_read_usd: None,
            cache_write_usd: None,
            output_usd: None,
            override_version: "custody-v5:fixture".into(),
            override_source: "custody_v5".into(),
        }])
        .unwrap();

    let mut request = query::Request::new(
        "SELECT list_usd, exact_usd, proxy_usd, price_basis FROM v_step_cost ORDER BY step_uid",
    );
    request.timeout_ms = 10_000;
    let result = query::run(
        std::path::Path::new(env!("CARGO_BIN_EXE_semon")),
        root.path(),
        &request,
    )
    .unwrap();
    let rows = result.rows;
    let mut rust = CostBuild::with_table(Arc::new(table));
    rust.observe(
        "openai",
        Some("gpt-6.1-sol"),
        &semon_sessions::pricing::parity::BillingUsage {
            timestamp: Some(at),
            input: 90_000,
            prompt_size: 90_000,
            ..Default::default()
        },
    );
    let expected = rust.finish_step().list;
    assert!(expected.is_some());
    same_amount("exact", expected, rows[0][1].as_f64());
    for row in &rows[1..3] {
        assert!(row[1].is_null());
        same_amount("proxy", expected, row[2].as_f64());
        assert_eq!(row[0], row[2]);
    }
    assert_eq!(
        rows[3],
        [Value::Null, json!(2.5), Value::Null, json!("custody")]
    );
}
