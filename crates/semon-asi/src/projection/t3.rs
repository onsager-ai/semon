//! Typed T3 source observations and their origin-local ASI rows.

use serde::{Deserialize, Serialize};

use crate::schema::{
    DIM_T3_LINEAGE_SOURCE, DIM_T3_SOURCE, DIM_T3_THREAD, FACT_T3_DELEGATION,
    FACT_T3_DELEGATION_RUN, FACT_T3_OWNER_INTERACTION_HOUR, FACT_T3_RUN, FACT_T3_WAIT,
    T3_RUN_STATUS, T3_WAIT_KIND, T3_WAIT_STATUS, Table,
};

use super::{Cell, Row, boolean, date_key, int, row, text, time};

mod lineage;

pub use lineage::{Delegation, DelegationRun, Lineage, LineageCoverage};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub threads: Vec<Thread>,
    pub interactions: Vec<InteractionHour>,
    pub waits: Vec<Wait>,
    pub runs: Vec<Run>,
    pub runs_truncated: bool,
    pub lineage: Lineage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wb_messages: Vec<WbMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub eta_extracts: Vec<EtaExtract>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_triage: Vec<PromptTriageEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WbMessage {
    pub message_id: String,
    pub thread_id: String,
    pub observed_at: i64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wb_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub re: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_thread: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender_thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer_sent_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EtaExtract {
    pub message_id: String,
    pub thread_id: String,
    pub observed_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at_utc: Option<i64>,
    pub method: String,
    pub confidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_minutes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mismatch_minutes: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptTriageEntry {
    pub observed_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender_thread_id: Option<String>,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub const MAX_WB_MESSAGES: usize = 12_000;
pub const MAX_ETA_EXTRACTS: usize = 12_000;
pub const MAX_PROMPT_TRIAGE: usize = 5_000;

pub fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

pub fn valid_wb_kind(value: &str) -> bool {
    value.len() <= 32
        && value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
}

impl WbMessage {
    pub fn is_valid(&self) -> bool {
        self.wb_id
            .iter()
            .chain(&self.re)
            .chain(&self.from_env)
            .chain(&self.from_thread)
            .chain(&self.sender_thread_id)
            .chain(&self.goal_id)
            .chain([&self.message_id, &self.thread_id])
            .all(|value| valid_token(value))
            && valid_wb_kind(&self.kind)
            && (self.goal_id.is_none() || self.kind == "task")
    }
}

impl EtaExtract {
    pub fn is_valid(&self) -> bool {
        valid_token(&self.message_id)
            && valid_token(&self.thread_id)
            && valid_token(&self.method)
            && matches!(self.confidence.as_str(), "high" | "medium" | "low")
    }
}

impl PromptTriageEntry {
    pub fn is_valid(&self) -> bool {
        self.message_id
            .iter()
            .chain(&self.sender_thread_id)
            .chain(&self.reason)
            .all(|value| valid_token(value))
            && matches!(self.action.as_str(), "keep" | "drop-candidate")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thread {
    pub thread_id: String,
    pub project_id: String,
    pub parent_thread_id: Option<String>,
    pub root_thread_id: Option<String>,
    pub relationship_to_parent: Option<String>,
    pub repo_key: String,
    pub project_title: Option<String>,
    pub workspace_root: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Thread {
    pub fn is_subagent(&self) -> bool {
        match self.relationship_to_parent.as_deref() {
            Some(relationship) => relationship == "subagent",
            None => self.parent_thread_id.is_some(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InteractionHour {
    pub hour_start: i64,
    pub first_at: i64,
    pub latest_at: i64,
    pub typed_messages: i64,
    pub user_input_issued: i64,
    pub user_input_answered: i64,
    pub secret_prompts: i64,
    pub secret_saved: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    pub request_id: String,
    pub thread_id: String,
    pub run_id: Option<String>,
    pub kind: String,
    pub status: String,
    pub has_answers: bool,
    pub issued_at: i64,
    pub resolved_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub run_id: String,
    pub thread_id: String,
    pub ordinal: i64,
    pub provider: String,
    pub provider_instance_id: Option<String>,
    pub native_session_id: Option<String>,
    pub status: String,
    pub selected_model: Option<String>,
    pub executed_model: Option<String>,
    pub requested_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

pub(crate) fn project(
    machine: &str,
    snapshot: Snapshot,
    materialized_at: i64,
) -> [(&'static Table, Vec<Row>); 8] {
    let first_at = snapshot
        .interactions
        .iter()
        .map(|hour| hour.first_at)
        .chain(snapshot.waits.iter().map(|wait| wait.issued_at))
        .chain(snapshot.runs.iter().map(|run| run.requested_at))
        .min();
    let source = row([
        ("machine_key", text(machine)),
        ("coverage_start_at", time(first_at)),
        (
            "latest_interaction_at",
            time(
                snapshot
                    .interactions
                    .iter()
                    .map(|hour| hour.latest_at)
                    .max(),
            ),
        ),
        (
            "latest_run_at",
            time(snapshot.runs.iter().map(|run| run.requested_at).max()),
        ),
        ("materialized_at", time(Some(materialized_at))),
    ]);
    let threads = snapshot.threads.into_iter().map(|thread| {
        let role = if thread.is_subagent() {
            "subagent"
        } else {
            "top_level"
        };
        row([
            ("machine_key", text(machine)),
            ("thread_id", Cell::Text(Some(thread.thread_id))),
            ("project_id", Cell::Text(Some(thread.project_id))),
            ("parent_thread_id", Cell::Text(thread.parent_thread_id)),
            ("root_thread_id", Cell::Text(thread.root_thread_id)),
            (
                "relationship_to_parent",
                Cell::Text(thread.relationship_to_parent),
            ),
            ("thread_role", text(role)),
            ("repo_key", Cell::Text(Some(thread.repo_key))),
            ("project_title", Cell::Text(thread.project_title)),
            ("workspace_root", Cell::Text(thread.workspace_root)),
            ("created_at", time(Some(thread.created_at))),
            ("updated_at", time(Some(thread.updated_at))),
        ])
    });
    let interactions = snapshot.interactions.into_iter().map(|hour| {
        row([
            ("machine_key", text(machine)),
            ("hour_start", time(Some(hour.hour_start))),
            ("date_key", int(Some(date_key(hour.hour_start)))),
            ("typed_messages", int(Some(hour.typed_messages))),
            ("user_input_issued", int(Some(hour.user_input_issued))),
            ("user_input_answered", int(Some(hour.user_input_answered))),
            ("secret_prompts", int(Some(hour.secret_prompts))),
            ("secret_saved", int(Some(hour.secret_saved))),
        ])
    });
    let waits = snapshot.waits.into_iter().map(|wait| {
        row([
            ("machine_key", text(machine)),
            ("request_id", Cell::Text(Some(wait.request_id))),
            ("thread_id", Cell::Text(Some(wait.thread_id))),
            ("run_id", Cell::Text(wait.run_id)),
            ("kind", category(&wait.kind, T3_WAIT_KIND)),
            ("status", category(&wait.status, T3_WAIT_STATUS)),
            ("has_answers", boolean(Some(wait.has_answers))),
            ("issued_at", time(Some(wait.issued_at))),
            ("resolved_at", time(wait.resolved_at)),
            (
                "duration_ms",
                int(duration(Some(wait.issued_at), wait.resolved_at)),
            ),
        ])
    });
    let runs = snapshot.runs.into_iter().map(|run| {
        row([
            ("machine_key", text(machine)),
            ("run_id", Cell::Text(Some(run.run_id))),
            ("thread_id", Cell::Text(Some(run.thread_id))),
            ("ordinal", int(Some(run.ordinal))),
            ("provider", Cell::Text(Some(run.provider))),
            ("provider_instance_id", Cell::Text(run.provider_instance_id)),
            ("native_session_id", Cell::Text(run.native_session_id)),
            ("status", category(&run.status, T3_RUN_STATUS)),
            ("selected_model", Cell::Text(run.selected_model)),
            ("executed_model", Cell::Text(run.executed_model)),
            ("requested_at", time(Some(run.requested_at))),
            ("started_at", time(run.started_at)),
            ("completed_at", time(run.completed_at)),
            (
                "duration_ms",
                int(duration(run.started_at, run.completed_at)),
            ),
            ("failed", boolean(Some(run.status == "failed"))),
        ])
    });
    let lineage_source = row([
        ("machine_key", text(machine)),
        ("lineage_coverage", text(snapshot.lineage.coverage.as_str())),
        ("runs_truncated", boolean(Some(snapshot.runs_truncated))),
    ]);
    let (dispatches, child_runs) = lineage::project(machine, snapshot.lineage);
    [
        (&DIM_T3_SOURCE, vec![source]),
        (&DIM_T3_THREAD, threads.collect()),
        (&FACT_T3_OWNER_INTERACTION_HOUR, interactions.collect()),
        (&FACT_T3_WAIT, waits.collect()),
        (&FACT_T3_RUN, runs.collect()),
        (&DIM_T3_LINEAGE_SOURCE, vec![lineage_source]),
        (&FACT_T3_DELEGATION, dispatches),
        (&FACT_T3_DELEGATION_RUN, child_runs),
    ]
}

fn category(value: &str, values: &[&str]) -> Cell {
    text(if values.contains(&value) {
        value
    } else {
        "unknown"
    })
}

fn duration(start: Option<i64>, end: Option<i64>) -> Option<i64> {
    end?.checked_sub(start?).filter(|elapsed| *elapsed >= 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_role_uses_explicit_subagent_relationship_even_without_a_parent() {
        let snapshot = Snapshot {
            threads: vec![Thread {
                thread_id: "child".into(),
                project_id: "project".into(),
                parent_thread_id: None,
                root_thread_id: None,
                relationship_to_parent: Some("subagent".into()),
                repo_key: "github.com/example/repo".into(),
                project_title: None,
                workspace_root: None,
                created_at: 1000,
                updated_at: 2000,
            }],
            ..Snapshot::default()
        };
        let tables = project("fixture", snapshot, 3000);
        let (_, threads) = tables
            .iter()
            .find(|(table, _)| table.name == "dim_t3_thread")
            .unwrap();
        let thread = &threads[0];
        assert_eq!(thread.get("thread_role"), Some(&text("subagent")));
        assert_eq!(
            thread.get("repo_key"),
            Some(&text("github.com/example/repo"))
        );
        assert_eq!(thread.get("root_thread_id"), Some(&Cell::Text(None)));
    }
}
