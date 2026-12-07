//! Deterministic, generated ASI schema reference.
//!
//! This module is deliberately independent of DuckDB so the schema tool can use the
//! same definitions in ordinary `semon-asi` builds.

use std::fmt::Write;

use crate::schema::{
    ACTIVITY, ASI_SCHEMA_VERSION, COMPACTION_TRIGGER, COMPUTATION_STATUS, CONTEXT_BAND, Class,
    Column, DIM_SESSION, FACT_LABEL, FACT_STEP, FACT_TURN, FAST_MODE, INITIATOR, Kind,
    PARENT_METHOD, PRICE_SOURCE, PRICE_UNIT, PartitionKind, RATE_KIND, RATE_STATUS, ROLE,
    SOURCE_STATUS, STATUS, STEP_COVERAGE, T3_RUN_STATUS, T3_THREAD_ROLE, T3_WAIT_KIND,
    T3_WAIT_STATUS, TARGET_TYPE, TRIGGER, Table, Type, USAGE_COVERAGE, USAGE_OWNER,
    V9_FACT_SESSION, WASTE_KIND, table as schema_table,
};

use crate::read_pricing::{
    FACT_SESSION_VIEW_SQL, V_PRICE_WIDE_SQL, V_SESSION_COST_SQL, V_STEP_COST_SQL,
    V_TRANSCRIPT_STEP_COST_SQL, V_TURN_COST_SQL, V_USAGE_DAILY_COST_SQL,
};

/// A named closed enum set in the analytics schema.
pub struct EnumDefinition {
    pub name: &'static str,
    pub values: &'static [&'static str],
}

/// A column exposed by a semantic view.
#[derive(Clone, Copy)]
pub struct ViewColumn {
    pub name: &'static str,
    pub data_type: Type,
    pub nullable: bool,
}

/// A generated query view. `sql` is owned by the query engine; the output shape is
/// declared here so that this module remains free of DuckDB.
pub struct SemanticView {
    pub name: &'static str,
    pub shape: ViewShape,
    pub sql: &'static str,
}

/// The declared source of a semantic view's result columns.
#[derive(Clone, Copy)]
pub enum ViewShape {
    /// Columns the view defines itself, such as aggregates.
    Explicit(&'static [ViewColumn]),
    /// A projection of selected columns from one analytics table.
    TableProjection {
        table: &'static Table,
        columns: &'static [&'static str],
    },
    /// A semantic view with the exact columns of a retired table.
    RetiredTable(&'static Table),
    /// All stored table columns plus generated columns in query result order.
    TableWithGenerated {
        table: &'static Table,
        columns: &'static [ViewColumn],
    },
}

impl SemanticView {
    /// Resolves the view's output columns in query result order.
    pub fn columns(&self) -> Vec<ViewColumn> {
        match self.shape {
            ViewShape::Explicit(columns) => columns.to_vec(),
            ViewShape::RetiredTable(table) => table.columns.iter().map(view_column).collect(),
            ViewShape::TableProjection { table, columns } => columns
                .iter()
                .map(|name| view_column(table.column(name).expect("declared view column exists")))
                .collect(),
            ViewShape::TableWithGenerated { table, columns } => table
                .columns
                .iter()
                .map(view_column)
                .chain(std::iter::once(generation_column()))
                .chain(table.is_partitioned().then_some(ViewColumn {
                    name: crate::schema::DT_COLUMN,
                    data_type: Type::Text,
                    nullable: false,
                }))
                .chain(columns.iter().copied())
                .collect(),
        }
    }
}

fn view_column(column: &Column) -> ViewColumn {
    ViewColumn {
        name: column.name,
        data_type: column.data_type,
        nullable: column.nullable,
    }
}

fn generation_column() -> ViewColumn {
    ViewColumn {
        name: crate::schema::GEN_COLUMN,
        data_type: Type::Integer,
        nullable: false,
    }
}

/// A table lookup failure for schema consumers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownTable(pub String);

impl std::fmt::Display for UnknownTable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "unknown ASI table: {}", self.0)
    }
}

impl std::error::Error for UnknownTable {}

pub const ENUMS: &[EnumDefinition] = &[
    EnumDefinition {
        name: "usage_owner",
        values: USAGE_OWNER,
    },
    EnumDefinition {
        name: "step_coverage",
        values: STEP_COVERAGE,
    },
    EnumDefinition {
        name: "usage_coverage",
        values: USAGE_COVERAGE,
    },
    EnumDefinition {
        name: "context_band",
        values: CONTEXT_BAND,
    },
    EnumDefinition {
        name: "rate_status",
        values: RATE_STATUS,
    },
    EnumDefinition {
        name: "fast_mode",
        values: FAST_MODE,
    },
    EnumDefinition {
        name: "price_source",
        values: PRICE_SOURCE,
    },
    EnumDefinition {
        name: "activity",
        values: ACTIVITY,
    },
    EnumDefinition {
        name: "waste_kind",
        values: WASTE_KIND,
    },
    EnumDefinition {
        name: "trigger",
        values: TRIGGER,
    },
    EnumDefinition {
        name: "compaction_trigger",
        values: COMPACTION_TRIGGER,
    },
    EnumDefinition {
        name: "initiator",
        values: INITIATOR,
    },
    EnumDefinition {
        name: "target_type",
        values: TARGET_TYPE,
    },
    EnumDefinition {
        name: "role",
        values: ROLE,
    },
    EnumDefinition {
        name: "parent_method",
        values: PARENT_METHOD,
    },
    EnumDefinition {
        name: "status",
        values: STATUS,
    },
    EnumDefinition {
        name: "source_status",
        values: SOURCE_STATUS,
    },
    EnumDefinition {
        name: "computation_status",
        values: COMPUTATION_STATUS,
    },
    EnumDefinition {
        name: "rate_kind",
        values: RATE_KIND,
    },
    EnumDefinition {
        name: "price_unit",
        values: PRICE_UNIT,
    },
    EnumDefinition {
        name: "t3_thread_role",
        values: T3_THREAD_ROLE,
    },
    EnumDefinition {
        name: "t3_wait_kind",
        values: T3_WAIT_KIND,
    },
    EnumDefinition {
        name: "t3_wait_status",
        values: T3_WAIT_STATUS,
    },
    EnumDefinition {
        name: "t3_run_status",
        values: T3_RUN_STATUS,
    },
];

/// Single source for query-function validation and the generated reference.
/// Keep functions pure and conservative; catalog, file, environment, dynamic SQL
/// and extension functions are deliberately absent. Operators are functions in
/// DuckDB's AST.
pub const FUNCTIONS: &[&str] = &[
    "+",
    "-",
    "*",
    "/",
    "//",
    "%",
    "**",
    "=",
    "!=",
    "<",
    ">",
    "<=",
    ">=",
    "~~",
    "!~~",
    "abs",
    "avg",
    "ceil",
    "ceiling",
    "count",
    "count_star",
    "floor",
    "greatest",
    "least",
    "length",
    "lower",
    "upper",
    "trim",
    "ltrim",
    "rtrim",
    "round",
    "sqrt",
    "sum",
    "min",
    "max",
    "concat",
    "concat_ws",
    "contains",
    "starts_with",
    "ends_with",
    "substring",
    "substr",
    "replace",
    "split_part",
    "date_trunc",
    "date_part",
    "date_diff",
    "strftime",
    "epoch_ms",
    "make_date",
    "to_timestamp",
    "isfinite",
    "isinf",
    "isnan",
    "stddev_pop",
    "stddev_samp",
    "variance",
    "var_pop",
    "var_samp",
    "median",
    "quantile_cont",
    "quantile_disc",
    "bool_and",
    "bool_or",
    "first",
    "last",
    "arg_min",
    "arg_max",
    "string_agg",
    "list",
    "list_value",
    "list_sort",
    "struct_pack",
    "task_usage_cost",
    "spend_usage_cost",
    "spend_projected_usage_cost",
    "json_array",
    "json_extract",
    "json_extract_string",
    "json_valid",
    "to_json",
    "row_number",
    "rank",
    "dense_rank",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "ntile",
    "range",
    "generate_series",
    "unnest",
];

macro_rules! view_columns {
    ($(($name:literal, $kind:ident, $nullable:literal)),* $(,)?) => {
        &[$(ViewColumn { name: $name, data_type: Type::$kind, nullable: $nullable }),*]
    };
}

const PRICE_WIDE: &[ViewColumn] = view_columns![
    ("provider", Text, false),
    ("model", Text, false),
    ("model_alias", Text, false),
    ("is_proxy", Boolean, false),
    ("service_tier", Text, true),
    ("valid_from", Timestamp, false),
    ("valid_to", Timestamp, true),
    ("price_version", Text, false),
    ("std_input", Float, true),
    ("std_output", Float, true),
    ("std_cache_read", Float, true),
    ("std_cache_write_5m", Float, true),
    ("std_cache_write_1h", Float, true),
    ("std_long_input", Float, true),
    ("std_long_output", Float, true),
    ("std_long_cache_read", Float, true),
    ("std_long_cache_write_5m", Float, true),
    ("std_long_cache_write_1h", Float, true),
    ("fast_input", Float, true),
    ("fast_output", Float, true),
    ("fast_cache_read", Float, true),
    ("fast_cache_write_5m", Float, true),
    ("fast_cache_write_1h", Float, true),
    ("fast_long_input", Float, true),
    ("fast_long_output", Float, true),
    ("fast_long_cache_read", Float, true),
    ("fast_long_cache_write_5m", Float, true),
    ("fast_long_cache_write_1h", Float, true),
    ("std_threshold", Integer, true),
    ("fast_threshold", Integer, true),
    ("has_fast", Boolean, false),
    ("fast_mode", Text, false),
    ("fast_multiplier", Float, true),
    ("std_long_missing", Boolean, false),
    ("fast_long_missing", Boolean, false),
    ("r_web_search", Float, true),
];

const STEP_COST: &[ViewColumn] = view_columns![
    ("dt", Text, false),
    ("step_uid", Text, false),
    ("session_uid", Text, false),
    ("model_key", Text, false),
    ("usage_owner", Text, false),
    ("ts", Timestamp, true),
    ("date_key", Integer, true),
    ("repo_key", Text, false),
    ("provider", Text, false),
    ("model_alias", Text, false),
    ("speed", Text, true),
    ("service_tier", Text, true),
    ("prompt_size_tokens", Integer, false),
    ("input_tokens", Integer, false),
    ("output_tokens", Integer, false),
    ("cache_read_tokens", Integer, false),
    ("cache_write_5m_tokens", Integer, false),
    ("cache_write_1h_tokens", Integer, false),
    ("context_tokens", Integer, false),
    ("reasoning_tokens", Integer, true),
    ("web_search_requests", Integer, false),
    ("split_unknown", Boolean, false),
    ("cache_unknown", Boolean, false),
    ("list_usd", Float, true),
    ("usd_est", Float, true),
    ("exact_usd", Float, true),
    ("proxy_usd", Float, true),
    ("price_basis", Text, false),
    ("unpriced_reason", Text, true),
    ("price_version", Text, true),
    ("input_usd", Float, true),
    ("cache_read_usd", Float, true),
    ("cache_write_usd", Float, true),
    ("output_usd", Float, true),
    ("web_search_usd", Float, true),
];

const TURN_COST: &[ViewColumn] = view_columns![
    ("as_of", Timestamp, true),
    ("price_version", Text, true),
    ("usd_est", Float, true),
    ("input_usd", Float, true),
    ("cache_read_usd", Float, true),
    ("cache_write_usd", Float, true),
    ("output_usd", Float, true),
];

const TRANSCRIPT_STEP_COST: &[ViewColumn] = view_columns![
    ("dt", Text, false),
    ("session_uid", Text, false),
    ("step_index", Integer, false),
    ("observed_at", Timestamp, false),
    ("price_version", Text, true),
    ("usd_est", Float, true),
    ("input_usd", Float, true),
    ("cache_read_usd", Float, true),
    ("cache_write_usd", Float, true),
    ("output_usd", Float, true),
];

const SESSION_COST: &[ViewColumn] = view_columns![
    ("session_uid", Text, false),
    ("reported_usd", Float, true),
    ("usd_est", Float, true),
    ("exact_usd", Float, true),
    ("proxy_usd", Float, true),
    ("unpriced_steps", Integer, true),
];

const COST_BY_DAY: &[ViewColumn] = &[
    ViewColumn {
        name: "date_key",
        data_type: Type::Integer,
        nullable: true,
    },
    ViewColumn {
        name: "repo_key",
        data_type: Type::Text,
        nullable: false,
    },
    ViewColumn {
        name: "model_key",
        data_type: Type::Text,
        nullable: false,
    },
    ViewColumn {
        name: "price_version",
        data_type: Type::Text,
        nullable: true,
    },
    ViewColumn {
        name: "usd_est",
        data_type: Type::Float,
        nullable: true,
    },
    ViewColumn {
        name: "unpriced_steps",
        data_type: Type::Integer,
        nullable: false,
    },
];
const USAGE_DAILY_COST: &[ViewColumn] = &[
    ViewColumn {
        name: "dt",
        data_type: Type::Text,
        nullable: false,
    },
    ViewColumn {
        name: "is_turn",
        data_type: Type::Boolean,
        nullable: false,
    },
    ViewColumn {
        name: "tokens",
        data_type: Type::Integer,
        nullable: false,
    },
    ViewColumn {
        name: "row_count",
        data_type: Type::Integer,
        nullable: false,
    },
    ViewColumn {
        name: "exact_usd",
        data_type: Type::Float,
        nullable: true,
    },
    ViewColumn {
        name: "proxy_usd",
        data_type: Type::Float,
        nullable: true,
    },
    ViewColumn {
        name: "turn_usd",
        data_type: Type::Float,
        nullable: true,
    },
    ViewColumn {
        name: "cache_unknown",
        data_type: Type::Boolean,
        nullable: false,
    },
    ViewColumn {
        name: "model_key",
        data_type: Type::Text,
        nullable: true,
    },
    ViewColumn {
        name: "min_prompt_tokens",
        data_type: Type::Integer,
        nullable: true,
    },
    ViewColumn {
        name: "max_prompt_tokens",
        data_type: Type::Integer,
        nullable: true,
    },
    ViewColumn {
        name: "input_tokens",
        data_type: Type::Integer,
        nullable: true,
    },
    ViewColumn {
        name: "output_tokens",
        data_type: Type::Integer,
        nullable: true,
    },
];
const STEP_FAILURE_GENERATED: &[ViewColumn] = &[ViewColumn {
    name: "tool_calls",
    data_type: Type::Integer,
    nullable: false,
}];
const LANE_SESSION: &[&str] = &[
    "lane_root_uid",
    "session_uid",
    "parent_session_uid",
    "role",
    "repo_key",
    "status",
    "started_at",
    "ended_at",
];

/// Versioned with the query engine. Spend is at step grain, never multiplied by a
/// tool-call join. Missing prices remain visible as a count and never contribute zero.
pub const SEMANTIC_VIEWS: &[SemanticView] = &[
    SemanticView {
        name: "v_price_wide",
        shape: ViewShape::Explicit(PRICE_WIDE),
        sql: V_PRICE_WIDE_SQL,
    },
    SemanticView {
        name: "v_step_cost",
        shape: ViewShape::Explicit(STEP_COST),
        sql: V_STEP_COST_SQL,
    },
    SemanticView {
        name: "v_turn_cost",
        shape: ViewShape::TableWithGenerated {
            table: &FACT_TURN,
            columns: TURN_COST,
        },
        sql: V_TURN_COST_SQL,
    },
    SemanticView {
        name: "v_usage_daily_cost",
        shape: ViewShape::Explicit(USAGE_DAILY_COST),
        sql: V_USAGE_DAILY_COST_SQL,
    },
    SemanticView {
        name: "v_transcript_step_cost",
        shape: ViewShape::Explicit(TRANSCRIPT_STEP_COST),
        sql: V_TRANSCRIPT_STEP_COST_SQL,
    },
    SemanticView {
        name: "v_session_cost",
        shape: ViewShape::Explicit(SESSION_COST),
        sql: V_SESSION_COST_SQL,
    },
    SemanticView {
        name: "fact_session",
        shape: ViewShape::RetiredTable(&V9_FACT_SESSION),
        sql: FACT_SESSION_VIEW_SQL,
    },
    SemanticView {
        name: "cost_by_day",
        shape: ViewShape::Explicit(COST_BY_DAY),
        sql: "SELECT date_key, repo_key, model_key, price_version, sum(usd_est) AS usd_est, count(*) FILTER (WHERE usd_est IS NULL) AS unpriced_steps FROM v_step_cost WHERE usage_owner = 'exclusive' GROUP BY ALL",
    },
    SemanticView {
        name: "step_failure",
        shape: ViewShape::TableWithGenerated {
            table: &FACT_STEP,
            columns: STEP_FAILURE_GENERATED,
        },
        sql: "SELECT s.*, coalesce(t.tool_calls, 0) AS tool_calls FROM fact_step s LEFT JOIN (SELECT step_uid, count(*) AS tool_calls FROM fact_tool_call GROUP BY step_uid) t USING (step_uid) WHERE s.ok = false",
    },
    SemanticView {
        name: "lane_session",
        shape: ViewShape::TableProjection {
            table: &DIM_SESSION,
            columns: LANE_SESSION,
        },
        sql: "SELECT lane_root_uid, session_uid, parent_session_uid, role, repo_key, status, started_at, ended_at FROM dim_session",
    },
    SemanticView {
        name: "current_label",
        shape: ViewShape::TableWithGenerated {
            table: &FACT_LABEL,
            columns: &[],
        },
        sql: "SELECT * FROM fact_label QUALIFY row_number() OVER (PARTITION BY target_type, target_uid, field ORDER BY starts_with(labeller, 'human:') DESC, revision DESC, created_at DESC, label_id DESC) = 1",
    },
];

/// Looks up a declared analytics table for the single-table schema response.
pub fn table(name: &str) -> Result<&'static Table, UnknownTable> {
    schema_table(name).ok_or_else(|| UnknownTable(name.into()))
}

/// Renders the canonical schema JSON with stable ordering and a trailing newline.
pub fn json() -> String {
    let mut output = String::new();
    output.push_str("{\n  \"asi_schema_version\": ");
    output.push_str(&ASI_SCHEMA_VERSION.to_string());
    output.push_str(",\n  \"classes\": [");
    for (index, class) in classes().iter().enumerate() {
        if index > 0 {
            output.push_str(", ");
        }
        push_json(&mut output, class);
    }
    output.push_str("],\n  \"enums\": [\n");
    for (index, definition) in ENUMS.iter().enumerate() {
        output.push_str("    {\"name\": ");
        push_json(&mut output, definition.name);
        output.push_str(", \"values\": ");
        push_json_strings(&mut output, definition.values);
        output.push('}');
        comma_line(&mut output, index + 1 == ENUMS.len());
    }
    output.push_str("  ],\n  \"tables\": [\n");
    for (index, definition) in crate::schema::TABLES.iter().enumerate() {
        push_table_json(&mut output, definition, 4);
        comma_line(&mut output, index + 1 == crate::schema::TABLES.len());
    }
    output.push_str("  ],\n  \"views\": [\n");
    for (index, view) in SEMANTIC_VIEWS.iter().enumerate() {
        output.push_str("    {\"name\": ");
        push_json(&mut output, view.name);
        output.push_str(", \"columns\": [");
        for (column_index, column) in view.columns().iter().enumerate() {
            if column_index > 0 {
                output.push_str(", ");
            }
            push_view_column_json(&mut output, column);
        }
        output.push_str("]}");
        comma_line(&mut output, index + 1 == SEMANTIC_VIEWS.len());
    }
    output.push_str("  ],\n  \"functions\": ");
    push_json_strings(&mut output, FUNCTIONS);
    output.push_str("\n}\n");
    output
}

/// Renders the human-readable schema reference with stable ordering and a trailing newline.
pub fn markdown() -> String {
    let mut output = String::from("# ASI schema reference\n\n");
    writeln!(output, "ASI schema version: `{ASI_SCHEMA_VERSION}`.").unwrap();
    output.push_str("\nGenerated by `semon_asi::reference`; do not edit this file by hand. Set `SEMON_REGENERATE_ASI_SCHEMA=1` when running the reference drift test to rewrite it.\n\n## Classes\n\n");
    for class in classes() {
        writeln!(output, "- `{class}`").unwrap();
    }
    output.push_str("\n## Enums\n\n");
    for definition in ENUMS {
        writeln!(
            output,
            "- `{}`: {}",
            definition.name,
            definition
                .values
                .iter()
                .map(|value| format!("`{value}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .unwrap();
    }
    output.push_str("\n## Tables\n");
    for definition in crate::schema::TABLES {
        writeln!(
            output,
            "\n### `{}`\n\nGrain: {} Kind: `{}`.{}{}",
            definition.name,
            definition.grain,
            kind_name(definition.kind),
            definition
                .sort_time
                .map(|time| format!(" Sort time: `{time}`."))
                .unwrap_or_default(),
            if definition.partition == PartitionKind::DerivedDt {
                " Hive partition column: `dt` (UTC attribution date, text)."
            } else {
                ""
            }
        )
        .unwrap();
        if definition.kind == Kind::OriginSnapshot {
            output.push_str("\nStorage slices use `machine_key`");
            if let Some(column) = definition.snapshot_date_column() {
                write!(output, " and the UTC date of `{column}`").unwrap();
            }
            output.push_str(".\n");
        }
        output.push_str("\n| Column | Type | Nullable | Class | Unit | Values | Description |\n| --- | --- | --- | --- | --- | --- | --- |\n");
        for column in definition.columns {
            writeln!(
                output,
                "| `{}` | `{}` | {} | `{}` | {} | {} | {} |",
                column.name,
                type_name(column.data_type),
                column.nullable,
                class_name(column.class),
                display_unit(column.unit),
                display_values(column.values),
                column.doc
            )
            .unwrap();
        }
    }
    output.push_str("\n## Semantic views\n");
    for view in SEMANTIC_VIEWS {
        writeln!(
            output,
            "\n### `{}`\n\n| Column | Type | Nullable |\n| --- | --- | --- |",
            view.name
        )
        .unwrap();
        for column in view.columns() {
            writeln!(
                output,
                "| `{}` | `{}` | {} |",
                column.name,
                type_name(column.data_type),
                column.nullable
            )
            .unwrap();
        }
    }
    output.push_str("\n## Function allowlist\n\n");
    for function in FUNCTIONS {
        writeln!(output, "- `{function}`").unwrap();
    }
    output
}

fn classes() -> [&'static str; 7] {
    ["key", "enum", "number", "time", "name", "path", "body"]
}
fn class_name(class: Class) -> &'static str {
    match class {
        Class::Key => "key",
        Class::Enum => "enum",
        Class::Number => "number",
        Class::Time => "time",
        Class::Name => "name",
        Class::Path => "path",
        Class::Body => "body",
    }
}
fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Session => "session",
        Kind::Append => "append",
        Kind::Dimension => "dimension",
        Kind::OriginSnapshot => "origin_snapshot",
    }
}
fn type_name(data_type: Type) -> &'static str {
    match data_type {
        Type::Text => "text",
        Type::Integer => "integer",
        Type::Float => "float",
        Type::Boolean => "boolean",
        Type::Timestamp => "timestamp_ms_utc",
        Type::IntegerList => "integer_list",
    }
}
fn display_unit(unit: &str) -> String {
    if unit.is_empty() {
        "".into()
    } else {
        format!("`{unit}`")
    }
}
fn display_values(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| format!("`{value}`"))
        .collect::<Vec<_>>()
        .join(", ")
}
fn push_json(output: &mut String, value: &str) {
    output.push_str(&serde_json::to_string(value).expect("static reference strings serialize"));
}
fn push_json_strings(output: &mut String, values: &[&str]) {
    output.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            output.push_str(", ");
        }
        push_json(output, value);
    }
    output.push(']');
}
fn comma_line(output: &mut String, last: bool) {
    if !last {
        output.push(',');
    }
    output.push('\n');
}
fn push_column_json(output: &mut String, column: &Column) {
    output.push_str("{\"name\": ");
    push_json(output, column.name);
    output.push_str(", \"type\": ");
    push_json(output, type_name(column.data_type));
    output.push_str(", \"nullable\": ");
    output.push_str(&column.nullable.to_string());
    output.push_str(", \"class\": ");
    push_json(output, class_name(column.class));
    output.push_str(", \"unit\": ");
    push_json(output, column.unit);
    output.push_str(", \"values\": ");
    push_json_strings(output, column.values);
    output.push_str(", \"description\": ");
    push_json(output, column.doc);
    output.push('}');
}
fn push_view_column_json(output: &mut String, column: &ViewColumn) {
    output.push_str("{\"name\": ");
    push_json(output, column.name);
    output.push_str(", \"type\": ");
    push_json(output, type_name(column.data_type));
    output.push_str(", \"nullable\": ");
    output.push_str(&column.nullable.to_string());
    output.push('}');
}
fn push_table_json(output: &mut String, table: &Table, indent: usize) {
    let pad = " ".repeat(indent);
    output.push_str(&pad);
    output.push_str("{\"name\": ");
    push_json(output, table.name);
    output.push_str(", \"grain\": ");
    push_json(output, table.grain);
    output.push_str(", \"kind\": ");
    push_json(output, kind_name(table.kind));
    output.push_str(", \"sort_time\": ");
    match table.sort_time {
        Some(value) => push_json(output, value),
        None => output.push_str("null"),
    };
    if table.partition == PartitionKind::DerivedDt {
        output.push_str(", \"hive_partition_column\": \"dt\"");
    }
    if table.kind == Kind::OriginSnapshot {
        output.push_str(", \"storage_slice\": {\"machine\": \"machine_key\"");
        if let Some(column) = table.snapshot_date_column() {
            output.push_str(", \"utc_date_of\": ");
            push_json(output, column);
        }
        output.push('}');
    }
    output.push_str(", \"columns\": [");
    for (index, column) in table.columns.iter().enumerate() {
        if index > 0 {
            output.push_str(", ");
        }
        push_column_json(output, column);
    }
    output.push_str("]}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn reference_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/reference")
            .join(name)
    }

    fn checked_in(name: &str, expected: String) {
        let path = reference_path(name);
        if std::env::var_os("SEMON_REGENERATE_ASI_SCHEMA").is_some() {
            fs::write(&path, expected).unwrap();
            return;
        }
        let actual = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "could not read {}: {error}; regenerate with SEMON_REGENERATE_ASI_SCHEMA=1 cargo test -p semon-asi reference::tests::checked_in_reference_files",
                path.display()
            )
        });
        assert_eq!(
            actual,
            expected,
            "{} is stale; regenerate with SEMON_REGENERATE_ASI_SCHEMA=1 cargo test -p semon-asi reference::tests::checked_in_reference_files",
            path.display()
        );
    }

    #[test]
    fn checked_in_reference_files() {
        checked_in("asi-schema.json", json());
        checked_in("asi-schema.md", markdown());
    }

    #[test]
    fn every_table_view_and_function_is_rendered() {
        let json = serde_json::from_str::<serde_json::Value>(&json()).unwrap();
        let markdown = markdown();
        for table in crate::schema::TABLES {
            let rendered = json["tables"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"].as_str() == Some(table.name))
                .unwrap();
            let section = markdown
                .split(&format!("### `{}`", table.name))
                .nth(1)
                .unwrap()
                .split("\n### ")
                .next()
                .unwrap();
            for column in table.columns {
                assert!(
                    rendered["columns"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["name"].as_str() == Some(column.name)),
                    "JSON omits {}.{}",
                    table.name,
                    column.name
                );
                assert!(
                    section.contains(&format!("`{}`", column.name)),
                    "Markdown omits {}.{}",
                    table.name,
                    column.name
                );
            }
        }
        for view in SEMANTIC_VIEWS {
            let rendered = json["views"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"].as_str() == Some(view.name))
                .unwrap();
            let section = markdown
                .split(&format!("### `{}`", view.name))
                .nth(1)
                .unwrap()
                .split("\n### ")
                .next()
                .unwrap();
            for column in view.columns() {
                assert!(
                    rendered["columns"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["name"].as_str() == Some(column.name)),
                    "JSON omits {}.{}",
                    view.name,
                    column.name
                );
                assert!(
                    section.contains(&format!("`{}`", column.name)),
                    "Markdown omits {}.{}",
                    view.name,
                    column.name
                );
            }
        }
        let rendered = json["functions"].as_array().unwrap();
        for function in FUNCTIONS {
            assert!(
                rendered
                    .iter()
                    .any(|entry| entry.as_str() == Some(function)),
                "JSON omits {function}"
            );
            assert!(markdown.contains(&format!("- `{function}`")));
        }
    }

    #[test]
    fn table_lookup_is_exact() {
        assert_eq!(table("fact_step").unwrap().name, "fact_step");
        assert_eq!(
            table("fact_nothing").unwrap_err(),
            UnknownTable("fact_nothing".into())
        );
    }

    #[test]
    fn table_view_shapes_follow_their_tables() {
        for view in SEMANTIC_VIEWS {
            let columns = view.columns();
            match view.shape {
                ViewShape::Explicit(_) | ViewShape::RetiredTable(_) => (),
                ViewShape::TableProjection {
                    table,
                    columns: selected,
                } => assert_eq!(
                    columns.iter().map(|column| column.name).collect::<Vec<_>>(),
                    selected.to_vec(),
                    "{} no longer projects {} in order",
                    view.name,
                    table.name
                ),
                ViewShape::TableWithGenerated { table, .. } => {
                    assert_eq!(
                        columns[..table.columns.len()]
                            .iter()
                            .map(|column| column.name)
                            .collect::<Vec<_>>(),
                        table
                            .columns
                            .iter()
                            .map(|column| column.name)
                            .collect::<Vec<_>>(),
                        "{} no longer begins with {}",
                        view.name,
                        table.name
                    );
                    assert_eq!(columns[table.columns.len()].name, crate::schema::GEN_COLUMN);
                }
            }
        }
    }

    #[test]
    fn rendering_is_deterministic() {
        assert_eq!(json(), json());
        assert_eq!(markdown(), markdown());
    }
}
