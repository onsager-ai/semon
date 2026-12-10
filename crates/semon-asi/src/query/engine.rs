use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use duckdb::core::{LogicalTypeHandle, LogicalTypeId};
use duckdb::types::Value as SqlValue;
use duckdb::{Config, Connection, params_from_iter};
use serde_json::{Value, json};

use super::{Column, DATA_NOTICE, Failure, QueryResult, Request, ast};
use crate::reference::SEMANTIC_VIEWS;
use crate::schema::{ASI_SCHEMA_VERSION, PartitionKind, TABLES, Type};
use crate::store::{
    Manifest, PartitionManifest, all_files, checked_path, read_manifest, read_partition_live,
    read_partitions,
};

pub(super) const DUCKDB_MEMORY_LIMIT: &str = "512MiB";

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn snapshot(root: &Path) -> Result<Manifest, Failure> {
    // read_manifest performs exactly one file read and validates the schema.
    read_manifest(root)
        .map_err(|error| match error {
            crate::Error::Invalid(message) if message.contains("schema") => Failure::new(
                "schema_mismatch",
                "Analytics schema differs from engine",
                "asi_schema_version",
            ),
            _ => Failure::unavailable(),
        })?
        .ok_or_else(Failure::unavailable)
}

const HIVE_DT: &str = ", hive_partitioning=true, hive_types={'dt': VARCHAR}";

// These are the direct relations in the trusted view bodies. Registration
// follows the existing dependency order in SEMANTIC_VIEWS.
fn dependencies(name: &str) -> &'static [&'static str] {
    match name {
        "_asi_active_price" => &["dim_price"],
        "v_price_wide" => &["_asi_active_price"],
        "v_step_cost" => &["fact_step", "v_price_wide", "dim_price_override"],
        "v_turn_cost" => &["fact_turn", "v_price_wide"],
        "report_activity" => &["agg_session_activity", "agg_activity_daily", "dim_machine"],
        "report_activity_raw" => &["fact_step", "fact_turn", "dim_machine", "dim_session"],
        "task_usage_cost" => &["agg_task_usage", "v_price_wide"],
        "spend_usage_cost" => &[
            "v_turn_cost",
            "fact_step",
            "dim_price_override",
            "fact_turn",
            "dim_session",
            "dim_machine",
            "dim_t3_thread",
            "fact_t3_run",
        ],
        "spend_projected_usage_cost" => &[
            "agg_task_usage",
            "fact_turn",
            "v_price_wide",
            "fact_step",
            "dim_price_override",
            "dim_machine",
            "dim_t3_thread",
            "fact_t3_run",
        ],
        "v_usage_daily_cost" => &["agg_usage_daily", "v_price_wide"],
        "v_transcript_step_cost" => &["fact_antigravity_transcript_step", "v_price_wide"],
        "v_session_cost" => &["dim_session", "v_step_cost", "v_turn_cost"],
        "fact_session" => &[
            "dim_session",
            "fact_step",
            "v_session_cost",
            "_asi_active_price",
        ],
        "cost_by_day" => &["v_step_cost"],
        "step_failure" => &["fact_step", "fact_tool_call"],
        "lane_session" => &["dim_session"],
        "current_label" => &["fact_label"],
        _ => &[],
    }
}

fn required_views(mut views: BTreeSet<String>) -> BTreeSet<String> {
    let mut pending: Vec<_> = views.iter().cloned().collect();
    while let Some(name) = pending.pop() {
        if crate::schema::table(&name).is_some_and(|table| table.uses_live_map()) {
            views.insert("_asi_live".to_owned());
        }
        for &dependency in dependencies(&name) {
            if views.insert(dependency.to_owned()) {
                pending.push(dependency.to_owned());
            }
        }
    }
    views
}

fn paths<'a>(
    root: &Path,
    manifest: &'a Manifest,
    partitions: &'a BTreeMap<String, PartitionManifest>,
    required: &BTreeSet<String>,
) -> Result<HashMap<&'a str, String>, Failure> {
    let analytics = root.join("analytics");
    all_files(manifest, partitions)
        .filter(|file| required.contains(&file.table))
        .map(|file| file.path.as_str())
        .chain(
            manifest
                .partitions
                .values()
                .filter(|_| required.contains("_asi_live"))
                .map(|reference| reference.live_map.as_str()),
        )
        .map(|relative| {
            let path = checked_path(&analytics, relative)
                .map_err(|_| Failure::unavailable())?
                .canonicalize()
                .map_err(|_| Failure::unavailable())?;
            let text = path.to_str().ok_or_else(Failure::unavailable)?;
            Ok((relative, quote(text)))
        })
        .collect()
}

// Level-zero event files can contain only superseded generations. The live join
// would reject every row, but only after DuckDB had opened each file.
fn dead_spend_files<'a>(
    root: &Path,
    manifest: &Manifest,
    partitions: &'a BTreeMap<String, PartitionManifest>,
) -> Result<BTreeSet<&'a str>, Failure> {
    let analytics = root.join("analytics");
    let mut dead = BTreeSet::new();
    for (dt, partition) in partitions {
        let files = || {
            partition
                .files
                .iter()
                .filter(|file| file.level == 0 && file.table == "fact_step")
        };
        if files().nth(1).is_none() {
            continue;
        }
        let live = read_partition_live(
            &analytics,
            manifest.generation,
            dt,
            &manifest.partitions[dt],
        )
        .map_err(|_| Failure::unavailable())?;
        let gens: BTreeSet<u64> = live
            .values()
            .filter_map(|entry| entry.event_gen.map(|generation| generation as u64))
            .collect();
        dead.extend(files().filter_map(|file| {
            gens.range(file.min_row_gen..=file.max_row_gen)
                .next()
                .is_none()
                .then_some(file.path.as_str())
        }));
    }
    Ok(dead)
}

// The task rollup identifies the managed turns in scope. The raw turn view
// still supplies the distinction between selected and executed model IDs.
fn register_spend_turn_cost(
    db: &Connection,
    partitions: &BTreeMap<String, PartitionManifest>,
    files: &HashMap<&str, String>,
) -> Result<(), Failure> {
    let mut statement = db
        .prepare(
            "SELECT DISTINCT l.dt, l._gen FROM _asi_live l
             SEMI JOIN agg_task_usage u ON l.dt = u.dt AND l.session_uid = u.session_uid
                 AND u.is_turn AND u.harness_key = 'antigravity'
             WHERE l._gen IS NOT NULL",
        )
        .map_err(classify)?;
    let mut rows = statement.query([]).map_err(classify)?;
    let mut gens = BTreeMap::<String, BTreeSet<u64>>::new();
    while let Some(row) = rows.next().map_err(classify)? {
        let dt = row.get(0).map_err(classify)?;
        let generation = row.get(1).map_err(classify)?;
        gens.entry(dt).or_default().insert(generation);
    }

    let mut turns = Vec::new();
    for (dt, partition) in partitions {
        let Some(gens) = gens.get(dt) else {
            continue;
        };
        turns.extend(
            partition
                .files
                .iter()
                .filter(|file| {
                    file.table == "fact_turn"
                        && gens
                            .range(file.min_row_gen..=file.max_row_gen)
                            .next()
                            .is_some()
                })
                .map(|file| files[file.path.as_str()].as_str()),
        );
    }
    let source = if turns.is_empty() {
        "SELECT * FROM fact_turn WHERE false".to_owned()
    } else {
        format!(
            "SELECT f.* FROM read_parquet([{}]{HIVE_DT}) f
             JOIN _asi_live l ON f.dt = l.dt AND f.session_uid = l.session_uid AND f._gen = l._gen",
            turns.join(","),
        )
    };
    let sql =
        crate::read_pricing::V_TURN_COST_SQL.replace("FROM fact_turn t", "FROM _asi_spend_turn t");
    db.execute_batch(&format!(
        "CREATE VIEW _asi_spend_turn AS {source}; CREATE VIEW _asi_spend_turn_cost AS {sql};"
    ))
    .map_err(classify)
}

fn open(scratch: &Path, memory: &str) -> Result<Connection, Failure> {
    let config = Config::default()
        .enable_autoload_extension(false)
        .and_then(|c| c.threads(2))
        .and_then(|c| c.max_memory(memory))
        .and_then(|c| c.with("allow_community_extensions", "false"))
        .map_err(classify)?;
    let db = Connection::open_in_memory_with_flags(config).map_err(classify)?;
    db.execute_batch(&format!("SET storage_compatibility_version='latest'; SET threads=2; SET memory_limit={memory}; SET temp_directory={scratch}; SET max_temp_directory_size='1GiB'; SET autoinstall_known_extensions=false; SET autoload_known_extensions=false; SET allow_community_extensions=false; LOAD parquet; LOAD json;",
        memory=quote(memory), scratch=quote(scratch.to_str().ok_or_else(Failure::unavailable)?)))
        .map_err(classify)?;
    Ok(db)
}

fn register(
    db: &Connection,
    root: &Path,
    manifest: &Manifest,
    required: &BTreeSet<String>,
) -> Result<(), Failure> {
    let partitions = if required.contains("_asi_live") {
        read_partitions(root, manifest).map_err(|_| Failure::unavailable())?
    } else {
        BTreeMap::new()
    };
    let files = paths(root, manifest, &partitions, required)?;
    let projected_spend = required.contains("spend_projected_usage_cost");
    if projected_spend {
        // The projected spend report is CPU-budgeted and opens a small set of
        // files after pruning. One thread reduces CPU under the service quota.
        db.execute_batch("SET threads=1;").map_err(classify)?;
    }
    db.execute_batch(&format!(
        "SET allowed_paths=[{}];",
        files
            .values()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(",")
    ))
    .map_err(classify)?;
    if required.contains("_asi_live") {
        let live = if manifest.partitions.is_empty() {
            "SELECT NULL::VARCHAR AS session_uid, NULL::BIGINT AS _gen, NULL::BIGINT AS session_gen, NULL::VARCHAR AS event_sha256, NULL::VARCHAR AS dt WHERE false".to_owned()
        } else {
            let paths = manifest
                .partitions
                .values()
                .map(|reference| files[reference.live_map.as_str()].as_str())
                .collect::<Vec<_>>()
                .join(",");
            format!("SELECT * FROM read_parquet([{paths}]{HIVE_DT})")
        };
        db.execute_batch(&format!("CREATE VIEW _asi_live AS {live}"))
            .map_err(classify)?;
    }
    let dead_spend_files = if projected_spend {
        dead_spend_files(root, manifest, &partitions)?
    } else {
        BTreeSet::new()
    };
    let mut by_table: HashMap<&str, Vec<&str>> = HashMap::new();
    for file in all_files(manifest, &partitions) {
        if let Some(path) = files.get(file.path.as_str())
            && !dead_spend_files.contains(file.path.as_str())
        {
            by_table.entry(&file.table).or_default().push(path);
        }
    }
    for table in TABLES.iter().filter(|table| required.contains(table.name)) {
        let list = by_table.remove(table.name).unwrap_or_default();
        let source = if list.is_empty() {
            let columns = table
                .columns
                .iter()
                .map(|col| {
                    let ty = match col.data_type {
                        Type::Text => "VARCHAR",
                        Type::Integer => "BIGINT",
                        Type::Float => "DOUBLE",
                        Type::Boolean => "BOOLEAN",
                        Type::Timestamp => "TIMESTAMPTZ",
                        Type::IntegerList => "BIGINT[]",
                    };
                    format!("NULL::{ty} AS \"{}\"", col.name)
                })
                .chain(std::iter::once("NULL::BIGINT AS _gen".into()))
                .chain(
                    table
                        .is_partitioned()
                        .then_some("NULL::VARCHAR AS dt".into()),
                )
                .collect::<Vec<_>>()
                .join(",");
            format!("SELECT {columns} WHERE false")
        } else {
            let hive = if table.is_partitioned() {
                HIVE_DT
            } else if table.kind == crate::schema::Kind::OriginSnapshot {
                // Machine and date are storage keys. Keep the existing SQL columns
                // and scan every active file through the same Parquet relation.
                ", hive_partitioning=false"
            } else {
                ""
            };
            format!("SELECT * FROM read_parquet([{}]{hive})", list.join(","))
        };
        let query = match table.partition {
            PartitionKind::None | PartitionKind::DerivedDt => source,
            partition => {
                let generation = match partition {
                    PartitionKind::EventTime(_) => "_gen",
                    PartitionKind::SessionGrain(_) => "session_gen",
                    PartitionKind::None | PartitionKind::DerivedDt => unreachable!(),
                };
                // The live map is unique by (dt, session_uid). An inner join
                // preserves fact cardinality and lets DuckDB infer file filters
                // on both scans from the dt equality.
                format!(
                    "SELECT f.* FROM ({source}) f INNER JOIN _asi_live l ON f.dt=l.dt AND f.session_uid=l.session_uid AND f._gen=l.{generation}"
                )
            }
        };
        db.execute_batch(&format!("CREATE VIEW {} AS {query}", table.name))
            .map_err(classify)?;
    }
    if required.contains("_asi_active_price") {
        let active_price = manifest.active_price_version.as_deref().map_or_else(
            || "false".to_owned(),
            |version| format!("price_version = {}", quote(version)),
        );
        db.execute_batch(&format!(
            "CREATE VIEW _asi_active_price AS SELECT * FROM dim_price WHERE {active_price}"
        ))
        .map_err(classify)?;
    }
    for view in SEMANTIC_VIEWS
        .iter()
        .filter(|view| required.contains(view.name))
    {
        let sql = if view.name == "v_usage_daily_cost" {
            let days = manifest
                .rollup_days
                .iter()
                .filter(|(dt, day)| manifest.rollup_pricing_safe(dt, day))
                .map(|(dt, _)| quote(dt))
                .collect::<Vec<_>>()
                .join(",");
            let predicate = if days.is_empty() || !manifest.rollups_current() {
                "false".to_owned()
            } else {
                format!("dt IN ({days})")
            };
            format!("SELECT * FROM ({}) WHERE {predicate}", view.sql)
        } else {
            view.sql.to_owned()
        };
        db.execute_batch(&format!("CREATE VIEW {} AS {sql}", view.name))
            .map_err(classify)?;
    }
    if required.contains("report_activity") {
        db.execute_batch(super::REPORT_ACTIVITY_SQL)
            .map_err(classify)?;
    }
    if required.contains("report_activity_raw") {
        db.execute_batch(super::REPORT_ACTIVITY_RAW_SQL)
            .map_err(classify)?;
    }
    if required.contains("task_usage_cost") {
        db.execute_batch(&crate::read_pricing::task_usage_cost_macro())
            .map_err(classify)?;
    }
    if required.contains("spend_usage_cost") {
        db.execute_batch(&crate::read_pricing::spend_usage_cost_macro())
            .map_err(classify)?;
    }
    if projected_spend {
        register_spend_turn_cost(db, &partitions, &files)?;
        db.execute_batch(&crate::read_pricing::spend_projected_usage_cost_macro())
            .map_err(classify)?;
    }
    db.execute_batch("SET enable_external_access=false; SET lock_configuration=true;")
        .map_err(classify)?;
    Ok(())
}

#[cfg(test)]
fn all_views() -> BTreeSet<String> {
    required_views(
        TABLES
            .iter()
            .map(|table| table.name.to_owned())
            .chain(SEMANTIC_VIEWS.iter().map(|view| view.name.to_owned()))
            .chain(
                [
                    "report_activity",
                    "report_activity_raw",
                    "task_usage_cost",
                    "spend_usage_cost",
                    "spend_projected_usage_cost",
                ]
                .map(str::to_owned),
            )
            .collect(),
    )
}

#[cfg(test)]
pub(super) fn setup(
    root: &Path,
    manifest: &Manifest,
    scratch: &Path,
    memory: &str,
) -> Result<Connection, Failure> {
    let db = open(scratch, memory)?;
    register(&db, root, manifest, &all_views())?;
    Ok(db)
}

/// Cancellation is also active while parsing, binding and fetching. Dropping the
/// guard cancels the sleeper and joins before the connection is destroyed.
struct Watchdog {
    cancel: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Watchdog {
    fn start(db: &Connection, deadline: Instant) -> Self {
        let handle = db.interrupt_handle();
        let (cancel, receive) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            if receive
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_err()
            {
                handle.interrupt();
            }
        });
        Self {
            cancel,
            thread: Some(thread),
        }
    }
}
impl Drop for Watchdog {
    fn drop(&mut self) {
        let _ = self.cancel.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn execute(
    root: &Path,
    request: &Request,
    started: Instant,
) -> Result<QueryResult, Failure> {
    let manifest = snapshot(root)?;
    let scratch = tempfile::tempdir().map_err(|_| Failure::unavailable())?;
    let db = open(scratch.path(), DUCKDB_MEMORY_LIMIT)?;
    execute_query(&db, &manifest, request, started, || {
        let views = required_views(ast::check(&db, &request.query)?);
        register(&db, root, &manifest, &views)
    })
}

#[cfg(unix)]
pub(super) struct WarmEngine {
    db: Connection,
    snapshot: Option<(std::path::PathBuf, Manifest)>,
    views: BTreeSet<String>,
}

#[cfg(unix)]
impl WarmEngine {
    pub(super) fn new(scratch: &Path) -> Result<Self, Failure> {
        Ok(Self {
            db: open(scratch, DUCKDB_MEMORY_LIMIT)?,
            snapshot: None,
            views: BTreeSet::new(),
        })
    }

    pub(super) fn prepare<'a>(
        &mut self,
        root: &Path,
        scratch: &Path,
        queries: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), Failure> {
        let manifest = snapshot(root)?;
        let mut views = BTreeSet::new();
        for sql in queries {
            views.extend(ast::check(&self.db, sql)?);
        }
        let required = required_views(views);
        let same_snapshot = self
            .snapshot
            .as_ref()
            .is_some_and(|(path, previous)| path.as_path() == root && previous == &manifest);
        if !same_snapshot || !required.is_subset(&self.views) {
            // The allowed path list is part of DuckDB's locked configuration.
            // Replace the connection before granting access to a new file set.
            if let Some((path, _)) = &self.snapshot {
                self.db = open(scratch, DUCKDB_MEMORY_LIMIT)?;
                if path.as_path() != root {
                    self.views.clear();
                }
            }
            self.views.extend(required);
            register(&self.db, root, &manifest, &self.views)?;
            self.snapshot = Some((root.to_owned(), manifest));
        }
        Ok(())
    }

    pub(super) fn execute(
        &mut self,
        root: &Path,
        scratch: &Path,
        request: &Request,
        started: Instant,
    ) -> Result<QueryResult, Failure> {
        self.prepare(root, scratch, [request.query.as_str()])?;
        execute_query(
            &self.db,
            &self.snapshot.as_ref().unwrap().1,
            request,
            started,
            || Ok(()),
        )
    }
}

#[doc(hidden)]
pub fn execute_snapshot(
    db: &Connection,
    manifest: &Manifest,
    request: &Request,
    started: Instant,
) -> Result<QueryResult, Failure> {
    execute_query(db, manifest, request, started, || {
        ast::check(db, &request.query).map(|_| ())
    })
}

fn execute_query(
    db: &Connection,
    manifest: &Manifest,
    request: &Request,
    started: Instant,
    prepare: impl FnOnce() -> Result<(), Failure>,
) -> Result<QueryResult, Failure> {
    let deadline = started + Duration::from_millis(request.timeout_ms);
    if Instant::now() >= deadline {
        return Err(Failure::timeout());
    }
    let _watchdog = Watchdog::start(db, deadline);
    let result = (|| {
        prepare()?;
        let params = request
            .params
            .iter()
            .map(|v| match v {
                Value::Null => duckdb::types::Value::Null,
                Value::String(s) => duckdb::types::Value::Text(s.clone()),
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        duckdb::types::Value::BigInt(i)
                    } else if let Some(u) = n.as_u64() {
                        duckdb::types::Value::UBigInt(u)
                    } else {
                        duckdb::types::Value::Double(n.as_f64().unwrap())
                    }
                }
                _ => unreachable!("validated request"),
            })
            .collect::<Vec<_>>();
        let mut statement = db.prepare(&request.query).map_err(classify)?;
        // Start streaming, then use the fallible row cursor over that same
        // executed result. Arrow's cursor has no cleanup/reset behavior.
        {
            let _stream = statement
                .stream_arrow(params_from_iter(&params))
                .map_err(classify)?;
        }
        let columns = statement
            .column_names()
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                Ok(Column {
                    name,
                    data_type: type_name(
                        &statement.column_logical_type(i),
                        &statement.column_type(i),
                    )?,
                })
            })
            .collect::<Result<Vec<_>, Failure>>()?;
        let mut result = QueryResult {
            asi_schema_version: ASI_SCHEMA_VERSION,
            snapshot: manifest.generation.to_string(),
            columns,
            rows: Vec::new(),
            row_count: 0,
            truncated: false,
            elapsed_ms: 0,
            data_notice: DATA_NOTICE.into(),
        };
        let overhead = serde_json::to_vec(&result)
            .map_err(|_| Failure::resource())?
            .len()
            + 40;
        if overhead > request.max_bytes {
            return Err(Failure::resource());
        }
        let mut bytes = overhead;
        if (0..result.columns.len()).any(|i| has_blob(&statement.column_logical_type(i))) {
            return Err(Failure::new(
                "unsupported_value",
                "Blob results are unsupported",
                "BLOB",
            ));
        }
        let mut cursor = statement.raw_query();
        while let Some(row) = cursor.next().map_err(classify)? {
            if Instant::now() >= deadline {
                return Err(Failure::timeout());
            }
            if result.rows.len() == request.limit {
                result.truncated = true;
                break;
            }
            let values = (0..result.columns.len())
                .map(|i| {
                    cell(
                        row.get::<_, SqlValue>(i).map_err(classify)?,
                        &statement.column_logical_type(i),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let row_bytes = serde_json::to_vec(&values)
                .map_err(|_| Failure::resource())?
                .len()
                + 1;
            if bytes + row_bytes > request.max_bytes {
                result.truncated = true;
                break;
            }
            bytes += row_bytes;
            result.rows.push(values);
        }
        result.row_count = result.rows.len();
        result.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(result)
    })();
    if Instant::now() >= deadline {
        return Err(Failure::timeout());
    }
    result
}

fn type_name(
    ty: &LogicalTypeHandle,
    arrow: &arrow::datatypes::DataType,
) -> Result<String, Failure> {
    let child = |i| type_name(&ty.child(i), child_arrow(arrow, i)?);
    let name = match ty.id() {
        LogicalTypeId::Decimal => format!("DECIMAL({},{})", ty.decimal_width(), ty.decimal_scale()),
        LogicalTypeId::List => format!("{}[]", child(0)?),
        LogicalTypeId::Struct | LogicalTypeId::Union => {
            let kind = if ty.id() == LogicalTypeId::Struct {
                "STRUCT"
            } else {
                "UNION"
            };
            let fields = (0..ty.num_children())
                .map(|i| {
                    Ok(format!(
                        "\"{}\" {}",
                        ty.child_name(i).replace('"', "\"\""),
                        child(i)?
                    ))
                })
                .collect::<Result<Vec<_>, Failure>>()?;
            format!("{kind}({})", fields.join(", "))
        }
        LogicalTypeId::Map => format!("MAP({}, {})", child(0)?, child(1)?),
        LogicalTypeId::Array => match arrow {
            arrow::datatypes::DataType::FixedSizeList(_, length) => {
                format!("{}[{length}]", child(0)?)
            }
            _ => return Err(Failure::resource()),
        },
        LogicalTypeId::TimestampS => "TIMESTAMP_S".into(),
        LogicalTypeId::TimestampMs => "TIMESTAMP_MS".into(),
        LogicalTypeId::TimestampNs => "TIMESTAMP_NS".into(),
        LogicalTypeId::TimestampTZ => "TIMESTAMP WITH TIME ZONE".into(),
        LogicalTypeId::TimeTZ => "TIME WITH TIME ZONE".into(),
        LogicalTypeId::TimeNs => "TIME_NS".into(),
        LogicalTypeId::SqlNull => "NULL".into(),
        id => format!("{id:?}").to_ascii_uppercase(),
    };
    Ok(ty.get_alias().filter(|s| !s.is_empty()).unwrap_or(name))
}

fn child_arrow(
    ty: &arrow::datatypes::DataType,
    i: usize,
) -> Result<&arrow::datatypes::DataType, Failure> {
    use arrow::datatypes::DataType;
    match ty {
        DataType::List(f) | DataType::LargeList(f) | DataType::FixedSizeList(f, _) => {
            Ok(f.data_type())
        }
        DataType::Struct(fields) => fields
            .get(i)
            .map(|f| f.data_type())
            .ok_or_else(Failure::resource),
        DataType::Union(fields, _) => fields
            .iter()
            .nth(i)
            .map(|(_, f)| f.data_type())
            .ok_or_else(Failure::resource),
        DataType::Map(f, _) => child_arrow(f.data_type(), i),
        _ => Err(Failure::resource()),
    }
}

fn has_blob(ty: &LogicalTypeHandle) -> bool {
    matches!(ty.id(), LogicalTypeId::Blob | LogicalTypeId::Geometry)
        || (0..ty.num_children()).any(|i| has_blob(&ty.child(i)))
}

fn signed(n: i128) -> Value {
    if (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&n) {
        json!(n as i64)
    } else {
        json!(n.to_string())
    }
}

fn unsigned(n: u128) -> Value {
    if n <= 9_007_199_254_740_991 {
        json!(n as u64)
    } else {
        json!(n.to_string())
    }
}

fn cell(value: SqlValue, ty: &LogicalTypeHandle) -> Result<Value, Failure> {
    // duckdb-rs loses child UHUGEINT metadata in containers; reinterpret the
    // decoded signed bits using the logical child type rather than corrupting it.
    if ty.id() == LogicalTypeId::UHugeint
        && let SqlValue::HugeInt(v) = &value
    {
        return Ok(unsigned(*v as u128));
    }
    Ok(match value {
        SqlValue::Null => Value::Null,
        SqlValue::Boolean(v) => json!(v),
        SqlValue::TinyInt(v) => signed(v.into()),
        SqlValue::SmallInt(v) => signed(v.into()),
        SqlValue::Int(v) => signed(v.into()),
        SqlValue::BigInt(v) => signed(v.into()),
        SqlValue::HugeInt(v) => signed(v),
        SqlValue::UTinyInt(v) => unsigned(v.into()),
        SqlValue::USmallInt(v) => unsigned(v.into()),
        SqlValue::UInt(v) => unsigned(v.into()),
        SqlValue::UBigInt(v) => unsigned(v.into()),
        SqlValue::UHugeInt(v) => unsigned(v),
        SqlValue::Float(v) => {
            if v.is_finite() {
                json!(v)
            } else {
                json!(v.to_string())
            }
        }
        SqlValue::Double(v) => {
            if v.is_finite() {
                json!(v)
            } else {
                json!(v.to_string())
            }
        }
        SqlValue::Text(v) | SqlValue::Enum(v) => json!(v),
        SqlValue::Decimal(v) => json!(v.to_string()),
        SqlValue::Blob(_) | SqlValue::Geometry(_) => {
            return Err(Failure::new(
                "unsupported_value",
                "Blob results are unsupported",
                "BLOB",
            ));
        }
        SqlValue::List(items) | SqlValue::Array(items) => {
            let child = ty.child(0);
            Value::Array(
                items
                    .into_iter()
                    .map(|v| cell(v, &child))
                    .collect::<Result<_, _>>()?,
            )
        }
        SqlValue::Struct(fields) => Value::Object(
            fields
                .iter()
                .enumerate()
                .map(|(i, (name, v))| Ok((name.clone(), cell(v.clone(), &ty.child(i))?)))
                .collect::<Result<_, Failure>>()?,
        ),
        SqlValue::Map(entries) => Value::Array(
            entries
                .iter()
                .map(|(key, v)| {
                    Ok(json!([
                        cell(key.clone(), &ty.child(0))?,
                        cell(v.clone(), &ty.child(1))?
                    ]))
                })
                .collect::<Result<_, Failure>>()?,
        ),
        // The wrapper drops the active union tag, so exact typed serialization
        // cannot be recovered. Union construction is absent from the allowlist.
        SqlValue::Union(_) => {
            return Err(Failure::new(
                "unsupported_value",
                "Union result unsupported",
                "UNION",
            ));
        }
        SqlValue::Date32(v) => json!(v.to_string()),
        SqlValue::Timestamp(_, v) | SqlValue::Time64(_, v) => json!(v.to_string()),
        SqlValue::Interval {
            months,
            days,
            nanos,
        } => json!({"months":months,"days":days,"nanos":nanos.to_string()}),
        _ => {
            return Err(Failure::new(
                "unsupported_value",
                "Unsupported DuckDB value",
                "value type",
            ));
        }
    })
}

fn classify(error: duckdb::Error) -> Failure {
    let message = error.to_string().to_ascii_lowercase();
    if [
        "out of memory",
        "memory limit",
        "failed to allocate",
        "temp_directory",
        "maximum temporary directory",
    ]
    .iter()
    .any(|s| message.contains(s))
    {
        Failure::resource()
    } else if message.contains("interrupt") {
        Failure::timeout()
    } else {
        Failure::new(
            "sql_syntax",
            "Query could not be bound or executed",
            "query",
        )
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn warm_engine_reuses_connection_then_refreshes_published_views() {
        use crate::store::Store;
        use crate::testutil::{TestClock, update};

        let root = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_clock(root.path(), TestClock::new(0)).unwrap();
        store
            .publish(&update(&[("m1/claude/a", 2)], "first", 0))
            .unwrap();
        let mut engine = WarmEngine::new(scratch.path()).unwrap();
        let request = Request::new("SELECT COUNT(*) FROM fact_step");
        engine
            .prepare(root.path(), scratch.path(), [request.query.as_str()])
            .unwrap();
        engine
            .db
            .execute_batch("CREATE TEMP TABLE test_connection (id BIGINT)")
            .unwrap();
        let first = engine
            .execute(root.path(), scratch.path(), &request, Instant::now())
            .unwrap();
        assert_eq!(first.rows, vec![vec![json!(2)]]);
        assert!(engine.db.prepare("SELECT * FROM test_connection").is_ok());

        store
            .publish(&update(&[("m1/claude/a", 3)], "second", 0))
            .unwrap();
        let refreshed = engine
            .execute(root.path(), scratch.path(), &request, Instant::now())
            .unwrap();
        assert_ne!(first.snapshot, refreshed.snapshot);
        assert_eq!(refreshed.rows, vec![vec![json!(3)]]);
        assert!(engine.db.prepare("SELECT * FROM test_connection").is_err());
    }

    #[test]
    fn registers_only_the_query_dependency_closure() {
        let root = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let manifest = Manifest::empty();
        for (sql, expected) in [
            ("SELECT 1", &[][..]),
            (
                "SELECT * FROM \"DIM_T3_THREAD\" CROSS JOIN fact_t3_run CROSS JOIN fact_t3_wait CROSS JOIN dim_t3_source",
                &[
                    "dim_t3_thread",
                    "dim_t3_source",
                    "fact_t3_run",
                    "fact_t3_wait",
                ][..],
            ),
            (
                "SELECT * FROM v_step_cost",
                &[
                    "_asi_live",
                    "_asi_active_price",
                    "dim_price",
                    "dim_price_override",
                    "fact_step",
                    "v_price_wide",
                    "v_step_cost",
                ],
            ),
            (
                "SELECT * FROM v_turn_cost",
                &[
                    "_asi_live",
                    "_asi_active_price",
                    "dim_price",
                    "fact_turn",
                    "v_price_wide",
                    "v_turn_cost",
                ],
            ),
            (
                "SELECT * FROM fact_session",
                &[
                    "_asi_live",
                    "_asi_active_price",
                    "dim_price",
                    "dim_price_override",
                    "dim_session",
                    "fact_session",
                    "fact_step",
                    "fact_turn",
                    "v_price_wide",
                    "v_session_cost",
                    "v_step_cost",
                    "v_turn_cost",
                ],
            ),
            (
                "WITH fact_step AS (SELECT * FROM fact_t3_run), v_turn_cost AS (SELECT * FROM fact_step) SELECT * FROM v_turn_cost",
                &["fact_t3_run"],
            ),
            (
                "WITH fact_step AS (SELECT count(*) AS n FROM fact_step) SELECT n FROM fact_step",
                &["_asi_live", "fact_step"],
            ),
            (
                "SELECT (WITH fact_t3_run AS (SELECT 1 AS n) SELECT n FROM fact_t3_run), (SELECT count(*) FROM fact_t3_run)",
                &["fact_t3_run"],
            ),
        ] {
            let db = open(scratch.path(), DUCKDB_MEMORY_LIMIT).unwrap();
            let required = required_views(ast::check(&db, sql).unwrap());
            let expected: BTreeSet<_> = expected.iter().map(|name| (*name).to_owned()).collect();
            assert_eq!(required, expected, "{sql}");
            register(&db, root.path(), &manifest, &required).unwrap();
            drop(db.prepare(sql).unwrap());
            let registered: BTreeSet<String> = db
                .prepare("SELECT view_name FROM duckdb_views() WHERE NOT internal")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(registered, expected, "{sql}");
        }
    }

    #[test]
    fn curated_report_dependencies_exclude_native_facts_and_custody() {
        let root = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        for spend in [true, false] {
            let db = open(scratch.path(), DUCKDB_MEMORY_LIMIT).unwrap();
            let mut sql = String::from("SELECT 1 FROM task_usage_cost('1970-01-01', '1970-01-01', 0, 0, list_value('1970-01-01'))
                 CROSS JOIN report_activity(0, '{}', '1970-01-01')
                 CROSS JOIN fact_t3_run CROSS JOIN dim_t3_source");
            if spend {
                sql.push_str(" CROSS JOIN v_usage_daily_cost CROSS JOIN dim_t3_thread");
            }
            let required = required_views(ast::check(&db, &sql).unwrap());
            for forbidden in [
                "fact_step",
                "fact_turn",
                "dim_session",
                "_asi_live",
                "dim_price_override",
            ] {
                assert!(!required.contains(forbidden));
            }
            assert!(required.contains("agg_task_usage"));
            assert!(required.contains("agg_session_activity"));
            assert!(required.contains("agg_activity_daily"));
            assert!(required.contains("dim_machine"));
            register(&db, root.path(), &Manifest::empty(), &required).unwrap();
            drop(db.prepare(&sql).unwrap());
        }
    }

    #[test]
    fn every_semantic_view_binds_with_its_query_dependency_closure() {
        let root = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        for view in SEMANTIC_VIEWS {
            let db = open(scratch.path(), DUCKDB_MEMORY_LIMIT).unwrap();
            let sql = format!("SELECT * FROM {}", view.name);
            let required = required_views(ast::check(&db, &sql).unwrap());
            register(&db, root.path(), &Manifest::empty(), &required).unwrap();
            db.prepare(&sql)
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    }

    #[test]
    fn local_provenance_is_neither_queryable_nor_an_allowed_file() {
        let directory = tempfile::tempdir().unwrap();
        let mut store =
            crate::Store::open_with_clock(directory.path(), crate::testutil::TestClock::new(0))
                .unwrap();
        store
            .publish(&crate::testutil::update(&[("origin/claude/a", 1)], "a", 0))
            .unwrap();
        let partitions = read_partitions(directory.path(), store.manifest()).unwrap();
        assert!(
            !paths(
                directory.path(),
                store.manifest(),
                &partitions,
                &all_views()
            )
            .unwrap()
            .keys()
            .any(|path| path.starts_with("provenance/"))
        );
        assert!(!TABLES.iter().any(|table| table.name == "provenance"));
        let scratch = tempfile::tempdir().unwrap();
        let db = setup(
            directory.path(),
            store.manifest(),
            scratch.path(),
            DUCKDB_MEMORY_LIMIT,
        )
        .unwrap();
        for sql in [
            "SELECT * FROM provenance",
            "SELECT * FROM read_parquet('analytics/provenance/dt=1970-01-01/g1.parquet')",
        ] {
            let failure =
                execute_snapshot(&db, store.manifest(), &Request::new(sql), Instant::now())
                    .unwrap_err();
            assert_eq!(failure.error.code, "not_allowed");
        }
    }
}
