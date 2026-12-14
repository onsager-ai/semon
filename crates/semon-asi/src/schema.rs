//! Analytics tables: facts and dimensions, with a class, unit and doc for every column.
//!
//! The declarations are the single source for the Arrow schemas written to Parquet,
//! the Hub export (which keys on the class) and the generated schema reference.
//! Timestamps are UTC milliseconds and enums are closed sets. Analytics holds no
//! `body` column; the class exists so that no table can gain one unnoticed.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

/// Bumped on any change to a table, column, type, class or enum set. A store whose
/// manifest carries another version is refused (asi-store.md, Version bumps).
pub const ASI_SCHEMA_VERSION: u32 = 11;

/// Name of the generation column the writer appends to every file.
pub const GEN_COLUMN: &str = "_gen";

/// Name of the column that scopes a row to a session, and is looked up in the live map.
pub const SESSION_COLUMN: &str = "session_uid";

pub const DT_COLUMN: &str = "dt";
pub const UNKNOWN_DT: &str = "unknown";
pub const SESSION_GEN_COLUMN: &str = "session_gen";
pub const EVENT_DIGEST_COLUMN: &str = "event_sha256";

pub fn dt_from_ms(ms: Option<i64>) -> String {
    let Some(date) = ms.and_then(chrono::DateTime::from_timestamp_millis) else {
        return UNKNOWN_DT.to_owned();
    };
    let date = date.format("%Y-%m-%d").to_string();
    if date.len() == 10 && date.as_bytes()[0].is_ascii_digit() {
        date
    } else {
        UNKNOWN_DT.to_owned()
    }
}

pub fn is_valid_dt(dt: &str) -> bool {
    dt == UNKNOWN_DT
        || (dt.len() == 10
            && chrono::NaiveDate::parse_from_str(dt, "%Y-%m-%d")
                .is_ok_and(|date| date.format("%Y-%m-%d").to_string() == dt))
}

/// What a column is for. Every column declares one; `Column::new` takes it as an
/// argument, so a missing class does not compile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Class {
    /// Identity: UIDs and natural dimension keys.
    Key,
    /// A closed set of values, listed in `Column::values`.
    Enum,
    /// A measure or count.
    Number,
    /// A UTC timestamp.
    Time,
    /// A display name or free-form short label.
    Name,
    /// A file-system path (tokenised on Hub export).
    Path,
    /// Free text. Never present in analytics.
    Body,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Type {
    Text,
    Integer,
    Float,
    Boolean,
    /// UTC milliseconds.
    Timestamp,
    IntegerList,
}

impl Type {
    pub fn arrow(self) -> DataType {
        match self {
            Self::Text => DataType::Utf8,
            Self::Integer => DataType::Int64,
            Self::Float => DataType::Float64,
            Self::Boolean => DataType::Boolean,
            Self::Timestamp => DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            Self::IntegerList => {
                DataType::List(Arc::new(Field::new("item", DataType::Int64, true)))
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Column {
    pub name: &'static str,
    pub data_type: Type,
    pub nullable: bool,
    pub class: Class,
    /// The closed value set of an `Enum` column; empty otherwise.
    pub values: &'static [&'static str],
    /// The unit of a measure (`ms`, `tokens`, `usd`); empty when it has none.
    pub unit: &'static str,
    pub doc: &'static str,
}

impl Column {
    pub const fn new(
        name: &'static str,
        data_type: Type,
        nullable: bool,
        class: Class,
        doc: &'static str,
    ) -> Self {
        Self {
            name,
            data_type,
            nullable,
            class,
            values: &[],
            unit: "",
            doc,
        }
    }
}

/// How a table relates to the live map.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Rows belong to a session and are live only when `(session_uid, _gen)` is in
    /// the live map. A session is recomputed whole, so its older rows go dead.
    Session,
    /// Append-only rows, never dead (`fact_label`).
    Append,
    /// Rewritten whole by every publish that touches it.
    Dimension,
    /// A complete machine snapshot published as independent file slices.
    OriginSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionKind {
    None,
    EventTime(&'static str),
    SessionGrain(&'static str),
    /// Live-resolved, date-partitioned output referenced by the root manifest.
    DerivedDt,
}

#[derive(Debug)]
pub struct Table {
    pub name: &'static str,
    pub grain: &'static str,
    pub kind: Kind,
    /// The `Time` column that orders level-1 files after the namespace.
    pub sort_time: Option<&'static str>,
    pub partition: PartitionKind,
    pub columns: &'static [Column],
}

impl Table {
    /// UTC date column for dated origin snapshot slices. Source coverage is
    /// sliced by machine only. These keys do not add Hive columns to SQL.
    pub(crate) fn snapshot_date_column(&self) -> Option<&'static str> {
        match self.name {
            "dim_t3_thread" => Some("created_at"),
            "fact_t3_owner_interaction_hour" => Some("hour_start"),
            "fact_t3_wait" => Some("issued_at"),
            "fact_t3_run" | "fact_t3_delegation_run" => Some("requested_at"),
            "fact_t3_delegation" => Some("updated_at"),
            _ => None,
        }
    }

    pub fn is_partitioned(&self) -> bool {
        self.partition != PartitionKind::None
    }

    pub fn uses_live_map(&self) -> bool {
        matches!(
            self.partition,
            PartitionKind::EventTime(_) | PartitionKind::SessionGrain(_)
        )
    }

    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == name)
    }

    /// The declared columns, which is what callers hand to the writer.
    pub fn arrow_schema(&self) -> Schema {
        Schema::new(self.fields())
    }

    /// The declared columns plus the writer's `_gen`, which is what files hold.
    pub fn file_schema(&self) -> Schema {
        let mut fields = self.fields();
        fields.push(Field::new(GEN_COLUMN, DataType::Int64, false));
        Schema::new(fields)
    }

    fn fields(&self) -> Vec<Field> {
        self.columns
            .iter()
            .map(|column| Field::new(column.name, column.data_type.arrow(), column.nullable))
            .collect()
    }
}

/// Schema of `analytics/live/dt={dt}/g{generation}.parquet`.
pub fn live_map_schema() -> Schema {
    Schema::new(vec![
        Field::new(SESSION_COLUMN, DataType::Utf8, false),
        Field::new(GEN_COLUMN, DataType::Int64, true),
        Field::new(SESSION_GEN_COLUMN, DataType::Int64, true),
        Field::new(EVENT_DIGEST_COLUMN, DataType::Utf8, true),
    ])
}

const fn col(
    name: &'static str,
    ty: Type,
    nullable: bool,
    class: Class,
    doc: &'static str,
) -> Column {
    Column::new(name, ty, nullable, class, doc)
}

const fn key(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Text, false, Class::Key, doc)
}

const fn key_opt(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Text, true, Class::Key, doc)
}

const fn int_key(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Integer, false, Class::Key, doc)
}

const fn int_key_opt(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Integer, true, Class::Key, doc)
}

const fn en(name: &'static str, values: &'static [&'static str], doc: &'static str) -> Column {
    let mut column = col(name, Type::Text, false, Class::Enum, doc);
    column.values = values;
    column
}

const fn en_opt(name: &'static str, values: &'static [&'static str], doc: &'static str) -> Column {
    let mut column = en(name, values, doc);
    column.nullable = true;
    column
}

const fn num(name: &'static str, unit: &'static str, doc: &'static str) -> Column {
    let mut column = col(name, Type::Integer, false, Class::Number, doc);
    column.unit = unit;
    column
}

const fn num_opt(name: &'static str, unit: &'static str, doc: &'static str) -> Column {
    let mut column = num(name, unit, doc);
    column.nullable = true;
    column
}

const fn real_opt(name: &'static str, unit: &'static str, doc: &'static str) -> Column {
    let mut column = col(name, Type::Float, true, Class::Number, doc);
    column.unit = unit;
    column
}

const fn real(name: &'static str, unit: &'static str, doc: &'static str) -> Column {
    let mut column = real_opt(name, unit, doc);
    column.nullable = false;
    column
}

const fn flag(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Boolean, false, Class::Enum, doc)
}

const fn flag_opt(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Boolean, true, Class::Enum, doc)
}

const fn ts(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Timestamp, false, Class::Time, doc)
}

const fn ts_opt(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Timestamp, true, Class::Time, doc)
}

const fn label(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Text, false, Class::Name, doc)
}

const fn label_opt(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Text, true, Class::Name, doc)
}

const fn path_opt(name: &'static str, doc: &'static str) -> Column {
    col(name, Type::Text, true, Class::Path, doc)
}

pub(crate) const USAGE_OWNER: &[&str] = &["exclusive", "copied"];
pub(crate) const STEP_COVERAGE: &[&str] = &["response", "none"];
pub(crate) const USAGE_COVERAGE: &[&str] = &["response", "snapshot", "partial", "none"];
pub(crate) const CONTEXT_BAND: &[&str] = &["under_50k", "50k_to_150k", "over_150k"];
pub(crate) const RATE_STATUS: &[&str] = &["available", "missing"];
pub(crate) const FAST_MODE: &[&str] = &["standard", "fast_rates", "fast_multiplier"];
pub(crate) const PRICE_SOURCE: &[&str] =
    &["models_dev", "models_dev_v2", "bundled_google", "proxy"];
pub(crate) const ACTIVITY: &[&str] = &[
    "coordinate",
    "wait",
    "integrate",
    "verify",
    "recover",
    "implement",
    "explore",
    "setup",
    "report",
    "think",
    "unknown",
];
pub(crate) const WASTE_KIND: &[&str] = &[
    "wait",
    "failed_call",
    "retry",
    "redundant_read",
    "context_refill",
];
pub(crate) const COMPACTION_TRIGGER: &[&str] = &["auto", "manual"];
pub(crate) const TRIGGER: &[&str] = &[
    "tool_error",
    "empty_result",
    "test_or_ci_failure",
    "external_error",
    "compaction",
    "polling",
    "worker_result",
    "instruction_change",
    "missing_input",
    "none_visible",
];
pub(crate) const INITIATOR: &[&str] = &["user", "manager", "peer", "self", "unknown"];
pub(crate) const TARGET_TYPE: &[&str] =
    &["session", "turn", "step", "compaction", "lane", "work_item"];
pub(crate) const ROLE: &[&str] = &["manager", "worker", "reviewer", "solo", "unknown"];
pub(crate) const PARENT_METHOD: &[&str] = &["native", "workspace", "none"];
pub(crate) const STATUS: &[&str] = &["active", "ended", "unknown"];
pub(crate) const T3_THREAD_ROLE: &[&str] = &["top_level", "subagent"];
pub(crate) const T3_WAIT_KIND: &[&str] = &["user_input", "approval", "unknown"];
pub(crate) const T3_WAIT_STATUS: &[&str] =
    &["pending", "resolved", "expired", "cancelled", "unknown"];
pub(crate) const T3_RUN_STATUS: &[&str] = &[
    "preparing",
    "queued",
    "starting",
    "running",
    "waiting",
    "completed",
    "interrupted",
    "failed",
    "cancelled",
    "rolled_back",
    "unknown",
];
pub(crate) const SOURCE_STATUS: &[&str] = &["complete", "missing"];
pub(crate) const COMPUTATION_STATUS: &[&str] = &["current", "pending", "failed", "frozen"];
pub(crate) const RATE_KIND: &[&str] = &[
    "input",
    "output",
    "cache_read",
    "cache_write_5m",
    "cache_write_1h",
    "reasoning",
    "web_search_request",
];
pub(crate) const PRICE_UNIT: &[&str] = &["mtok", "request"];

pub static FACT_STEP: Table = Table {
    name: "fact_step",
    grain: "One model invocation.",
    kind: Kind::Session,
    sort_time: Some("ts"),
    partition: PartitionKind::EventTime("ts"),
    columns: &[
        key("step_uid", "Step UID."),
        key("turn_uid", "Turn UID."),
        key("session_uid", "Session UID."),
        key("model_key", "Key into dim_model."),
        key(
            "repo_key",
            "Key into dim_repo; never a path or a hash of one.",
        ),
        int_key_opt("date_key", "UTC start date as yyyymmdd; key into dim_date."),
        ts_opt(
            "ts",
            "Start of the model call, when the harness recorded one.",
        ),
        num("input_tokens", "tokens", "Uncached input tokens."),
        num("output_tokens", "tokens", "Output tokens."),
        num(
            "cache_read_tokens",
            "tokens",
            "Input tokens read from the cache.",
        ),
        num(
            "cache_write_5m_tokens",
            "tokens",
            "Input tokens written to the 5-minute cache.",
        ),
        num(
            "cache_write_1h_tokens",
            "tokens",
            "Input tokens written to the 1-hour cache.",
        ),
        num_opt(
            "reasoning_tokens",
            "tokens",
            "Reasoning tokens, when the harness reported them separately.",
        ),
        num(
            "web_search_requests",
            "requests",
            "Billed web-search requests.",
        ),
        label_opt(
            "speed",
            "Speed mode the harness reported; it can change the rate.",
        ),
        label_opt(
            "service_tier",
            "Service tier the harness reported; it can change the rate.",
        ),
        num(
            "prompt_size_tokens",
            "tokens",
            "Prompt size that selects a context tier.",
        ),
        flag(
            "split_unknown",
            "True when the cache-write TTL split was not reported.",
        ),
        flag(
            "cache_unknown",
            "True when the split between cached and uncached input was not reported.",
        ),
        en(
            "usage_owner",
            USAGE_OWNER,
            "Spend sums only `exclusive` usage; `copied` repeats it.",
        ),
        num(
            "context_tokens",
            "tokens",
            "Uncached plus cached input of the call.",
        ),
        en("context_band", CONTEXT_BAND, "Band of context_tokens."),
        num_opt(
            "model_ms",
            "ms",
            "Model time; null when the harness does not report it.",
        ),
        num_opt(
            "tool_ms",
            "ms",
            "Time in the tool calls this step requested.",
        ),
        label("provider", "Native billing provider."),
        label(
            "model_alias",
            "Normalized execution model used for pricing.",
        ),
        key(
            "evidence_sha256",
            "Digest of the billing evidence used to verify a custody override.",
        ),
        en(
            "activity",
            ACTIVITY,
            "Deterministic activity label, or unknown when rule evidence is absent.",
        ),
        en_opt(
            "waste_kind",
            WASTE_KIND,
            "Waste label, when the step is waste.",
        ),
        en_opt(
            "trigger",
            TRIGGER,
            "What triggered a failure or waste step.",
        ),
        flag_opt(
            "ok",
            "False when the step's main action failed; null when unknown.",
        ),
    ],
};

pub static FACT_TOOL_CALL: Table = Table {
    name: "fact_tool_call",
    grain: "One tool call.",
    kind: Kind::Session,
    sort_time: Some("ts"),
    partition: PartitionKind::EventTime("ts"),
    columns: &[
        key("session_uid", "Session UID."),
        key("step_uid", "Step UID of the requesting step."),
        num("ord", "", "Position of the call within its step."),
        ts_opt("ts", "Start of the call, when the harness recorded one."),
        key("tool_key", "Key into dim_tool."),
        path_opt("target_path", "Path the call targets, when it has one."),
        label_opt("command_tag", "Normalised command family of a shell call."),
        flag_opt("ok", "False when the call failed; null when unrecorded."),
        num_opt("exit_code", "", "Process exit code, when the call has one."),
        num_opt("tool_ms", "ms", "Duration of the call."),
    ],
};

pub static FACT_TURN: Table = Table {
    name: "fact_turn",
    grain: "One turn.",
    kind: Kind::Session,
    sort_time: Some("started_at"),
    partition: PartitionKind::EventTime("started_at"),
    columns: &[
        key("turn_uid", "Turn UID."),
        key("session_uid", "Session UID."),
        en("initiator", INITIATOR, "Who started the turn."),
        ts_opt("started_at", "Start of the turn, when known."),
        ts_opt("ended_at", "End of the turn; null while it runs."),
        num_opt(
            "step_count",
            "steps",
            "Steps in the turn when the source relates them.",
        ),
        key_opt("provider_turn_id", "Origin-local T3 provider-turn ID."),
        key_opt("run_id", "Origin-local T3 run ID."),
        key_opt("thread_id", "Origin-local T3 app thread ID."),
        key_opt(
            "provider_instance_id",
            "T3 provider instance of the historical run.",
        ),
        num_opt(
            "duration_ms",
            "ms",
            "Elapsed Antigravity provider-turn time for a valid UTC pair.",
        ),
        label_opt(
            "selected_model",
            "Model selected on the exact linked T3 run.",
        ),
        label_opt(
            "executed_model",
            "Main-agent execution model reported by a qualified Antigravity writer.",
        ),
        en_opt(
            "usage_scope",
            &["main_agent"],
            "Scope of qualified Antigravity turn usage.",
        ),
        en_opt(
            "usage_status",
            &["complete", "partial", "unavailable", "unknown"],
            "Availability of turn usage.",
        ),
        num_opt(
            "input_tokens",
            "tokens",
            "Reported main-agent input including cache reads and writes.",
        ),
        num_opt(
            "output_tokens",
            "tokens",
            "Reported main-agent output including reasoning.",
        ),
        num_opt(
            "cached_input_tokens",
            "tokens",
            "Cache read subset of input.",
        ),
        num_opt(
            "cache_creation_tokens",
            "tokens",
            "Cache creation subset of input.",
        ),
        num_opt("reasoning_tokens", "tokens", "Reasoning subset of output."),
        flag_opt(
            "has_subagents",
            "Reported child presence; supplies no child usage.",
        ),
        label_opt("provider", "Native billing provider."),
        label_opt("model_alias", "Execution model used for pricing."),
        label_opt("speed", "Reported pricing speed mode."),
        label_opt("service_tier", "Reported pricing service tier."),
        num_opt(
            "prompt_size_tokens",
            "tokens",
            "Prompt size used to select the context tier.",
        ),
    ],
};

pub static FACT_ANTIGRAVITY_RUN: Table = Table {
    name: "fact_antigravity_run",
    grain: "One attributed completed T3 run.",
    kind: Kind::Session,
    sort_time: Some("started_at"),
    partition: PartitionKind::EventTime("started_at"),
    columns: &[
        key("session_uid", "Historical native session UID."),
        key("run_id", "Origin-local T3 run ID."),
        key("thread_id", "Origin-local T3 app thread ID."),
        key(
            "provider_instance_id",
            "T3 provider instance of the historical run.",
        ),
        ts_opt("started_at", "Run start from T3."),
        ts_opt("ended_at", "Run completion from T3."),
        num_opt(
            "duration_ms",
            "ms",
            "Elapsed run time for a valid UTC pair.",
        ),
        label_opt("selected_model", "Model selected on this T3 run."),
        key_opt("turn_uid", "Unique attributed completed provider turn."),
        label_opt(
            "executed_model",
            "Observed execution model of the unique attributed turn.",
        ),
    ],
};

pub static FACT_ANTIGRAVITY_TRANSCRIPT_STEP: Table = Table {
    name: "fact_antigravity_transcript_step",
    grain: "One completed native Antigravity planner response or checkpoint.",
    kind: Kind::Session,
    sort_time: Some("observed_at"),
    partition: PartitionKind::EventTime("observed_at"),
    columns: &[
        key("session_uid", "Qualified native session UID."),
        int_key("step_index", "Native step index within the session."),
        ts("observed_at", "Native transcript creation time."),
        en(
            "step_kind",
            &["planner_response", "checkpoint"],
            "Planner usage and checkpoint observations have separate scopes.",
        ),
        label_opt("executed_model", "Model observed on this planner response."),
        num_opt("input_tokens", "tokens", "Input excluding cache reads."),
        num_opt("cache_read_tokens", "tokens", "Reported cache reads."),
        num_opt(
            "output_tokens",
            "tokens",
            "Reported output. Inclusion of reasoning is unknown.",
        ),
        num_opt("cache_write_tokens", "tokens", "Cache writes when known."),
        num_opt(
            "reasoning_tokens",
            "tokens",
            "Reasoning when separately reported.",
        ),
        label("provider", "Native billing provider."),
        label_opt("model_alias", "Execution model used for pricing."),
        label_opt("speed", "Reported pricing speed mode."),
        label_opt("service_tier", "Reported pricing service tier."),
        num_opt(
            "prompt_size_tokens",
            "tokens",
            "Prompt size used to select the context tier.",
        ),
    ],
};

pub(crate) const LEGACY_STEP_COST: &[Column] = &[
    real_opt("usd_est", "usd", "Recorded estimate."),
    real_opt("input_usd", "usd", "Recorded uncached-input cost."),
    real_opt("cache_read_usd", "usd", "Recorded cache-read cost."),
    real_opt("cache_write_usd", "usd", "Recorded cache-write cost."),
    real_opt("output_usd", "usd", "Recorded output cost."),
    en(
        "price_status",
        &["priced", "unpriced"],
        "Recorded pricing status.",
    ),
    key("price_version", "Recorded price version."),
];

pub(crate) static V9_FACT_SESSION: Table = Table {
    name: "fact_session",
    grain: "One session (aggregate grain).",
    kind: Kind::Session,
    sort_time: Some("started_at"),
    partition: PartitionKind::SessionGrain("started_at"),
    columns: &[
        key("session_uid", "Session UID."),
        int_key_opt("date_key", "UTC start date as yyyymmdd; key into dim_date."),
        ts_opt("started_at", "Start of the session, when known."),
        ts_opt("ended_at", "End of the session; null while it runs."),
        num_opt(
            "input_tokens",
            "tokens",
            "Uncached input tokens over exclusive usage.",
        ),
        num_opt(
            "output_tokens",
            "tokens",
            "Output tokens over exclusive usage.",
        ),
        num_opt(
            "cache_read_tokens",
            "tokens",
            "Cache-read tokens over exclusive usage.",
        ),
        num_opt(
            "cache_write_5m_tokens",
            "tokens",
            "5-minute cache-write tokens, exclusive usage.",
        ),
        num_opt(
            "cache_write_1h_tokens",
            "tokens",
            "1-hour cache-write tokens, exclusive usage.",
        ),
        num_opt(
            "reasoning_tokens",
            "tokens",
            "Reasoning tokens over exclusive usage, when complete.",
        ),
        num_opt(
            "web_search_requests",
            "requests",
            "Web-search requests over exclusive usage.",
        ),
        real_opt("usd_est", "usd", "Estimate over priced exclusive steps."),
        real_opt(
            "reported_usd",
            "usd",
            "Spend the harness reported itself, when it does.",
        ),
        num_opt(
            "wall_ms",
            "ms",
            "Wall-clock time when both bounds are known.",
        ),
        num_opt(
            "model_ms",
            "ms",
            "Summed model time when response steps are available and every step reports it.",
        ),
        num("step_count", "steps", "Steps in the session."),
        num("failure_count", "steps", "Steps with ok = false."),
        en(
            "step_coverage",
            STEP_COVERAGE,
            "Whether response steps are available.",
        ),
        en(
            "usage_coverage",
            USAGE_COVERAGE,
            "Grain and completeness of observed usage.",
        ),
        en(
            "source_status",
            SOURCE_STATUS,
            "Source cohort status at publication.",
        ),
        en(
            "computation_status",
            COMPUTATION_STATUS,
            "Recorded computation status at publication.",
        ),
        num(
            "exclusive_step_count",
            "steps",
            "Exclusive steps represented by this row.",
        ),
        num(
            "unknown_step_count",
            "steps",
            "Steps with unknown recorded values.",
        ),
        num(
            "unclassified_step_count",
            "steps",
            "Steps with no deterministic activity label.",
        ),
        num_opt(
            "taxonomy_version",
            "",
            "Taxonomy version when categorical labels were admitted.",
        ),
        num(
            "transform_version",
            "",
            "Transform version that produced the row.",
        ),
        num("rules_version", "", "Rules version that produced the row."),
        key("price_version", "Price version that produced the row."),
    ],
};

pub static FACT_COMPACTION: Table = Table {
    name: "fact_compaction",
    grain: "One compaction.",
    kind: Kind::Session,
    sort_time: Some("ts"),
    partition: PartitionKind::EventTime("ts"),
    columns: &[
        key("compaction_uid", "Compaction UID."),
        key("session_uid", "Session UID."),
        key_opt("step_uid", "Step the compaction followed, when known."),
        ts_opt(
            "ts",
            "Time of the compaction, when the harness recorded it.",
        ),
        en_opt(
            "trigger",
            COMPACTION_TRIGGER,
            "Recorded compaction trigger.",
        ),
        num_opt(
            "pre_tokens",
            "tokens",
            "Recorded context size before compaction.",
        ),
    ],
};

pub static FACT_LABEL: Table = Table {
    name: "fact_label",
    grain: "One label assertion.",
    kind: Kind::Append,
    sort_time: Some("created_at"),
    partition: PartitionKind::None,
    columns: &[
        key("label_id", "Durable label ID."),
        en("target_type", TARGET_TYPE, "Kind of the labelled target."),
        key("target_uid", "UID of the labelled target."),
        label("field", "Labelled field."),
        label("value", "Asserted value from the field's closed taxonomy."),
        label("labeller", "`rule:x`, `model:y` or `human:z`."),
        num("taxonomy_version", "", "Taxonomy version of the field."),
        real_opt("confidence", "", "Labeller confidence from 0 to 1."),
        ts("created_at", "Time of the assertion."),
        num("revision", "", "Durable revision that wrote the label."),
    ],
};

pub static DIM_MACHINE: Table = Table {
    name: "dim_machine",
    grain: "One machine namespace.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Namespace; the machine's configured name."),
        label("display_name", "Display name."),
    ],
};

pub static DIM_HARNESS: Table = Table {
    name: "dim_harness",
    grain: "One harness.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("harness_key", "Harness identifier."),
        label("display_name", "Display name."),
    ],
};

pub static DIM_TOOL: Table = Table {
    name: "dim_tool",
    grain: "One tool name.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("tool_key", "Tool name as the harness reports it."),
        label("display_name", "Display name."),
    ],
};

pub static DIM_DATE: Table = Table {
    name: "dim_date",
    grain: "One UTC calendar day.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        int_key("date_key", "yyyymmdd."),
        ts("day_start", "Start of the day."),
        num("year", "", "Calendar year."),
        num("month", "", "Month, 1 to 12."),
        num("day", "", "Day of the month."),
        num("iso_week", "", "ISO week number."),
        num("weekday", "", "ISO weekday, 1 (Monday) to 7."),
    ],
};

pub static DIM_SESSION: Table = Table {
    name: "dim_session",
    grain: "One session.",
    kind: Kind::Session,
    sort_time: Some("started_at"),
    partition: PartitionKind::SessionGrain("started_at"),
    columns: &[
        key("session_uid", "Session UID."),
        key("machine_key", "Key into dim_machine."),
        key("harness_key", "Key into dim_harness."),
        en(
            "role",
            ROLE,
            "Role from native lineage first; unknown is never root.",
        ),
        key_opt("parent_session_uid", "Parent session UID."),
        en("parent_method", PARENT_METHOD, "How the parent was found."),
        key_opt("lane_root_uid", "Session UID of the lane's root."),
        key(
            "repo_key",
            "Key into dim_repo; never a path or a hash of one.",
        ),
        label_opt("branch", "Branch at the start of the session."),
        en("status", STATUS, "Session status."),
        ts_opt("started_at", "Start of the session, when known."),
        ts_opt("ended_at", "End of the session; null while it runs."),
        key(
            "native_session_id",
            "Origin-local native session identifier.",
        ),
        key_opt(
            "trajectory_id",
            "Antigravity trajectory identifier, distinct from the cascade.",
        ),
        key_opt(
            "thread_id",
            "Current strong T3 app thread binding for Antigravity.",
        ),
        key_opt(
            "provider_instance_id",
            "T3 provider instance of the current binding.",
        ),
        ts_opt(
            "thread_created_at",
            "Creation of the currently bound T3 app thread.",
        ),
        ts_opt(
            "thread_updated_at",
            "Last update of the currently bound T3 app thread.",
        ),
        label_opt(
            "thread_selected_model",
            "Current model selection of the bound T3 app thread.",
        ),
        real_opt(
            "reported_usd",
            "usd",
            "Spend the harness reported itself, when it does.",
        ),
        num("step_count", "steps", "Steps in the session."),
        en(
            "step_coverage",
            STEP_COVERAGE,
            "Whether response steps are available.",
        ),
        en(
            "usage_coverage",
            USAGE_COVERAGE,
            "Grain and completeness of observed usage.",
        ),
        en(
            "source_status",
            SOURCE_STATUS,
            "Source cohort status at publication.",
        ),
        en(
            "computation_status",
            COMPUTATION_STATUS,
            "Recorded computation status at publication.",
        ),
        num(
            "exclusive_step_count",
            "steps",
            "Exclusive steps represented by this row.",
        ),
        num(
            "unknown_step_count",
            "steps",
            "Steps with unknown recorded values.",
        ),
        num(
            "unclassified_step_count",
            "steps",
            "Steps with no deterministic activity label.",
        ),
        num_opt(
            "taxonomy_version",
            "",
            "Taxonomy version when categorical labels were admitted.",
        ),
        num(
            "transform_version",
            "",
            "Transform version that produced the row.",
        ),
        num("rules_version", "", "Rules version that produced the row."),
    ],
};

pub static DIM_REPO: Table = Table {
    name: "dim_repo",
    grain: "One repository identity.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key(
            "repo_key",
            "Join key: the repo_id of a remote, a random local ID, or `unknown`.",
        ),
        label_opt(
            "repo_id",
            "Sanitised remote repo_id; null for a local repository.",
        ),
        path_opt(
            "repo_path",
            "Local repository path; null for a remote and for the shared `unknown` key.",
        ),
        label("display_name", "Display name."),
    ],
};

pub static DIM_MODEL: Table = Table {
    name: "dim_model",
    grain: "One immutable model identity.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("model_key", "Model identifier as the harness reports it."),
        label("model", "Model name."),
        label_opt("provider", "Provider name."),
    ],
};

pub static DIM_PRICE: Table = Table {
    name: "dim_price",
    grain: "One rate of one price version (SCD2).",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("price_version", "Price version."),
        label("provider", "Provider name."),
        label("model", "Model name."),
        en("rate_kind", RATE_KIND, "Billing input the rate applies to."),
        label_opt("tier", "Pricing tier, when the rate is tiered."),
        label_opt("speed", "Speed mode the rate applies to; null for all."),
        label_opt(
            "service_tier",
            "Service tier the rate applies to; null for all.",
        ),
        num_opt(
            "threshold_tokens",
            "tokens",
            "Context size above which the tier applies.",
        ),
        en(
            "unit",
            PRICE_UNIT,
            "What usd_per_unit prices: a million tokens or one request.",
        ),
        real("usd_per_unit", "usd", "Price per `unit`."),
        ts("valid_from", "Start of validity."),
        ts_opt("valid_to", "End of validity; null while current."),
        ts("learned_at", "When Semon learned the rate."),
        label("model_alias", "Normalized model identifier."),
        flag("is_proxy", "True for a gateway proxy rate."),
        en("rate_status", RATE_STATUS, "Availability of this rate."),
        en(
            "fast_mode",
            FAST_MODE,
            "How the rate applies to fast execution.",
        ),
        real_opt(
            "fast_multiplier",
            "",
            "Multiplier on standard rates for fast execution.",
        ),
        en("source", PRICE_SOURCE, "Source of this rate."),
    ],
};

/// Every analytics table, facts first.
pub static DIM_T3_SOURCE: Table = Table {
    name: "dim_t3_source",
    grain: "One materialized T3 SQLite origin per machine key.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Hostname of the T3 SQLite origin."),
        ts_opt(
            "coverage_start_at",
            "Earliest observed interaction, wait issue, or run request.",
        ),
        ts_opt(
            "latest_interaction_at",
            "Latest observed owner interaction.",
        ),
        ts_opt("latest_run_at", "Latest observed run request."),
        ts(
            "materialized_at",
            "Time this origin snapshot was materialized.",
        ),
    ],
};

pub const T3_LINEAGE_COVERAGE: &[&str] = &[
    "unavailable",
    "unsupported",
    "partial",
    "supported",
    "omitted_for_size",
    "invalid_identifiers",
];

pub const T3_DELEGATION_STATUS: &[&str] = &[
    "idle",
    "pending",
    "running",
    "waiting",
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "unknown",
];

pub const T3_DELEGATION_REASON: &[&str] = &[
    "parent_run_unmatched",
    "conflicting_child_location",
    "remote_origin_unmapped",
    "remote_run_missing",
    "remote_reference_incomplete",
    "child_thread_unmatched",
    "broken_or_cyclic_thread_lineage",
    "child_thread_parent_mismatch",
    "child_run_unmatched",
    "conflicting_run_evidence",
    "continuation_run_unmatched",
    "cyclic_run_continuation",
    "dispatch_unresolved",
    "delegate_unmatched",
];

pub const T3_DELEGATION_RUN_EVIDENCE: &[&str] = &[
    "delegated_task_id",
    "spawn_transfer",
    "continuation",
    "cancelled_run_id",
];

pub static DIM_T3_THREAD: Table = Table {
    name: "dim_t3_thread",
    grain: "One T3 thread per machine key and thread ID.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Hostname of the T3 SQLite origin."),
        key("thread_id", "Origin-local T3 app thread ID."),
        key("project_id", "Origin-local T3 project ID."),
        key_opt(
            "parent_thread_id",
            "Origin-local parent thread ID recorded by T3.",
        ),
        key_opt(
            "root_thread_id",
            "Own thread ID for top-level threads, otherwise the root reached through subagent parents. Null for a broken chain or cycle.",
        ),
        label_opt(
            "relationship_to_parent",
            "Recorded T3 lineage relationship.",
        ),
        en(
            "thread_role",
            T3_THREAD_ROLE,
            "Subagent if T3 records the subagent relationship or a parent without a relationship. Otherwise top level.",
        ),
        key(
            "repo_key",
            "Canonical remote Git origin resolved from the workspace root during local materialization. Unknown when unavailable or using recorded facts.",
        ),
        label_opt(
            "project_title",
            "T3 project title, null when the project is missing.",
        ),
        path_opt(
            "workspace_root",
            "T3 project workspace root, null when the project is missing.",
        ),
        ts("created_at", "Time T3 created the thread."),
        ts("updated_at", "Time T3 last updated the thread."),
    ],
};

pub static FACT_T3_OWNER_INTERACTION_HOUR: Table = Table {
    name: "fact_t3_owner_interaction_hour",
    grain: "One machine and UTC hour with observed owner interactions.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Hostname of the T3 SQLite origin."),
        ts("hour_start", "Start of the UTC hour."),
        int_key("date_key", "UTC date key in YYYYMMDD form."),
        num(
            "typed_messages",
            "count",
            "Owner-typed web, mobile, and desktop messages without notifications.",
        ),
        num(
            "user_input_issued",
            "count",
            "User-input requests issued in the hour.",
        ),
        num(
            "user_input_answered",
            "count",
            "User-input requests resolved with an answers object in the hour.",
        ),
        num(
            "secret_prompts",
            "count",
            "Secret requests started in the hour.",
        ),
        num(
            "secret_saved",
            "count",
            "Secret requests completed as saved in the hour.",
        ),
    ],
};

pub static FACT_T3_WAIT: Table = Table {
    name: "fact_t3_wait",
    grain: "One runtime request per machine key and request ID.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Hostname of the T3 SQLite origin."),
        key("request_id", "Origin-local T3 runtime request ID."),
        key("thread_id", "Origin-local T3 app thread ID."),
        key_opt(
            "run_id",
            "Origin-local T3 run ID from the request's provider turn and attempt.",
        ),
        en("kind", T3_WAIT_KIND, "Runtime request category."),
        en("status", T3_WAIT_STATUS, "Recorded runtime request state."),
        flag("has_answers", "Whether T3 recorded an answers object."),
        ts("issued_at", "Time T3 created the runtime request."),
        ts_opt("resolved_at", "Time T3 resolved the runtime request."),
        num_opt(
            "duration_ms",
            "ms",
            "Elapsed time from issue to resolution for a valid pair.",
        ),
    ],
};

pub static FACT_T3_RUN: Table = Table {
    name: "fact_t3_run",
    grain: "One historical T3 run per machine key and run ID.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Hostname of the T3 SQLite origin."),
        key("run_id", "Origin-local T3 run ID."),
        key("thread_id", "Origin-local T3 app thread ID."),
        int_key("ordinal", "Run ordinal within the T3 app thread."),
        label(
            "provider",
            "T3 provider driver, or unknown when unqualified.",
        ),
        key_opt(
            "provider_instance_id",
            "Origin-local T3 provider instance ID.",
        ),
        key_opt(
            "native_session_id",
            "Origin-local native session identifier from a strong Codex or Claude Code \
             provider-thread reference.",
        ),
        en("status", T3_RUN_STATUS, "Recorded T3 run state."),
        label_opt("selected_model", "Model selected on this T3 run."),
        label_opt(
            "executed_model",
            "Reported execution model of the run's unique attributed provider turn.",
        ),
        ts("requested_at", "Time T3 accepted the run request."),
        ts_opt("started_at", "Recorded run start."),
        ts_opt("completed_at", "Recorded run completion."),
        num_opt(
            "duration_ms",
            "ms",
            "Elapsed time from start to completion for a valid pair.",
        ),
        flag("failed", "Whether T3 marked the run failed."),
    ],
};

pub static DIM_PRICE_OVERRIDE: Table = Table {
    name: "dim_price_override",
    grain: "One verified custody price override per step and evidence digest",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("step_uid", "Stable analytics step identity"),
        key("evidence_sha256", "SHA-256 of the typed step evidence"),
        real("usd_est", "usd", "Verified total cost"),
        real_opt("input_usd", "usd", "Verified input cost"),
        real_opt("cache_read_usd", "usd", "Verified cache read cost"),
        real_opt("cache_write_usd", "usd", "Verified cache write cost"),
        real_opt("output_usd", "usd", "Verified output cost"),
        key(
            "override_version",
            "Version of the verified custody override",
        ),
        label("override_source", "Source of the verified custody override"),
    ],
};

pub static AGG_USAGE_DAILY: Table = Table {
    name: "agg_usage_daily",
    grain: "One UTC day, machine, harness and billing selector bucket.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("dt", "UTC fact date."),
        key_opt("machine_key", "Machine owning the native session."),
        key("harness_key", "Native harness."),
        key("model_key", "Execution model used for reporting."),
        label_opt(
            "model_alias",
            "Execution model alias used for step pricing.",
        ),
        label_opt("provider", "Native billing provider."),
        label_opt("speed", "Reported pricing speed."),
        label_opt("service_tier", "Reported service tier."),
        flag("split_unknown", "Cache write TTL split is unknown."),
        flag("cache_unknown", "Cached input split is unknown."),
        flag(
            "usage_known",
            "The source row qualifies for catalog pricing.",
        ),
        flag("is_turn", "Managed turn rather than exclusive step."),
        num_opt(
            "min_prompt_tokens",
            "tokens",
            "Smallest prompt in this threshold bucket.",
        ),
        num_opt(
            "max_prompt_tokens",
            "tokens",
            "Largest prompt in this threshold bucket.",
        ),
        ts(
            "as_of",
            "Catalog lookup time. Same-day pricing uses UTC midnight unless the date has sub-day rates.",
        ),
        label_opt(
            "eligible_google_id",
            "Google model ID for a turn eligible for list pricing.",
        ),
        num(
            "input_tokens",
            "tokens",
            "Input quantity for pricing before the cache proxy split.",
        ),
        num("output_tokens", "tokens", "Output quantity for pricing."),
        num(
            "cache_read_tokens",
            "tokens",
            "Cache read quantity for pricing.",
        ),
        num(
            "cache_write_5m_tokens",
            "tokens",
            "Five-minute cache write quantity.",
        ),
        num(
            "cache_write_1h_tokens",
            "tokens",
            "One-hour cache write quantity.",
        ),
        num("web_search_requests", "requests", "Billed web searches."),
        num("tokens", "tokens", "Total tokens attributed to the report."),
        num(
            "row_count",
            "rows",
            "Number of source facts in this bucket.",
        ),
        flag(
            "has_override",
            "Verified custody override is available on every row in this bucket.",
        ),
        real_opt(
            "override_usd",
            "usd",
            "Sum of verified custody costs, used only if catalog pricing is unavailable.",
        ),
    ],
};

pub static AGG_ACTIVITY_DAILY: Table = Table {
    name: "agg_activity_daily",
    grain: "One UTC day, machine, harness and activity provider.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("dt", "UTC fact date."),
        key("machine_key", "Machine owning the native session."),
        key("harness_key", "Native harness."),
        key(
            "provider",
            "Report provider, including Kiro inferred from Claude usage.",
        ),
        ts_opt("last_step", "Latest exclusive step included in activity."),
        ts_opt(
            "last_turn",
            "Latest managed Antigravity turn included in activity.",
        ),
        ts_opt(
            "last_ingest",
            "Latest source observation included in the report's ingest signal.",
        ),
        num("steps", "rows", "Exclusive steps included in activity."),
        num(
            "turns",
            "rows",
            "Managed Antigravity turns included in activity.",
        ),
    ],
};

pub static AGG_SESSION_ACTIVITY: Table = Table {
    name: "agg_session_activity",
    grain: "One UTC day, machine, harness, activity provider and native session.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("dt", "UTC fact date."),
        key("machine_key", "Machine owning the native session."),
        key("harness_key", "Native harness."),
        key(
            "provider",
            "Report provider, including Kiro inferred from Claude usage.",
        ),
        key("session_uid", "Qualified native session UID."),
        ts_opt("min_ts", "Oldest activity in this session slice."),
        ts_opt("max_ts", "Latest activity in this session slice."),
        ts_opt(
            "last_ingest",
            "Latest source observation, including nonexclusive usage.",
        ),
        flag("has_step", "Includes exclusive non-Antigravity activity."),
        flag("has_turn", "Includes managed Antigravity activity."),
        flag(
            "has_cache_unknown",
            "Includes a step with an unknown cache split.",
        ),
        num(
            "exclusive_non_ag_step_count",
            "rows",
            "Exclusive non-Antigravity steps.",
        ),
        num("turn_count", "rows", "Managed Antigravity turns."),
        col(
            "event_ms",
            Type::IntegerList,
            false,
            Class::Time,
            "Activity timestamps in UTC milliseconds for exact partial-day counts and freshness.",
        ),
    ],
};

pub static AGG_TASK_USAGE: Table = Table {
    name: "agg_task_usage",
    grain: "One live exclusive step or managed Google turn for task attribution.",
    kind: Kind::Dimension,
    sort_time: None,
    partition: PartitionKind::DerivedDt,
    columns: &[
        key("session_uid", "Qualified native session UID."),
        key_opt("machine_key", "Machine owning the linked native session."),
        key_opt("harness_key", "Harness of the linked native session."),
        key_opt(
            "native_session_id",
            "Origin-local native session identifier, when linked.",
        ),
        key_opt("thread_id", "T3 thread bound to the managed turn."),
        key_opt(
            "repo_key",
            "Step repository, or the native session repository for a managed turn.",
        ),
        ts(
            "attributed_at",
            "Exact attribution time, from the step or turn start.",
        ),
        ts(
            "as_of",
            "Exact catalog lookup time, from the step start or turn end when available.",
        ),
        flag("is_turn", "True for managed Google turns."),
        key_opt(
            "eligible_google_id",
            "Google model ID for a turn eligible for catalog pricing.",
        ),
        key_opt(
            "model_key",
            "Execution model used for reporting and pricing.",
        ),
        label_opt(
            "model_alias",
            "Execution model alias used for step pricing.",
        ),
        label("provider", "Native billing provider."),
        label_opt("speed", "Reported pricing speed."),
        label_opt("service_tier", "Reported service tier."),
        flag("split_unknown", "Cache write TTL split is unknown."),
        flag("cache_unknown", "Cached input split is unknown."),
        num_opt(
            "prompt_size_tokens",
            "tokens",
            "Exact prompt size used to select a context tier.",
        ),
        num(
            "input_tokens",
            "tokens",
            "Uncached input before the cache proxy split.",
        ),
        num("output_tokens", "tokens", "Output quantity for pricing."),
        num(
            "cache_read_tokens",
            "tokens",
            "Cache read quantity for pricing.",
        ),
        num(
            "cache_write_5m_tokens",
            "tokens",
            "Five-minute cache write quantity.",
        ),
        num(
            "cache_write_1h_tokens",
            "tokens",
            "One-hour cache write quantity.",
        ),
        num("web_search_requests", "requests", "Billed web searches."),
        num(
            "tokens",
            "tokens",
            "Total tokens for task attribution, including unpriced usage.",
        ),
        real_opt(
            "override_usd",
            "usd",
            "Verified custody cost, used only if catalog pricing is unavailable.",
        ),
    ],
};

pub static DIM_T3_LINEAGE_SOURCE: Table = Table {
    name: "dim_t3_lineage_source",
    grain: "One T3 delegation source coverage row per machine key.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Origin of the dispatch snapshot."),
        en(
            "lineage_coverage",
            T3_LINEAGE_COVERAGE,
            "Coverage of the T3 dispatch and child-run projection.",
        ),
        flag(
            "runs_truncated",
            "The Push byte budget excluded one or more T3 run rows.",
        ),
    ],
};

pub static FACT_T3_DELEGATION: Table = Table {
    name: "fact_t3_delegation",
    grain: "One T3 app-owned dispatch per machine key and delegate ID.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Origin of this dispatch and its parent IDs."),
        key("delegate_id", "T3 task node ID derived for the dispatch."),
        key(
            "parent_thread_id",
            "Recorded origin-local parent thread ID.",
        ),
        key_opt(
            "parent_run_id",
            "Recorded parent run ID. Join only after checking lineage.",
        ),
        key("parent_node_id", "Recorded parent execution node ID."),
        key_opt("child_thread_id", "Recorded local child thread ID."),
        key_opt(
            "remote_environment_id",
            "Recorded T3 linked environment ID.",
        ),
        key_opt(
            "remote_thread_id",
            "Child thread ID within the recorded remote environment.",
        ),
        key_opt(
            "remote_run_id",
            "Child run ID within the recorded remote environment.",
        ),
        en(
            "status",
            T3_DELEGATION_STATUS,
            "Recorded dispatch lifecycle state.",
        ),
        ts_opt("started_at", "Recorded dispatch start time."),
        ts_opt("completed_at", "Recorded dispatch completion time."),
        ts("updated_at", "Recorded dispatch update time."),
        en_opt(
            "ambiguity_reason",
            T3_DELEGATION_REASON,
            "Why no exact local child-run edge is available.",
        ),
    ],
};

pub static FACT_T3_DELEGATION_RUN: Table = Table {
    name: "fact_t3_delegation_run",
    grain: "One candidate local child run per machine key and child run ID.",
    kind: Kind::OriginSnapshot,
    sort_time: None,
    partition: PartitionKind::None,
    columns: &[
        key("machine_key", "Origin of the local run and delegate."),
        key_opt(
            "delegate_id",
            "Verified local delegate ID, null for unresolved candidates.",
        ),
        key("child_thread_id", "Origin-local child thread ID."),
        key("child_run_id", "Origin-local child run ID."),
        ts("requested_at", "Recorded child run request time."),
        en_opt(
            "evidence",
            T3_DELEGATION_RUN_EVIDENCE,
            "Source evidence for a verified local run binding.",
        ),
        en_opt(
            "ambiguity_reason",
            T3_DELEGATION_REASON,
            "Why the candidate could not be associated with a dispatch.",
        ),
    ],
};

pub static TABLES: [&Table; 28] = [
    &FACT_STEP,
    &FACT_TOOL_CALL,
    &FACT_TURN,
    &FACT_ANTIGRAVITY_RUN,
    &FACT_ANTIGRAVITY_TRANSCRIPT_STEP,
    &FACT_COMPACTION,
    &FACT_LABEL,
    &DIM_MACHINE,
    &DIM_HARNESS,
    &DIM_TOOL,
    &DIM_DATE,
    &DIM_SESSION,
    &DIM_REPO,
    &DIM_MODEL,
    &DIM_PRICE,
    &DIM_PRICE_OVERRIDE,
    &DIM_T3_SOURCE,
    &DIM_T3_THREAD,
    &FACT_T3_OWNER_INTERACTION_HOUR,
    &FACT_T3_WAIT,
    &FACT_T3_RUN,
    &DIM_T3_LINEAGE_SOURCE,
    &FACT_T3_DELEGATION,
    &FACT_T3_DELEGATION_RUN,
    &AGG_USAGE_DAILY,
    &AGG_ACTIVITY_DAILY,
    &AGG_SESSION_ACTIVITY,
    &AGG_TASK_USAGE,
];

pub fn table(name: &str) -> Option<&'static Table> {
    TABLES.iter().copied().find(|table| table.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn table_names_are_unique_and_complete() {
        let names: HashSet<_> = TABLES.iter().map(|table| table.name).collect();
        assert_eq!(names.len(), TABLES.len());
        for expected in [
            "fact_step",
            "fact_tool_call",
            "fact_turn",
            "fact_antigravity_run",
            "fact_antigravity_transcript_step",
            "fact_compaction",
            "fact_label",
            "dim_machine",
            "dim_harness",
            "dim_tool",
            "dim_date",
            "dim_session",
            "dim_repo",
            "dim_model",
            "dim_price",
            "dim_price_override",
            "dim_t3_source",
            "dim_t3_thread",
            "fact_t3_owner_interaction_hour",
            "fact_t3_wait",
            "fact_t3_run",
            "dim_t3_lineage_source",
            "fact_t3_delegation",
            "fact_t3_delegation_run",
            "agg_usage_daily",
            "agg_activity_daily",
            "agg_session_activity",
            "agg_task_usage",
        ] {
            assert!(names.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn column_names_are_unique_and_documented() {
        for table in TABLES {
            assert!(!table.grain.is_empty(), "{} has no grain", table.name);
            let mut seen = HashSet::new();
            for column in table.columns {
                assert!(
                    seen.insert(column.name),
                    "{}.{} is declared twice",
                    table.name,
                    column.name
                );
                assert_ne!(column.name, GEN_COLUMN, "{} declares _gen", table.name);
                assert!(
                    !column.doc.is_empty(),
                    "{}.{} has no doc",
                    table.name,
                    column.name
                );
            }
        }
    }

    #[test]
    fn classes_match_their_columns() {
        for table in TABLES {
            for column in table.columns {
                let id = format!("{}.{}", table.name, column.name);
                assert_ne!(
                    column.class,
                    Class::Body,
                    "{id}: analytics has no body column"
                );
                let is_enum = column.class == Class::Enum;
                if is_enum && column.data_type == Type::Text {
                    assert!(!column.values.is_empty(), "{id}: enum without values");
                } else {
                    assert!(
                        column.values.is_empty(),
                        "{id}: values on a non-enum text column"
                    );
                }
                match column.class {
                    Class::Time => assert!(
                        matches!(column.data_type, Type::Timestamp | Type::IntegerList),
                        "{id}"
                    ),
                    Class::Number => assert!(
                        matches!(column.data_type, Type::Integer | Type::Float),
                        "{id}"
                    ),
                    _ => assert_ne!(column.data_type, Type::Timestamp, "{id}"),
                }
                if column.class != Class::Number {
                    assert!(column.unit.is_empty(), "{id}: unit on a non-number");
                }
                let mut values = HashSet::new();
                for value in column.values {
                    assert!(values.insert(*value), "{id}: duplicate value {value}");
                }
            }
        }
    }

    #[test]
    fn kinds_have_their_columns() {
        for table in TABLES {
            let session = table.column(SESSION_COLUMN);
            if table.kind == Kind::Session {
                let session = session.unwrap_or_else(|| panic!("{} lacks session_uid", table.name));
                assert_eq!(session.class, Class::Key);
                assert!(!session.nullable);
            }
            match table.sort_time {
                Some(name) => {
                    let column = table.column(name).expect("sort column exists");
                    assert_eq!(column.class, Class::Time, "{}", table.name);
                }
                None => assert!(
                    matches!(table.kind, Kind::Dimension | Kind::OriginSnapshot),
                    "{}",
                    table.name
                ),
            }
        }
    }

    #[test]
    fn arrow_schemas_follow_the_declaration() {
        for table in TABLES {
            let declared = table.arrow_schema();
            assert_eq!(declared.fields().len(), table.columns.len());
            let file = table.file_schema();
            assert_eq!(file.fields().len(), table.columns.len() + 1);
            assert_eq!(file.field(table.columns.len()).name(), GEN_COLUMN);
            for (column, field) in table.columns.iter().zip(declared.fields()) {
                assert_eq!(column.name, field.name());
                assert_eq!(column.nullable, field.is_nullable());
                assert_eq!(column.data_type.arrow(), *field.data_type());
            }
        }
    }

    #[test]
    fn billing_inputs_are_kept_apart() {
        let step = table("fact_step").unwrap();
        for name in [
            "cache_write_5m_tokens",
            "cache_write_1h_tokens",
            "web_search_requests",
            "speed",
            "service_tier",
            "prompt_size_tokens",
            "split_unknown",
            "cache_unknown",
        ] {
            assert!(step.column(name).is_some(), "fact_step lacks {name}");
        }
        assert!(step.column("cache_write_tokens").is_none());
        let price = table("dim_price").unwrap();
        let rates = price.column("rate_kind").unwrap().values;
        for kind in ["cache_write_5m", "cache_write_1h", "web_search_request"] {
            assert!(rates.contains(&kind), "dim_price lacks rate kind {kind}");
        }
        assert_eq!(price.column("unit").unwrap().values, ["mtok", "request"]);
    }

    #[test]
    fn local_paths_are_never_keys() {
        let repo = table("dim_repo").unwrap();
        assert_eq!(repo.column("repo_path").unwrap().class, Class::Path);
        assert!(repo.column("repo_path").unwrap().nullable);
        assert_eq!(repo.column("repo_key").unwrap().class, Class::Key);
        let thread = table("dim_t3_thread").unwrap();
        assert_eq!(thread.column("workspace_root").unwrap().class, Class::Path);
        assert!(thread.column("title").is_none());
        for table in TABLES {
            for column in table.columns {
                if column.name.contains("path") {
                    assert_eq!(column.class, Class::Path, "{}.{}", table.name, column.name);
                }
            }
        }
    }

    #[test]
    fn lookup_finds_tables() {
        assert_eq!(table("fact_step").map(|t| t.name), Some("fact_step"));
        assert!(table("fact_nothing").is_none());
    }
}
