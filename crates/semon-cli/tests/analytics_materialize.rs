//! Explicit analytics publication over synthetic native homes only.

#[path = "../../../tests/support/native_home_cli.rs"]
mod fixture;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Output, Stdio},
};

fn materialize(home: &fixture::Fixture) -> Output {
    materialize_with(home, &[])
}

fn materialize_with(home: &fixture::Fixture, arguments: &[&str]) -> Output {
    home.command(env!("CARGO_BIN_EXE_semon"))
        .args(["analytics", "materialize", "--all", "--proc-root"])
        .arg(home.root.join("empty-proc"))
        .arg("--cache")
        .arg(home.root.join("state/index.json"))
        .args(arguments)
        .output()
        .unwrap()
}

const OWNER_MACHINE: &str = "machine-aaaaaaaaaaaaaaaa";
const HOST_MACHINE: &str = "machine-bbbbbbbbbbbbbbbb";
const LOCAL_MIRROR: &str = "machine-cccccccccccccccc";

fn write_registry(home: &fixture::Fixture, owner: &str) {
    use serde_json::json;

    home.write(
        "received/enrollment/registry.json",
        json!({
            "format": semon_sessions::received_registry::RECEIVER_FORMAT,
            "machines": [
                {"id":OWNER_MACHINE, "directory":OWNER_MACHINE, "owner_name":owner},
                {"id":HOST_MACHINE, "directory":HOST_MACHINE, "owner_name":null},
                {"id":LOCAL_MIRROR, "directory":LOCAL_MIRROR, "owner_name":"Renamed local mirror"}
            ]
        })
        .to_string()
        .as_bytes(),
    );
}

fn receiver_fixture() -> fixture::Fixture {
    let home = fixture::Fixture::new();
    home.write("empty-proc/sys/kernel/hostname", b"fixture-local\n");
    write_registry(&home, "Named remote");
    let claude = "projects/fixture/00000000-0000-4000-8000-000000000001.jsonl";
    let codex = "sessions/2026/10/03/rollout-2026-10-03T07-49-53-00000000-0000-4000-8000-000000000002.jsonl";
    for (id, hostname, log, bytes) in [
        (
            OWNER_MACHINE,
            "owner-host",
            format!("claude/{claude}"),
            fs::read(home.claude.join(claude)).unwrap(),
        ),
        (
            HOST_MACHINE,
            "remote-host",
            format!("codex/{codex}"),
            fs::read(home.codex.join(codex)).unwrap(),
        ),
        (
            LOCAL_MIRROR,
            "fixture-local",
            format!("claude/{claude}"),
            fs::read(home.claude.join(claude)).unwrap(),
        ),
    ] {
        home.write(&format!("received/machines/{id}/{log}"), &bytes);
        home.write(
            &format!("received/machines/{id}/facts.json"),
            &serde_json::to_vec(&semon_sessions::Facts {
                version: semon_sessions::FACTS_VERSION,
                hostname: hostname.into(),
                ..Default::default()
            })
            .unwrap(),
        );
    }
    home
}

fn receiver_snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            entries.extend(receiver_snapshot(&path));
            entries.insert(path, None);
        } else {
            entries.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    entries
}

fn assert_success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn multi_machine_materialize_preserves_receiver_and_local_totals() {
    use std::os::unix::fs::PermissionsExt;

    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let receiver = home.root.join("received");
    assert_success(materialize(&home));
    let local = semon_sessions::read_analytics_namespace(&home.root.join("state"))
        .unwrap()
        .unwrap();
    let before = live_rows(&store);
    let receiver_before = receiver_snapshot(&receiver);
    for (path, content) in &receiver_before {
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if content.is_none() { 0o555 } else { 0o444 }),
        )
        .unwrap();
    }
    fs::set_permissions(&receiver, fs::Permissions::from_mode(0o555)).unwrap();

    let output = materialize_with(&home, &["--machines", "received"]);
    fs::set_permissions(&receiver, fs::Permissions::from_mode(0o755)).unwrap();
    // Restore directory permissions for registry edits and fixture cleanup.
    // Leave file modes alone: chmod changes ctime, which the native ledger
    // tracks to detect rewrites even when mtime and size are unchanged.
    for (path, content) in &receiver_before {
        if content.is_none() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("skipping received machine {LOCAL_MIRROR}")),
        "{stderr}"
    );
    assert_success(output);
    let rows = live_rows(&store);
    let remote_owner = semon_sessions::read_analytics_namespace(
        &store.join("received-indexes").join(OWNER_MACHINE),
    )
    .unwrap()
    .unwrap();
    let remote_host = semon_sessions::read_analytics_namespace(
        &store.join("received-indexes").join(HOST_MACHINE),
    )
    .unwrap()
    .unwrap();
    assert!(!store.join("received-indexes").join(LOCAL_MIRROR).exists());
    let mut expected = vec![
        vec![local.clone(), "fixture-local".into()],
        vec![remote_owner.clone(), "Named remote".into()],
        vec![remote_host.clone(), "remote-host".into()],
    ];
    expected.sort();
    assert_eq!(rows["dim_machine"], expected);
    assert_eq!(live_session_rows(&store).len(), 4);
    for table in ["fact_session", "fact_step"] {
        let schema = semon_asi::schema::table(table).unwrap();
        let uid = schema
            .columns
            .iter()
            .position(|column| column.name == "session_uid")
            .unwrap();
        let local_after: Vec<_> = rows[table]
            .iter()
            .filter(|row| row[uid].starts_with(&format!("{local}/")))
            .cloned()
            .collect();
        assert_eq!(local_after, before[table], "{table} local rows");
    }

    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(manifest.origin_incarnations.len(), 3);
    assert!(
        manifest
            .origin_incarnations
            .values()
            .all(|id| id.starts_with("producer-"))
    );
    let prior_live = semon_asi::read_live_map(&store, &manifest).unwrap();
    assert_success(materialize_with(&home, &["--machines", "received"]));
    assert_eq!(live_rows(&store), rows);
    let unchanged = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(unchanged.generation, manifest.generation);
    assert_eq!(unchanged.origin_incarnations, manifest.origin_incarnations);
    assert_eq!(
        semon_asi::read_live_map(&store, &unchanged).unwrap(),
        prior_live
    );
    assert_eq!(receiver_snapshot(&receiver), receiver_before);

    // Registry name changes update the dimension without rewriting session facts.
    fs::set_permissions(
        receiver.join("enrollment/registry.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    write_registry(&home, "Renamed remote");
    assert_success(materialize_with(&home, &["--machines", "received"]));
    let renamed = live_rows(&store);
    assert_eq!(renamed["dim_machine"].len(), 3);
    assert!(renamed["dim_machine"].contains(&vec![remote_owner, "Renamed remote".into()]));
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(
        semon_asi::read_live_map(&store, &manifest).unwrap(),
        prior_live
    );
}

#[test]
fn received_only_skips_exclusions_without_opening_local_index() {
    let home = receiver_fixture();
    home.write("state/index.sqlite3", b"local index must not be opened");
    let result = materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--exclude-machine",
            OWNER_MACHINE,
            "--exclude-machine",
            "remote-host",
        ],
    );
    assert_success(result);
    let store = home.root.join("state/analytics-store");
    assert_eq!(live_session_rows(&store).len(), 1);
    let rows = live_rows(&store);
    assert_eq!(rows["dim_machine"].len(), 1);
    assert_eq!(rows["dim_machine"][0][1], "Renamed local mirror");
    assert_success(materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--exclude-machine",
            "Named remote",
            "--exclude-machine",
            HOST_MACHINE,
        ],
    ));
    assert_eq!(live_rows(&store), rows);
    assert!(!home.root.join("state/analytics-namespace").exists());
    assert_eq!(
        fs::read(home.root.join("state/index.sqlite3")).unwrap(),
        b"local index must not be opened"
    );
    fs::remove_file(home.root.join("state/index.sqlite3")).unwrap();
    let result = materialize_with(&home, &["--machines", "received"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("already has a different origin"));
    assert!(!home.root.join("state/index.sqlite3").exists());
    assert_eq!(live_rows(&store), rows);
}

#[test]
fn multi_machine_batch_limit_is_shared_and_resumable() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let options = [
        "--machines",
        "received",
        "--max-batches",
        "1",
        "--batch-sessions",
        "1",
        "--batch-steps",
        "1",
    ];
    for count in 1..=4 {
        let stdout = assert_success(materialize_with(&home, &options));
        assert!(
            stdout.contains(if count < 4 {
                "more_work=true"
            } else {
                "more_work=false"
            }),
            "{stdout}"
        );
        assert_eq!(live_session_rows(&store).len(), count);
    }
    let stdout = assert_success(materialize_with(&home, &options));
    assert!(stdout.contains("more_work=false"), "{stdout}");
}

#[test]
fn machines_refuses_cache_inside_the_receiver() {
    let home = receiver_fixture();
    let receiver = home.root.join("received");
    let before = receiver_snapshot(&receiver);
    let output = materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--cache",
            "received/new/index.json",
        ],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must be outside --machines DIR"));
    assert_eq!(receiver_snapshot(&receiver), before);
}

// Compare every live fact and dimension, allowing physical generations and row
// order to differ between a one-shot read and several bounded publications.
fn live_rows(root: &Path) -> BTreeMap<String, Vec<Vec<String>>> {
    use arrow::{
        array::{Int64Array, StringArray},
        compute::cast,
        datatypes::DataType,
    };
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let manifest = semon_asi::read_manifest(root).unwrap().unwrap();
    let live = semon_asi::read_live_map(root, &manifest).unwrap();
    let mut result = BTreeMap::new();
    for table in semon_asi::schema::TABLES {
        let mut rows = Vec::new();
        for entry in manifest.files_of(table.name) {
            let file = fs::File::open(root.join("analytics").join(&entry.path)).unwrap();
            for batch in ParquetRecordBatchReaderBuilder::try_new(file)
                .unwrap()
                .build()
                .unwrap()
            {
                let batch = batch.unwrap();
                for row in 0..batch.num_rows() {
                    if table.kind == semon_asi::schema::Kind::Session {
                        let uids = batch
                            .column_by_name("session_uid")
                            .unwrap()
                            .as_any()
                            .downcast_ref::<StringArray>()
                            .unwrap();
                        let generations = batch
                            .column_by_name("_gen")
                            .unwrap()
                            .as_any()
                            .downcast_ref::<Int64Array>()
                            .unwrap();
                        if live.get(uids.value(row)) != Some(&generations.value(row)) {
                            continue;
                        }
                    }
                    rows.push(
                        batch
                            .schema()
                            .fields()
                            .iter()
                            .zip(batch.columns())
                            .filter(|(field, _)| field.name() != "_gen")
                            .map(|(_, array)| {
                                let values = match array.data_type() {
                                    DataType::Timestamp(..) => {
                                        cast(array, &DataType::Int64).unwrap()
                                    }
                                    _ => array.clone(),
                                };
                                arrow::util::display::array_value_to_string(values.as_ref(), row)
                                    .unwrap()
                            })
                            .collect(),
                    );
                }
            }
        }
        rows.sort();
        result.insert(table.name.to_owned(), rows);
    }
    result
}

// Read the published live view, excluding its physical generation column.
fn live_session_rows(root: &Path) -> BTreeMap<String, Vec<String>> {
    use arrow::{
        array::{Int64Array, StringArray},
        compute::cast,
        datatypes::DataType,
    };
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let manifest = semon_asi::read_manifest(root).unwrap().unwrap();
    let live = semon_asi::read_live_map(root, &manifest).unwrap();
    let mut rows = BTreeMap::new();
    for entry in manifest.files_of("fact_session") {
        let file = fs::File::open(root.join("analytics").join(&entry.path)).unwrap();
        for batch in ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .build()
            .unwrap()
        {
            let batch = batch.unwrap();
            let uids = batch
                .column_by_name("session_uid")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let generations = batch
                .column_by_name("_gen")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            for row in 0..batch.num_rows() {
                if live.get(uids.value(row)) != Some(&generations.value(row)) {
                    continue;
                }
                let values = batch
                    .schema()
                    .fields()
                    .iter()
                    .zip(batch.columns())
                    .filter(|(field, _)| field.name() != "_gen")
                    .map(|(_, array)| {
                        // Named timestamp zones need chrono-tz to render. Compare
                        // the recorded integer values instead.
                        let values = match array.data_type() {
                            DataType::Timestamp(..) => cast(array, &DataType::Int64).unwrap(),
                            _ => array.clone(),
                        };
                        arrow::util::display::array_value_to_string(values.as_ref(), row).unwrap()
                    })
                    .collect();
                assert!(rows.insert(uids.value(row).to_owned(), values).is_none());
            }
        }
    }
    rows
}

#[test]
fn materialize_admits_copilot_without_inventing_steps_or_fresh_usage() {
    use semon_asi::schema::FACT_SESSION;
    use serde_json::json;
    use std::io::Write;

    let home = fixture::Fixture::new();
    let id = "00000000-0000-4000-8000-000000000003";
    let relative = format!("empty-home/.copilot/session-state/{id}/events.jsonl");
    let path = home.root.join(&relative);
    let start = json!({
        "type":"session.start", "id":"copilot-start", "timestamp":"2026-10-03T08:00:00Z",
        "data":{"sessionId":id, "version":1, "copilotVersion":"1.0.91",
            "selectedModel":"gpt-test"}
    });
    home.write(&relative, format!("{start}\n").as_bytes());

    let expected = |coverage: &str| {
        let output = materialize(&home);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows = live_rows(&home.root.join("state/analytics-store"));
        let column = |name| {
            FACT_SESSION
                .columns
                .iter()
                .position(|column| column.name == name)
                .unwrap()
        };
        let suffix = format!("/copilot/{id}");
        let copilot: Vec<_> = rows["fact_session"]
            .iter()
            .filter(|row| row[column("session_uid")].ends_with(&suffix))
            .collect();
        assert_eq!(copilot.len(), 1);
        let row = copilot[0];
        assert_eq!(row[column("step_count")], "0");
        assert_eq!(row[column("step_coverage")], "none");
        assert_eq!(row[column("usage_coverage")], coverage);
        assert_eq!(row[column("source_status")], "complete");
        for name in [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_write_5m_tokens",
            "cache_write_1h_tokens",
            "reasoning_tokens",
            "web_search_requests",
            "usd_est",
            "reported_usd",
            "model_ms",
        ] {
            assert!(row[column(name)].is_empty(), "{name} must be null");
        }
        for table in ["fact_step", "fact_turn", "fact_tool_call"] {
            assert!(
                rows[table]
                    .iter()
                    .flatten()
                    .all(|cell| !cell.contains(&suffix))
            );
        }
    };
    let append = |id: &str, usage: serde_json::Value| {
        let event = json!({
            "type":"session.shutdown", "id":id, "timestamp":"2026-10-03T08:00:01Z",
            "data":{"modelMetrics":{"gpt-test":{"usage":usage}}}
        });
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{event}"
        )
        .unwrap();
    };

    expected("none");
    append(
        "zero-snapshot",
        json!({"inputTokens":0, "outputTokens":0, "cacheReadTokens":0,
        "cacheWriteTokens":0, "reasoningTokens":0}),
    );
    expected("snapshot");
    append("incomplete-snapshot", json!({"inputTokens":7}));
    expected("partial");
}

#[test]
fn materialize_publishes_once_and_reuses_its_namespace() {
    let home = fixture::Fixture::new();
    let first = materialize(&home);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let state = home.root.join("state");
    let namespace = semon_sessions::read_analytics_namespace(&state)
        .unwrap()
        .unwrap();
    let manifest = state.join("analytics-store/analytics/manifest.json");
    assert!(manifest.exists());
    let store = state.join("analytics-store");
    let first_rows = live_session_rows(&store);
    let expected = [
        format!(
            "{}/claude/00000000-0000-4000-8000-000000000001",
            namespace.trim()
        ),
        format!(
            "{}/codex/00000000-0000-4000-8000-000000000002",
            namespace.trim()
        ),
    ];
    assert_eq!(first_rows.keys().cloned().collect::<Vec<_>>(), expected);
    assert!(
        String::from_utf8_lossy(&first.stdout).contains(namespace.trim()),
        "{}",
        String::from_utf8_lossy(&first.stdout)
    );

    // Initializing an already populated publication preserves every published byte.
    let published = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert!(!published.files.is_empty());
    let identity_path = state.join("analytics-namespace");
    let identity_bytes = fs::read(&identity_path).unwrap();
    let manifest_bytes = fs::read(&manifest).unwrap();
    let files: Vec<_> = published
        .files
        .iter()
        .map(|file| file.path.as_str())
        .chain(published.live_map.as_deref())
        .map(|relative| {
            let path = store.join("analytics").join(relative);
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let initialized =
        semon_sessions::analytics::initialize(&state.join("index.sqlite3"), None, || false)
            .unwrap();
    let binding = initialized.binding.clone();
    assert_eq!(fs::read(&identity_path).unwrap(), identity_bytes);
    assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
    for (path, bytes) in &files {
        assert_eq!(&fs::read(path).unwrap(), bytes);
    }
    drop(initialized);
    let repeated =
        semon_sessions::analytics::initialize(&state.join("index.sqlite3"), Some(&binding), || {
            false
        })
        .unwrap();
    assert_eq!(repeated.binding, binding);
    assert_eq!(fs::read(&identity_path).unwrap(), identity_bytes);
    assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
    for (path, bytes) in &files {
        assert_eq!(&fs::read(path).unwrap(), bytes);
    }
    drop(repeated);
    let second = materialize_with(&home, &["--max-batches", "1"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        semon_sessions::read_analytics_namespace(&state)
            .unwrap()
            .unwrap(),
        namespace
    );
    assert_eq!(live_session_rows(&store), first_rows);
    assert!(String::from_utf8_lossy(&second.stdout).contains("status=idle more_work=false"));
    assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
}

#[test]
fn warehouse_cutover_preserves_published_rows_and_export() {
    let home = fixture::Fixture::new();
    home.write("empty-proc/sys/kernel/hostname", b"cutover-host\n");
    let state = home.root.join("state");
    let store_root = state.join("analytics-store");
    let options = semon_sessions::Options {
        claude_home: home.claude.clone(),
        claude_json: home.claude.join(".claude.json"),
        codex_home: home.codex.clone(),
        copilot_home: home.root.join("empty-home/.copilot"),
        proc_root: home.root.join("empty-proc"),
        cache: state.join("index.json"),
        annotations: state.join("annotations.jsonl"),
        all: true,
        ..Default::default()
    };
    let index = semon_sessions::analytics_index_path(&options.cache);
    let initialized = semon_sessions::analytics::initialize(&index, None, || false).unwrap();
    let binding = initialized.binding.clone();
    semon_sessions::refresh_analytics_catalog(&options, || false).unwrap();
    drop(initialized); // Release ownership before opening the fixture's writers.

    let target = format!(
        "{}/claude/00000000-0000-4000-8000-000000000001",
        binding.namespace
    );
    let step = format!("{target}/s/claude/fixture-msg-1");
    let label = state.join("label.json");
    fs::write(&label, serde_json::json!({
        "target_type":"session", "target_uid":target, "field":"activity", "value":"coding",
        "mechanism_text":"PRIVATE-LABEL-MECHANISM", "evidence_step_ids":serde_json::json!([step]).to_string(),
        "labeler":"human:fixture", "taxonomy_version":7, "confidence":0.75, "created_at":1
    }).to_string()).unwrap();
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args(["asi", "add", "label", "--id", "parity", "--values"])
        .arg(&label)
        .arg("--cache")
        .arg(&options.cache)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    {
        let mut store = semon_asi::Store::open(&store_root).unwrap();
        store
            .bind_origin(&binding.namespace, &binding.origin_incarnation)
            .unwrap();
        let mut legacy =
            semon_sessions::SqliteAnalyticsInput::open(&index, &binding.namespace).unwrap();
        loop {
            if semon_asi::publish_cycle(
                &mut store,
                &mut legacy,
                &binding.namespace,
                semon_asi::Versions::default(),
                semon_asi::InputBudget::default(),
            )
            .unwrap()
            .complete
            {
                break;
            }
        }
    }
    let mut expected = live_rows(&store_root);
    assert_eq!(
        expected["dim_machine"],
        vec![vec![binding.namespace.clone(), binding.namespace.clone()]]
    );
    expected.get_mut("dim_machine").unwrap()[0][1] = "cutover-host".to_owned();
    assert_eq!(expected["fact_session"].len(), 2);
    assert_eq!(expected["fact_label"].len(), 1);
    assert!(expected["fact_label"][0].contains(&"human:fixture".to_owned()));
    assert!(!format!("{expected:?}").contains("PRIVATE-LABEL-MECHANISM"));
    #[cfg(feature = "asi-query")]
    let sql_before = query_cutover_rows(&home, &options.cache);

    let output = materialize_with(&home, &["--batch-sessions", "1"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest = semon_asi::read_manifest(&store_root).unwrap().unwrap();
    assert_eq!(
        manifest.schema_version,
        semon_asi::schema::ASI_SCHEMA_VERSION
    );
    assert_eq!(manifest.durable_revision, 1);
    assert_eq!(live_rows(&store_root), expected);
    #[cfg(feature = "asi-query")]
    assert_eq!(query_cutover_rows(&home, &options.cache), sql_before);

    let destination = home.root.join("metadata-export");
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args(["analytics", "export"])
        .arg(&destination)
        .arg("--cache")
        .arg(&options.cache)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = semon_asi::verify_export(&destination).unwrap();
    assert_eq!(receipt.format_version, 1);
    assert_eq!(receipt.manifest_generation, manifest.generation);
    assert_eq!(receipt.source_namespace, binding.namespace);
    assert_eq!(live_rows(&destination), expected);
}

#[cfg(feature = "asi-query")]
fn query_cutover_rows(home: &fixture::Fixture, cache: &Path) -> serde_json::Value {
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args([
            "query",
            "sql",
            "SELECT s.step_uid, t.turn_uid, d.harness_key, l.labeller,
                     l.taxonomy_version, l.revision FROM fact_step s
                     JOIN fact_turn t USING (turn_uid, session_uid)
                     JOIN dim_session d USING (session_uid)
                     LEFT JOIN fact_label l ON l.target_uid = s.session_uid
                     ORDER BY s.step_uid",
            "--json",
        ])
        .arg("--cache")
        .arg(cache)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value["asi_schema_version"],
        semon_asi::schema::ASI_SCHEMA_VERSION
    );
    let rows = value["rows"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row[2] == "claude" && row[3] == "human:fixture")
    );
    assert!(rows.iter().any(|row| row[2] == "codex" && row[3].is_null()));
    value["rows"].clone()
}

#[test]
fn late_claude_continuation_counts_usage_once() {
    use std::io::Write;

    use semon_asi::schema::{FACT_SESSION, FACT_STEP, Table};
    use serde_json::json;

    let home = fixture::Fixture::new();
    let first = "00000000-0000-4000-8000-000000000001";
    let second = "late-continuation";
    let transcript = |id: &str, minute: u32| {
        let prompt = format!("{id}-prompt");
        let reply = format!("{id}-reply");
        let records = [
            json!({"type":"user", "uuid":prompt, "sessionId":id,
                "timestamp":format!("2026-10-03T08:{minute:02}:00Z"),
                "message":{"role":"user","content":"Synthetic request"}}),
            json!({"type":"assistant", "uuid":reply, "parentUuid":prompt, "sessionId":id,
                "timestamp":format!("2026-10-03T08:{minute:02}:01Z"),
                "message":{"id":reply,"role":"assistant","model":"claude-sonnet-4-5",
                    "content":[{"type":"text","text":"Synthetic reply"}],
                    "usage":{"input_tokens":10,"output_tokens":5}}}),
        ];
        let path = format!("configured-claude/projects/fixture/{id}.jsonl");
        home.write(
            &path,
            format!("{}\n{}\n", records[0], records[1]).as_bytes(),
        );
        home.root.join(path)
    };
    let first_path = transcript(first, 16);
    transcript(second, 17);
    let store = home.root.join("state/analytics-store");
    let column = |table: &Table, name: &str| {
        table
            .columns
            .iter()
            .filter(|column| column.name != "_gen")
            .position(|column| column.name == name)
            .unwrap()
    };
    let publish = || {
        let output = materialize_with(&home, &["--batch-sessions", "1"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        live_rows(&store)
    };
    let claude_totals = |rows: &BTreeMap<String, Vec<Vec<String>>>| {
        rows["fact_session"]
            .iter()
            .filter(|row| row[column(&FACT_SESSION, "session_uid")].contains("/claude/"))
            .map(|row| {
                (
                    row[column(&FACT_SESSION, "step_count")]
                        .parse::<usize>()
                        .unwrap(),
                    row[column(&FACT_SESSION, "usd_est")].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = publish();
    let separate = claude_totals(&before);
    assert_eq!(separate.len(), 2);
    assert!(
        separate
            .iter()
            .all(|(count, cost)| *count == 1 && cost.is_empty())
    );

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(first_path)
        .unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"continued-in", "sessionId":first,
        "continuedInSessionId":second})
    )
    .unwrap();
    drop(file);
    let after = publish();
    assert_eq!(claude_totals(&after), vec![(2, String::new())]);
    let steps: Vec<_> = after["fact_step"]
        .iter()
        .filter(|row| row[column(&FACT_STEP, "session_uid")].contains("/claude/"))
        .collect();
    assert_eq!(steps.len(), 2);
    assert!(
        steps
            .iter()
            .all(|row| row[column(&FACT_STEP, "usage_owner")] == "exclusive")
    );
}

#[test]
fn bounded_materialization_resumes_without_republishing_and_matches_one_shot_rows() {
    let home = fixture::Fixture::new();
    for index in 3..=5 {
        let id = format!("00000000-0000-4000-8000-{index:012}");
        let user = format!("batch-user-{index}");
        let transcript = [
            serde_json::json!({"type":"user", "uuid":user, "parentUuid":null,
                "sessionId":id, "timestamp":"2026-10-03T08:16:44Z", "cwd":"/fixture/probe/work",
                "message":{"role":"user", "content":"Synthetic bounded CLI fixture"}}),
            serde_json::json!({"type":"assistant", "uuid":format!("batch-assistant-{index}"),
                "parentUuid":user, "sessionId":id, "timestamp":"2026-10-03T08:16:45Z",
                "message":{"id":format!("batch-message-{index}"), "role":"assistant",
                    "model":"claude-sonnet-4-5", "content":[{"type":"text", "text":"Synthetic answer"}],
                    "usage":{"input_tokens":10, "output_tokens":5}}}),
        ].map(|record| record.to_string()).join("\n") + "\n";
        home.write(
            &format!("configured-claude/projects/fixture/{id}.jsonl"),
            transcript.as_bytes(),
        );
    }
    let first = materialize(&home);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let state = home.root.join("state");
    let store = state.join("analytics-store");
    let namespace = semon_sessions::read_analytics_namespace(&state)
        .unwrap()
        .unwrap();
    let expected = live_rows(&store);
    let one_shot = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(live_session_rows(&store).len(), 5);
    assert_eq!(one_shot.generation, 1);
    // Keep the same native index, namespace and source paths for both cold reads.
    fs::rename(&store, state.join("one-shot-store")).unwrap();
    let mut published = std::collections::HashMap::new();
    for (batches, expected_sessions) in [("2", 2), ("2", 4), ("1", 5)] {
        let output = materialize_with(
            &home,
            &[
                "--batch-sessions",
                "1",
                "--batch-steps",
                "1",
                "--max-batches",
                batches,
                "--max-wall-secs",
                "600",
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
        let next = semon_asi::read_live_map(&store, &manifest).unwrap();
        assert_eq!(next.len(), expected_sessions);
        for (uid, generation) in &published {
            assert_eq!(next.get(uid), Some(generation), "republished {uid}");
        }
        published = next;
        if expected_sessions < 5 {
            assert!(
                stdout.contains("status=partial batches=2 more_work=true"),
                "{stdout}"
            );
            let checkpoint: serde_json::Value =
                serde_json::from_str(&manifest.checkpoints[&namespace]).unwrap();
            assert_eq!(checkpoint["cursor"]["phase"], "inventory");
            if expected_sessions == 2 {
                // This new native log belongs to the next admission, even
                // across process restarts during the current sweep.
                home.write(
                    "configured-claude/projects/fixture/00000000-0000-4000-8000-000000000006.jsonl",
                    include_str!(
                        "../../../tests/fixtures/compatibility/claude-2.1.288/initial-transcript.jsonl"
                    )
                    .replace("native-claude-compat", "00000000-0000-4000-8000-000000000006")
                    .as_bytes(),
                );
            }
        } else {
            assert!(stdout.contains("status=idle more_work=false"), "{stdout}");
            assert_eq!(manifest.checkpoints, one_shot.checkpoints);
            assert_eq!(manifest.source_missing, one_shot.source_missing);
        }
    }
    assert_eq!(
        semon_sessions::read_analytics_namespace(&state)
            .unwrap()
            .unwrap(),
        namespace
    );
    assert_eq!(live_rows(&store), expected);
    let next = materialize_with(&home, &["--max-batches", "1"]);
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    assert!(String::from_utf8_lossy(&next.stdout).contains("status=idle more_work=false"));
    assert_eq!(live_session_rows(&store).len(), 6);
}

fn pause_warehouse_inventory(home: &fixture::Fixture) {
    let output = materialize_with(home, &["--batch-sessions", "1", "--max-batches", "1"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("status=partial batches=1 more_work=true")
    );
}

fn finish_warehouse_inventory(home: &fixture::Fixture, expected_sessions: usize) {
    let output = materialize_with(home, &["--max-batches", "1"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("status=idle more_work=false"));
    let store = home.root.join("state/analytics-store");
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert!(manifest.source_missing.is_empty());
    assert_eq!(live_session_rows(&store).len(), expected_sessions);
}

#[test]
fn bounded_materialization_admits_sources_after_index_rebuild() {
    let home = fixture::Fixture::new();
    pause_warehouse_inventory(&home);
    let index = home.root.join("state/index.sqlite3");
    let before = semon_sessions::analytics::read_binding(&index)
        .unwrap()
        .unwrap();
    let replacement = home.root.join("fresh-state/index.sqlite3");
    let initialized = semon_sessions::analytics::initialize(&replacement, None, || false).unwrap();
    assert_ne!(
        initialized.binding.index_incarnation,
        before.index_incarnation
    );
    drop(initialized);
    fs::rename(replacement, index).unwrap();

    finish_warehouse_inventory(&home, 2);
}

#[test]
fn bounded_materialization_admits_sources_when_checkpoint_evidence_changes() {
    for change in ["cache receipts", "historical price custody"] {
        let home = fixture::Fixture::new();
        pause_warehouse_inventory(&home);
        if change == "cache receipts" {
            home.write(
                "empty-home/.config/magpie/routing/usage.jsonl",
                b"{\"session\":\"fixture\",\"response_id\":\"one\",\"cache_unknown\":true}\n",
            );
        } else {
            let store = home.root.join("state/analytics-store");
            let mut manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
            let checkpoint = manifest.checkpoints.values_mut().next().unwrap();
            let mut saved: serde_json::Value = serde_json::from_str(checkpoint).unwrap();
            // Model a checkpoint written with a historical custody export that
            // has since been removed. Only the checkpoint needs the old version.
            saved["warehouse_versions"]["historical_prices"] =
                serde_json::Value::String("custody-v5:previous".into());
            *checkpoint = serde_json::to_string(&saved).unwrap();
            fs::write(
                store.join("analytics/manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        }
        home.write(
            "configured-claude/projects/fixture/00000000-0000-4000-8000-000000000003.jsonl",
            include_str!(
                "../../../tests/fixtures/compatibility/claude-2.1.288/initial-transcript.jsonl"
            )
            .replace(
                "native-claude-compat",
                "00000000-0000-4000-8000-000000000003",
            )
            .as_bytes(),
        );

        finish_warehouse_inventory(&home, 3);
    }
}

#[test]
fn materialize_refuses_zero_or_invalid_batch_budgets_before_creating_state() {
    let home = fixture::Fixture::new();
    for arguments in [
        ["--batch-sessions", "0"],
        ["--batch-steps", "no"],
        ["--batch-steps", "0"],
        ["--max-batches", "0"],
        ["--max-batches", "18446744073709551616"],
        ["--max-wall-secs", "no"],
        ["--max-wall-secs", "0"],
    ] {
        let result = materialize_with(&home, &arguments);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("requires a positive integer"));
        assert!(!home.root.join("state").exists());
    }
}

#[test]
fn materialize_refuses_drain_limits_for_other_modes_before_creating_state() {
    let home = fixture::Fixture::new();
    for args in [
        vec!["--watch", "--max-batches", "1"],
        vec!["--t3-db", "unused", "--max-wall-secs", "1"],
        vec![
            "--antigravity-conversations",
            "unused",
            "--max-batches",
            "1",
        ],
    ] {
        let result = materialize_with(&home, &args);
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("drain limits require one-shot native warehouse materialization")
        );
        assert!(!home.root.join("state").exists());
    }
}

#[test]
fn materialize_refuses_batch_limits_above_sqlite_maximum_before_creating_state() {
    let home = fixture::Fixture::new();
    for flag in ["--batch-sessions", "--batch-steps"] {
        let result = materialize_with(&home, &[flag, "9223372036854775808"]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(&format!(
            "requires a positive integer no greater than {}",
            usize::try_from(i64::MAX).unwrap_or(usize::MAX)
        )));
        assert!(!home.root.join("state").exists());
    }
}

#[test]
fn materialize_refuses_an_unsupported_index_without_changing_its_bytes() {
    let home = fixture::Fixture::new();
    let index = home.root.join("state/index.sqlite3");
    fs::create_dir_all(index.parent().unwrap()).unwrap();
    let before = b"not a sqlite database";
    fs::write(&index, before).unwrap();
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unsupported or inconsistent"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(index).unwrap(), before);
    assert!(!home.root.join("state/analytics-namespace").exists());
    assert!(!home.root.join("state/analytics-store").exists());
}

#[test]
fn materialize_reports_a_busy_writer_without_publishing() {
    let home = fixture::Fixture::new();
    let lock_path = home.root.join("state/analytics-store/analytics.lock");
    fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let lock = fs::File::create(&lock_path).unwrap();
    let before_lock = fs::read(&lock_path).unwrap();
    lock.lock().unwrap();
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Another process is writing local analytics"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&lock_path).unwrap(), before_lock);
    assert_eq!(fs::read_dir(home.root.join("state")).unwrap().count(), 1);
    assert_eq!(
        fs::read_dir(lock_path.parent().unwrap()).unwrap().count(),
        1
    );
    assert!(!home.root.join("state/index.sqlite3").exists());
    assert!(!home.root.join("state/analytics-namespace").exists());
    lock.unlock().unwrap();
}

#[test]
fn materialize_is_the_only_default_cli_path_that_creates_analytics_state() {
    let home = fixture::Fixture::new();
    let cache = home.root.join("state/index.json");
    for arguments in [
        vec!["sessions", "--all", "--json"],
        vec!["query", "list_sessions", "--all"],
        vec!["mcp", "--all"],
    ] {
        let output = home
            .command(env!("CARGO_BIN_EXE_semon"))
            .args(&arguments)
            .arg("--proc-root")
            .arg(home.root.join("empty-proc"))
            .arg("--cache")
            .arg(&cache)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(!home.root.join("state/analytics-namespace").exists());
    assert!(!home.root.join("state/analytics-store").exists());
}

#[test]
fn usage_lists_materialize() {
    let output = fixture::Fixture::new()
        .command(env!("CARGO_BIN_EXE_semon"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "analytics materialize",
        "--batch-sessions N",
        "--batch-steps N",
        "--max-batches N",
        "--max-wall-secs SECS",
        "64 sessions and 8192 steps",
        "min(usize::MAX, i64::MAX)",
    ] {
        assert!(help.contains(expected), "missing {expected}: {help}");
    }
}

#[test]
fn materialize_refuses_old_and_new_sqlite_schemas_unchanged() {
    for schema in [1, 49, 2_147_483_647] {
        let home = fixture::Fixture::new();
        let index = home.root.join("state/index.sqlite3");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        let connection = rusqlite::Connection::open(&index).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE sentinel(value TEXT); INSERT INTO sentinel VALUES('retained')",
            )
            .unwrap();
        connection
            .pragma_update(None, "user_version", schema)
            .unwrap();
        drop(connection);
        let before = fs::read(&index).unwrap();
        let output = materialize(&home);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported or inconsistent"));
        assert_eq!(fs::read(index).unwrap(), before);
        assert!(!home.root.join("state/analytics-namespace").exists());
        assert!(!home.root.join("state/analytics-store").exists());
        assert_eq!(fs::read_dir(home.root.join("state")).unwrap().count(), 1);
    }
}

#[test]
fn native_query_with_a_borrowed_cache_refuses_without_rebuilding() {
    let home = fixture::Fixture::new();
    let state = home.root.join("state");
    fs::create_dir(&state).unwrap();
    let index = state.join("index.sqlite3");
    let connection = rusqlite::Connection::open(&index).unwrap();
    connection
        .execute_batch("CREATE TABLE sentinel(value TEXT); PRAGMA user_version=49;")
        .unwrap();
    drop(connection);
    let before = fs::read(&index).unwrap();
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args(["query", "list_sessions", "--all", "--cache"])
        .arg(state.join("index.json"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unsupported session index: older schema")
    );
    assert_eq!(fs::read(index).unwrap(), before);
    assert_eq!(fs::read_dir(state).unwrap().count(), 1);
}

#[test]
fn materialize_busy_writer_preserves_an_existing_index_and_namespace() {
    let home = fixture::Fixture::new();
    assert!(materialize(&home).status.success());
    let state = home.root.join("state");
    let index = fs::read(state.join("index.sqlite3")).unwrap();
    let namespace = fs::read(state.join("analytics-namespace")).unwrap();
    let manifest = fs::read(state.join("analytics-store/analytics/manifest.json")).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(state.join("analytics-store/analytics.lock"))
        .unwrap();
    lock.lock().unwrap();
    // A source change must not reach the producer while another writer owns it.
    home.write("configured-claude/.claude.json", b"{\"changed\":true}");
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Another process is writing local analytics")
    );
    assert_eq!(fs::read(state.join("index.sqlite3")).unwrap(), index);
    assert_eq!(
        fs::read(state.join("analytics-namespace")).unwrap(),
        namespace
    );
    assert_eq!(
        fs::read(state.join("analytics-store/analytics/manifest.json")).unwrap(),
        manifest
    );
    lock.unlock().unwrap();
}

#[test]
fn materialize_refuses_machine_before_creating_state() {
    let home = fixture::Fixture::new();
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args(["analytics", "materialize", "--machine"])
        .arg(&home.root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--machine is not supported"));
    assert!(!home.root.join("semon-state").exists());
}

#[test]
fn materialize_refuses_non_directory_analytics_before_creating_namespace() {
    let home = fixture::Fixture::new();
    let state = home.root.join("state");
    let store = state.join("analytics-store");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("analytics"), b"preserve").unwrap();
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported or inconsistent"));
    assert_eq!(fs::read(store.join("analytics")).unwrap(), b"preserve");
    assert!(!store.join("analytics.lock").exists());
    assert!(!state.join("analytics-namespace").exists());
}

#[test]
fn materialize_requires_the_existing_stores_namespace() {
    let home = fixture::Fixture::new();
    assert!(materialize(&home).status.success());
    let state = home.root.join("state");
    let manifest = state.join("analytics-store/analytics/manifest.json");
    let before = fs::read(&manifest).unwrap();
    fs::remove_file(state.join("analytics-namespace")).unwrap();
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported or inconsistent"));
    assert_eq!(fs::read(manifest).unwrap(), before);
    assert!(!state.join("analytics-namespace").exists());
}

#[test]
fn materialize_namespace_refusal_preserves_crash_leftovers() {
    for malformed in [false, true] {
        let home = fixture::Fixture::new();
        assert!(materialize(&home).status.success());
        let state = home.root.join("state");
        let analytics = state.join("analytics-store/analytics");
        let manifest = analytics.join("manifest.json");
        let before = fs::read(&manifest).unwrap();
        let leftovers = [
            analytics.join("manifest.json.tmp"),
            analytics.join("fact_session/g999999.parquet"),
            analytics.join("live/g999999.parquet"),
        ];
        for path in &leftovers {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"synthetic uncommitted bytes").unwrap();
        }
        let namespace = state.join("analytics-namespace");
        if malformed {
            fs::write(&namespace, b"malformed\n").unwrap();
        } else {
            fs::remove_file(&namespace).unwrap();
        }
        let output = materialize(&home);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported or inconsistent"));
        assert_eq!(fs::read(manifest).unwrap(), before);
        for path in &leftovers {
            assert_eq!(fs::read(path).unwrap(), b"synthetic uncommitted bytes");
        }
        if malformed {
            assert_eq!(fs::read(namespace).unwrap(), b"malformed\n");
        } else {
            assert!(!namespace.exists());
        }
    }
}

#[cfg(unix)]
#[test]
fn materialize_refuses_a_symlinked_index_without_publishing() {
    let target_home = fixture::Fixture::new();
    assert!(materialize(&target_home).status.success());
    let target = target_home.root.join("state/index.sqlite3");
    let before = fs::read(&target).unwrap();
    let home = fixture::Fixture::new();
    let state = home.root.join("state");
    fs::create_dir_all(&state).unwrap();
    std::os::unix::fs::symlink(&target, state.join("index.sqlite3")).unwrap();
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported or inconsistent"));
    assert_eq!(fs::read(target).unwrap(), before);
    assert!(
        fs::symlink_metadata(state.join("index.sqlite3"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!state.join("analytics-namespace").exists());
    assert!(!state.join("analytics-store").exists());
    assert_eq!(fs::read_dir(state).unwrap().count(), 1);
}

#[test]
fn analytics_input_validation_preserves_live_wal_entries_and_bytes() {
    let home = fixture::Fixture::new();
    assert!(materialize(&home).status.success());
    let state = home.root.join("state");
    let index = state.join("index.sqlite3");
    let connection = rusqlite::Connection::open(&index).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; \
        CREATE TABLE synthetic_validation_probe(value INTEGER); \
        INSERT INTO synthetic_validation_probe VALUES(1); BEGIN; \
        SELECT value FROM synthetic_validation_probe;",
        )
        .unwrap();
    // Keep the WAL and its latest read mark live while validating another
    // read-only connection. No checkpoint or writer shutdown occurs here.
    assert!(fs::metadata(state.join("index.sqlite3-wal")).unwrap().len() > 32);
    assert!(state.join("index.sqlite3-shm").exists());
    let snapshot = || -> BTreeMap<std::ffi::OsString, Option<Vec<u8>>> {
        fs::read_dir(&state)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let bytes = if entry.file_type().unwrap().is_file() {
                    Some(fs::read(entry.path()).unwrap())
                } else {
                    None
                };
                (entry.file_name(), bytes)
            })
            .collect()
    };
    let before = snapshot();
    let options = semon_sessions::Options {
        cache: state.join("index.json"),
        ..Default::default()
    };
    let input =
        semon_sessions::WarehouseAnalyticsInput::open(&options, "synthetic-validation").unwrap();
    drop(input);
    assert_eq!(snapshot(), before);
    connection.execute_batch("ROLLBACK").unwrap();
}
