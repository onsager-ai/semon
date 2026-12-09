//! Stack-independent admitted SQLite input contract.
//!
//! The analytics store consumes this contract without knowing how native
//! sessions are indexed.  Implementors own their opaque checkpoints and must
//! return bounded resumable chunks. Each chunk is a coherent read snapshot:
//! a change and its evidence never come from different SQLite snapshots.
//! Only a completed inventory may reconcile absent namespace identities.

use serde::{Deserialize, Serialize};

/// Version of the pure ASI projection. It is independent of the native Event
/// Index parser/cache version.
pub const ANALYTICS_TRANSFORM_VERSION: u32 = 2;

/// Shared repository key when no remote or origin-owned local identity is known.
pub const UNKNOWN_REPO_KEY: &str = "unknown";

/// Encode one session-UID component using the RFC 3986 unreserved set.
///
/// Unreserved ASCII bytes (`A-Za-z0-9-._~`) remain literal; every other UTF-8
/// byte becomes uppercase `%XX`. Components are joined with literal `/`.
pub fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Caller-selected work per chunk. Both limits must be positive.
///
/// `max_sessions` bounds inventory keys, or incremental journal entries
/// including repeated entries for the same identity. A session is never split: the first session
/// exceeding `max_steps` is returned whole and alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputBudget {
    pub max_sessions: usize,
    pub max_steps: usize,
}

impl Default for InputBudget {
    fn default() -> Self {
        Self {
            max_sessions: 64,
            max_steps: 8_192,
        }
    }
}

/// Reads one namespace of admitted activity evidence, one bounded chunk at a time.
///
/// The adapter owns strict validation of the opaque checkpoint, including its
/// incarnation, inventory snapshot and cursor. A changed incarnation restarts
/// inventory. Changes during inventory must be replayed before reporting
/// completion. Replay captures a fixed endpoint, so writes after that endpoint
/// belong to the next drain. Only the final inventory chunk supplies the
/// complete UID set.
pub trait AnalyticsInput {
    type Error;

    fn machine_display_name(&self) -> Option<&str> {
        None
    }

    fn read_admitted(
        &mut self,
        checkpoint: Option<&str>,
        budget: InputBudget,
    ) -> Result<AdmittedBatch, Self::Error>;
}

/// A coherent bounded input read for one namespace.
#[derive(Clone, Debug, PartialEq)]
pub struct AdmittedBatch {
    pub namespace: String,
    /// Adapter-owned next cursor; publish atomically with the chunk's facts.
    pub checkpoint: String,
    /// True when inventory and replay have reached this drain's fixed endpoint.
    /// A caller may yield between incomplete chunks and resume from its manifest.
    pub complete: bool,
    pub reconciliation: Reconciliation,
    /// Changes in journal sequence order. An admitted session with no steps is
    /// still `Admitted`; no session is admitted twice in a chunk.
    pub changes: Vec<SessionChange>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconciliation {
    Incremental,
    /// Only the final inventory chunk reconciles absence. This is the complete
    /// current namespace UID inventory, not just the changes in that chunk.
    ReplaceNamespace {
        session_uids: std::collections::BTreeSet<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionChange {
    /// The whole current admitted generation for one session.
    Admitted(Box<AdmittedSession>),
    /// The index observed a change but has no currently admitted generation.
    /// Consumers retain the prior published facts.
    Pending { session_uid: String },
    /// The last admitted source cohort is unavailable.  This does not touch or
    /// remove the prior facts; it only records source availability.
    SourceMissing {
        session_uid: String,
        /// True when SQLite retains a complete admitted generation at the
        /// origin. It does not assert this analytics store has ever published
        /// that session: consumers only mark existing live rows missing.
        retained_at_origin: bool,
    },
    /// The source cohort is complete again.  The accompanying admitted change,
    /// if any, owns replacement rows.
    SourceRestored { session_uid: String },
    /// An explicit index removal.  This is the only deletion instruction.
    Removed { session_uid: String },
}

/// All evidence needed to project one session without native reads, model
/// calls, classification, or price calculation.
#[derive(Clone, Debug, PartialEq)]
pub struct AdmittedSession {
    pub session_uid: String,
    /// Latest native record timestamp, including activity outside the projected steps.
    pub last_event_at_ms: Option<i64>,
    pub source_witness: SourceWitness,
    pub derivation: Derivation,
    pub versions: RecordedVersions,
    pub session: Session,
    pub managed_antigravity: Option<ManagedAntigravity>,
    pub steps: Vec<Step>,
    pub compactions: Vec<Compaction>,
    /// Availability of normalized response steps.
    pub step_coverage: StepCoverage,
    /// Grain and completeness of the usage evidence admitted for this session.
    pub usage_coverage: UsageCoverage,
}

/// Qualified, origin-local ACP/T3 and transcript metadata. Each source keeps
/// its own observation grain.
#[derive(Clone, Debug, PartialEq)]
pub struct ManagedAntigravity {
    pub trajectory_id: String,
    pub current_thread: Option<ManagedThread>,
    pub runs: Vec<ManagedRun>,
    pub transcript_steps: Vec<AntigravityTranscriptStep>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AntigravityTranscriptStep {
    pub step_index: i64,
    pub observed_at: i64,
    pub kind: AntigravityTranscriptKind,
    pub executed_model: Option<String>,
    pub input_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AntigravityTranscriptKind {
    PlannerResponse,
    Checkpoint,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ManagedThread {
    pub thread_id: String,
    pub provider_instance_id: String,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub selected_model: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ManagedRun {
    pub run_id: String,
    pub thread_id: String,
    pub provider_instance_id: String,
    pub timing: ManagedTiming,
    pub selected_model: Option<String>,
    pub turns: Vec<ManagedTurn>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManagedTiming {
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub duration_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ManagedTurn {
    pub provider_turn_id: String,
    pub timing: ManagedTiming,
    pub executed_model: Option<String>,
    pub usage: ManagedUsage,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManagedUsage {
    pub scope: Option<&'static str>,
    pub status: Option<&'static str>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub has_subagents: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepCoverage {
    Response,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageCoverage {
    Response,
    Snapshot,
    Partial,
    None,
}

/// Producer evidence recorded in the admitted SQLite snapshot. Unknown derivation
/// times remain absent; native event timestamps are not computation timestamps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Derivation {
    pub activity_generation: String,
    pub producer_version: String,
    pub parser_version: Option<u32>,
    pub index_incarnation: Option<String>,
    pub computed_at: Option<i64>,
}

/// Complete source cohort provenance.  Paths deliberately remain local only;
/// governed export receives a different, policy-qualified projection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceWitness {
    pub generation: String,
    pub sources: Vec<Source>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub native_id: String,
    pub local_path: String,
    pub consumed_offset: u64,
    pub prefix_sha256: String,
}

/// Per-session recorded versions and conservative coverage.  These are facts
/// of the admitted generation, not writer-wide refresh targets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedVersions {
    pub transform: u32,
    pub rules: u32,
    pub taxonomy: Option<u32>,
    pub coverage: Coverage,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub session_count: u64,
    pub step_count: u64,
    pub exclusive_step_count: u64,
    pub unknown_step_count: u64,
    pub unclassified_step_count: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub machine: String,
    pub machine_display_name: Option<String>,
    pub harness: String,
    pub native_session_id: String,
    pub role: Role,
    pub parent_session_uid: Option<String>,
    pub parent_method: ParentMethod,
    pub lane_root_uid: Option<String>,
    pub repo: Repo,
    pub branch: Option<String>,
    pub status: Status,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub reported_usd: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Manager,
    Worker,
    Reviewer,
    Solo,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentMethod {
    Native,
    Workspace,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Active,
    Ended,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    pub key: String,
    pub repo_id: Option<String>,
    /// The path identity the key is bound to; identical for every session with
    /// the same key; None for remote and unknown.
    pub local_path: Option<String>,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub step_uid: String,
    pub turn_uid: String,
    pub model: Model,
    pub timestamp: Option<i64>,
    pub billing: BillingUsage,
    pub usage_owner: UsageOwner,
    pub context_tokens: u64,
    pub context_band: ContextBand,
    pub model_ms: Option<u64>,
    pub tool_ms: Option<u64>,
    pub activity: Option<Activity>,
    pub waste_kind: Option<WasteKind>,
    pub trigger: Option<Trigger>,
    pub ok: Option<bool>,
    pub tool_calls: Vec<ToolCall>,
}

pub fn normalize_model_id(model: &str) -> &str {
    let model = model
        .rfind('[')
        .filter(|_| model.ends_with(']'))
        .map_or(model, |start| &model[..start]);
    let Some((base, date)) = model.rsplit_once('-') else {
        return model;
    };
    if date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit()) {
        base
    } else {
        model
    }
}

/// An execution alias excludes route qualifiers, including group auto routing.
pub fn pricing_model_alias(model: &str) -> &str {
    let native_id = model
        .strip_prefix("group/auto-")
        .unwrap_or_else(|| model.rsplit_once('/').map_or(model, |(_, id)| id));
    normalize_model_id(native_id)
}

/// Native provider used to price a harness's execution IDs.
pub fn native_provider(harness: &str) -> &str {
    match harness {
        "claude" => "anthropic",
        "codex" => "openai",
        "antigravity" => "google",
        _ => harness,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    pub key: String,
    pub alias: String,
    pub name: String,
    pub provider: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_5m_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub web_search_requests: u64,
    pub speed: Option<String>,
    pub service_tier: Option<String>,
    pub prompt_size_tokens: u64,
    pub split_unknown: bool,
    pub cache_unknown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageOwner {
    Exclusive,
    Copied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextBand {
    Under50k,
    From50kTo150k,
    Over150k,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Coordinate,
    Wait,
    Integrate,
    Verify,
    Recover,
    Implement,
    Explore,
    Setup,
    Report,
    Think,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasteKind {
    Wait,
    FailedCall,
    Retry,
    RedundantRead,
    ContextRefill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    ToolError,
    EmptyResult,
    TestOrCiFailure,
    ExternalError,
    Compaction,
    Polling,
    WorkerResult,
    InstructionChange,
    MissingInput,
    NoneVisible,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub ord: u64,
    pub tool: String,
    pub target_path: Option<String>,
    pub command_tag: Option<String>,
    pub ok: Option<bool>,
    pub exit_code: Option<i32>,
    pub tool_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compaction {
    pub compaction_uid: String,
    pub step_uid: Option<String>,
    pub timestamp: Option<i64>,
    pub trigger: Option<String>,
    pub pre_tokens: Option<u64>,
}

/// One dated rate in the warehouse price catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct Price {
    pub price_version: String,
    pub provider: String,
    pub model: String,
    pub model_alias: String,
    pub is_proxy: bool,
    pub rate_status: &'static str,
    pub fast_mode: &'static str,
    pub fast_multiplier: Option<f64>,
    pub source: String,
    pub rate_kind: RateKind,
    pub tier: Option<String>,
    pub speed: Option<String>,
    pub service_tier: Option<String>,
    pub threshold_tokens: Option<u64>,
    pub unit: PriceUnit,
    pub usd_per_unit: f64,
    pub valid_from: i64,
    pub valid_to: Option<i64>,
    pub learned_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RateKind {
    Input,
    Output,
    CacheRead,
    CacheWrite5m,
    CacheWrite1h,
    Reasoning,
    WebSearchRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceUnit {
    Mtok,
    Request,
}

#[cfg(test)]
mod tests {
    use super::encode_component;

    #[test]
    fn uid_component_encoding_preserves_historical_adapter_output() {
        for (input, expected) in [
            ("", ""),
            ("/", "%2F"),
            ("%", "%25"),
            (" ", "%20"),
            ("~", "~"),
            ("Aaz09-._~", "Aaz09-._~"),
            ("a/b", "a%2Fb"),
            ("a%2Fb", "a%252Fb"),
            ("机器😀", "%E6%9C%BA%E5%99%A8%F0%9F%98%80"),
        ] {
            assert_eq!(encode_component(input), expected, "{input:?}");
        }
    }
}
