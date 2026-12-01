use std::{fs, path::PathBuf, time::SystemTime};

use semon_asi::{AnalyticsInput, InputBudget, input::SessionChange};
use serde_json::{Value, json};

use super::*;
use crate::{Options, WarehouseAnalyticsInput, admit_warehouse, analytics_index_path};

const CLAUDE: &str = "claude-native";
const CODEX: &str = "codex-native";
const NAMESPACE: &str = "fixture";
const MODEL: &str = "onsager/codex/gpt-6.2-sol";
const TS: &str = "2026-11-24T00:01:00Z";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("semon-fixed-route-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn write(&self, path: &str, records: &[Value]) -> PathBuf {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data: String = records.iter().map(|record| format!("{record}\n")).collect();
        fs::write(&path, data).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn match_committed_responses_from_both_harnesses_without_opening_logs() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let claude_record = json!({
        "type":"assistant","timestamp":TS,"uuid":"assistant","sessionId":CLAUDE,
        "message":{"role":"assistant","id":"msg-response","model":MODEL,
            "content":[{"type":"text","text":"fixture"}],
            "usage":{"input_tokens":7,"output_tokens":2,"cache_read_input_tokens":1}}
    });
    let claude = fixture.write(
        "claude/projects/fixture/claude-native.jsonl",
        &[
            json!({"type":"user","uuid":"prompt","sessionId":CLAUDE,
            "timestamp":"2026-11-24T00:00:00Z","message":{"role":"user","content":"fixture"}}),
            claude_record,
        ],
    );
    let codex = fixture.write("codex/sessions/rollout-codex-native.jsonl", &[
        json!({"type":"session_meta","timestamp":"2026-11-24T00:00:00Z","payload":{
            "id":CODEX,"cwd":"/work/synthetic","originator":"codex_exec","thread_source":"user"
        }}),
        json!({"type":"turn_context","timestamp":"2026-11-24T00:00:05Z","payload":{"model":MODEL}}),
        json!({"type":"token_usage_record","timestamp":TS,"payload":{
            "thread_id":CODEX,"session_id":"codex-session","turn_id":"turn","response_id":"resp",
            "usage":{"input_tokens":8,"output_tokens":2,"total_tokens":10,"cached_input_tokens":1,
                "cache_write_input_tokens":0,"reasoning_output_tokens":1}
        }}),
    ]);
    let options = Options {
        claude_home: root.join("claude"),
        claude_json: root.join("claude.json"),
        codex_home: root.join("codex"),
        copilot_home: root.join("copilot"),
        cache: root.join("state/index.json"),
        proc_root: root.join("proc"),
        annotations: root.join("annotations"),
        all: true,
        ..Options::default()
    };
    admit_warehouse(&options, || false).unwrap();
    let mut warehouse = WarehouseAnalyticsInput::open(&options, NAMESPACE).unwrap();
    let batch = warehouse
        .read_admitted(None, InputBudget::default())
        .unwrap();
    assert!(batch.complete);
    let incarnation = completed_warehouse_incarnation(&batch.checkpoint, NAMESPACE).unwrap();
    let mut candidates = Vec::new();
    for change in batch.changes {
        let SessionChange::Admitted(session) = change else {
            continue;
        };
        let step = &session.steps[0];
        let identity = match session.session.harness.as_str() {
            "claude" => vec!["msg-response"],
            "codex" => vec![CODEX, "codex-session", "turn", "resp"],
            other => panic!("unexpected harness {other}"),
        };
        candidates.push(Candidate {
            session_uid: session.session_uid.clone(),
            step_uid: step.step_uid.clone(),
            identity: identity.into_iter().map(str::to_owned).collect(),
            model_key: step.model.key.clone(),
            execution_ms: step.timestamp.unwrap(),
            input_tokens: step.billing.input_tokens,
            output_tokens: step.billing.output_tokens,
            cache_read_tokens: step.billing.cache_read_tokens,
            cache_write_5m_tokens: step.billing.cache_write_5m_tokens,
            cache_write_1h_tokens: step.billing.cache_write_1h_tokens,
            web_search_requests: step.billing.web_search_requests,
            prompt_size_tokens: step.billing.prompt_size_tokens,
            speed: step.billing.speed.clone(),
            service_tier: step.billing.service_tier.clone(),
        });
    }
    assert_eq!(candidates.len(), 2);
    drop(warehouse);

    fs::remove_file(claude).unwrap();
    fs::remove_file(codex).unwrap();
    let eligible: Vec<_> = candidates
        .iter()
        .enumerate()
        .map(|(ordinal, candidate)| (ordinal, candidate, candidate.model(NAMESPACE, 0).unwrap()))
        .collect();
    let matches = qualify_native(
        &analytics_index_path(&options.cache),
        &incarnation,
        0,
        &eligible,
    )
    .unwrap();
    assert_eq!(matches.len(), 2);
    assert!(
        matches
            .values()
            .any(|pair| pair.0 == CLAUDE && pair.1 == "msg-response")
    );
    assert!(
        matches
            .values()
            .any(|pair| pair.0 == "codex-session" && pair.1 == "resp")
    );

    candidates[0].input_tokens += 1;
    let eligible: Vec<_> = candidates
        .iter()
        .enumerate()
        .map(|(ordinal, candidate)| (ordinal, candidate, MODEL))
        .collect();
    let matches = qualify_native(
        &analytics_index_path(&options.cache),
        &incarnation,
        0,
        &eligible,
    )
    .unwrap();
    assert!(!matches.contains_key(&0));
    assert!(matches.contains_key(&1));
}
