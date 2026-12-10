//! Explicit analytics publication over synthetic native homes only.

#[path = "../../../tests/support/native_home_cli.rs"]
mod fixture;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn materialize(home: &fixture::Fixture) -> Output {
    materialize_with(home, &[])
}

fn materialize_with(home: &fixture::Fixture, arguments: &[&str]) -> Output {
    materialize_at(home, "state/index.json", arguments)
}

fn materialize_at(home: &fixture::Fixture, cache: &str, arguments: &[&str]) -> Output {
    let mut command = materialize_command(home, cache);
    command.args(arguments).output().unwrap()
}

fn materialize_command(home: &fixture::Fixture, cache: &str) -> Command {
    let mut command = home.command(env!("CARGO_BIN_EXE_semon"));
    command
        .env("SEMON_HOST_ID_PATH", home.root.join("machine-id"))
        .args(["analytics", "materialize", "--all", "--proc-root"])
        .arg(home.root.join("empty-proc"))
        .arg("--cache")
        .arg(home.root.join(cache));
    command
}

const OWNER_MACHINE: &str = "machine-aaaaaaaaaaaaaaaa";
const HOST_MACHINE: &str = "machine-bbbbbbbbbbbbbbbb";
const LOCAL_MIRROR: &str = "machine-cccccccccccccccc";
const NEW_ENROLLMENT: &str = "machine-dddddddddddddddd";
const LOCAL_HOST_ID: &str =
    "host-id:36e593bd7b71bfcd0d3796c23b8e5cf47b9366f55925f9ed2678324efdeda747";

fn facts_path(home: &fixture::Fixture, id: &str) -> PathBuf {
    home.root
        .join("received/machines")
        .join(id)
        .join("facts.json")
}

fn edit_facts(home: &fixture::Fixture, id: &str, edit: impl FnOnce(&mut serde_json::Value)) {
    let path = facts_path(home, id);
    let mut facts = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut facts);
    fs::write(path, serde_json::to_vec(&facts).unwrap()).unwrap();
}

fn write_registry(home: &fixture::Fixture, owner: Option<&str>) {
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
    home.write("machine-id", b"11111111111111111111111111111111\n");
    write_registry(&home, Some("Named remote"));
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
                host_id: Some(match id {
                    LOCAL_MIRROR => LOCAL_HOST_ID.to_owned(),
                    OWNER_MACHINE => format!("host-id:{}", "a".repeat(64)),
                    _ => format!("host-id:{}", "b".repeat(64)),
                }),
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

fn received_status(store: &Path) -> serde_json::Value {
    let status = fs::read(store.join("analytics/received-status.json")).unwrap();
    serde_json::from_slice(&status).unwrap()
}

#[test]
fn received_materialization_reports_completed_batches_then_idle() {
    let home = receiver_fixture();
    let args = ["--machines", "received", "--no-local"];
    let first = assert_success(materialize_with(&home, &args));
    let completed = first
        .split_once("status=complete batches=")
        .and_then(|(_, rest)| rest.split_once(" more_work=false"))
        .and_then(|(count, _)| count.parse::<usize>().ok());
    assert!(completed.is_some_and(|batches| batches > 0), "{first}");

    let second = assert_success(materialize_with(&home, &args));
    assert!(second.contains("status=idle more_work=false"), "{second}");
}

#[test]
fn viewer_and_materializer_adopt_the_same_received_index_in_both_orders() {
    const SESSION: &str = "00000000-0000-4000-8000-000000000002";
    const ROLLOUT: &str = "sessions/2026/10/03/rollout-2026-10-03T07-49-53-00000000-0000-4000-8000-000000000002.jsonl";

    for viewer_first in [true, false] {
        let home = receiver_fixture();
        let incoming = facts_path(&home, HOST_MACHINE);
        let mut facts: semon_sessions::Facts =
            serde_json::from_slice(&fs::read(&incoming).unwrap()).unwrap();
        facts.hostname = " remote-host ".into();
        facts.home = Some("/fixture/remote".into());
        facts.proc_starts.insert(42, 100);
        facts.codex_locks.insert(SESSION.into(), 42);
        facts.process_ancestors.insert(42, vec![1]);
        facts.codex_rollouts = Some([ROLLOUT.to_owned()].into());
        facts
            .repos
            .insert("/fixture/remote/work".into(), Some("work".into()));
        facts.analytics_namespace = Some(format!("origin-{}", "b".repeat(64)));
        semon_sessions::write_facts(&incoming, &facts).unwrap();
        facts.hostname = "remote-host".into();

        let options = semon_sessions::Options {
            cache: home.root.join("state/index.json"),
            all: true,
            ..Default::default()
        };
        let state = home
            .root
            .join("state/analytics-store/received-indexes")
            .join(HOST_MACHINE);
        let index_path = state.join("sessions-index.sqlite3");
        let observe_index = || {
            let copy: semon_sessions::Facts =
                serde_json::from_slice(&fs::read(state.join("facts.json")).unwrap()).unwrap();
            assert_eq!(copy, facts);
            assert!(!home.root.join("state/received").exists());

            let db = rusqlite::Connection::open_with_flags(
                &index_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let meta = |key: &str| {
                db.query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap()
            };
            assert_eq!(meta("storage_namespace"), HOST_MACHINE);
            let origins: Vec<String> = db
                .prepare("SELECT DISTINCT origin FROM warehouse_source")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(origins, [HOST_MACHINE]);
            meta("incarnation")
        };
        let open_viewer = || {
            let received =
                semon_sessions::ReceivedMachines::new(home.root.join("received"), &options);
            let core = semon_sessions::ViewerCore::with_received(vec![], received);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let query = format!("machine={HOST_MACHINE}");
            loop {
                let reply = core.respond("GET", "/api/sessions", &query, None);
                assert!(
                    matches!(reply.status, 200 | 503),
                    "{}",
                    String::from_utf8_lossy(&reply.body),
                );
                if reply.status == 200
                    && serde_json::from_slice::<serde_json::Value>(&reply.body).unwrap()["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|item| item["key"] == SESSION)
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{}",
                    String::from_utf8_lossy(&reply.body)
                );
                std::thread::park_timeout(std::time::Duration::from_millis(10));
            }
            core.close();
            observe_index()
        };
        let materialize = || {
            assert_success(materialize_with(
                &home,
                &["--machines", "received", "--no-local"],
            ));
            observe_index()
        };

        let incarnation = if viewer_first {
            open_viewer()
        } else {
            materialize()
        };
        let adopted = if viewer_first {
            materialize()
        } else {
            open_viewer()
        };
        assert_eq!(adopted, incarnation);
        if viewer_first {
            assert_eq!(open_viewer(), incarnation);
        }
    }
}

#[cfg(unix)]
struct ReadOnlyReceiver(Vec<(PathBuf, fs::Permissions)>);

#[cfg(unix)]
impl ReadOnlyReceiver {
    fn new(root: &Path, entries: &BTreeMap<PathBuf, Option<Vec<u8>>>) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let mut guard = Self(Vec::new());
        for (path, mode) in entries
            .iter()
            .map(|(path, content)| {
                (
                    path.as_path(),
                    if content.is_none() { 0o555 } else { 0o444 },
                )
            })
            .chain(std::iter::once((root, 0o555)))
        {
            guard
                .0
                .push((path.to_owned(), fs::metadata(path).unwrap().permissions()));
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        guard
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyReceiver {
    fn drop(&mut self) {
        for (path, permissions) in self.0.iter().rev() {
            fs::set_permissions(path, permissions.clone()).unwrap();
        }
    }
}

#[cfg(unix)]
#[test]
fn multi_machine_materialize_preserves_read_only_receiver_and_local_totals() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let receiver = home.root.join("received");
    assert_success(materialize(&home));
    let local = semon_sessions::read_analytics_namespace(&home.root.join("state"))
        .unwrap()
        .unwrap();
    let before = live_rows(&store);
    let receiver_before = receiver_snapshot(&receiver);
    let _permissions = ReadOnlyReceiver::new(&receiver, &receiver_before);
    // On CI, the runner cannot write these files even if the code tries.
    if unsafe { libc::geteuid() } != 0 {
        let error = fs::OpenOptions::new()
            .write(true)
            .open(receiver.join("enrollment/registry.json"))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    let output = materialize_with(&home, &["--machines", "received"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("skipping received machine {LOCAL_MIRROR}")),
        "{stderr}"
    );
    let stdout = assert_success(output);
    assert!(stdout.contains("skipped=0"), "{stdout}");
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 0);
    assert_eq!(status["skipped_machines"], serde_json::json!([]));
    assert_eq!(status["skipped_entries"], serde_json::json!([]));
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
    for table in ["dim_session", "fact_step"] {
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
}

#[test]
fn local_materializers_preserve_origins_in_a_shared_store() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let manifest_path = store.join("analytics/manifest.json");
    rusqlite::Connection::open(home.root.join("t3.sqlite3"))
        .unwrap()
        .execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-telemetry.sql"
        ))
        .unwrap();
    fs::create_dir(home.root.join("conversations")).unwrap();
    rusqlite::Connection::open(home.root.join("conversations/fixture-cascade+.db"))
        .unwrap()
        .execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/conversations/fixture-cascade+.db.sql"
        ))
        .unwrap();
    let modes: [(&[&str], &str); 3] = [
        (&["--t3-db", "t3.sqlite3"], "T3 telemetry materialized"),
        (
            &[
                "--antigravity-conversations",
                "conversations",
                "--t3-db",
                "t3.sqlite3",
                "--t3-provider-instance",
                "antigravity",
            ],
            "managed Antigravity materialized",
        ),
        (&[], "analytics materialized"),
    ];

    assert_success(materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--exclude-machine",
            LOCAL_MIRROR,
        ],
    ));
    let received_manifest = fs::read(&manifest_path).unwrap();
    for (args, _) in modes {
        let output = materialize_with(&home, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains("unsupported or inconsistent"), "{stderr}");
        assert_eq!(fs::read(&manifest_path).unwrap(), received_manifest);
        assert!(!home.root.join("state/analytics-namespace").exists());
    }

    assert_success(materialize_with(&home, &["--machines", "received"]));
    let shared = semon_asi::read_manifest(&store).unwrap().unwrap();
    let machines = live_rows(&store).remove("dim_machine").unwrap();
    assert_eq!(shared.origin_incarnations.len(), 3);
    assert_eq!(machines.len(), 3);
    for (args, message) in modes {
        let (due, fresh) = seed_unpublished_dimensions(&store);
        let snapshot = !args.is_empty();
        if snapshot {
            seed_compactable_labels(&store);
        }
        let before = semon_asi::read_manifest(&store).unwrap().unwrap();
        let stdout = assert_success(materialize_with(&home, args));
        assert!(stdout.contains(message), "{stdout}");
        let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
        if snapshot {
            assert_eq!(manifest.generation, before.generation + 2);
            let reported = stdout
                .lines()
                .find(|line| line.starts_with(message))
                .and_then(|line| line.rsplit_once(" generation="))
                .map(|(_, generation)| generation.parse::<u64>().unwrap());
            assert_eq!(reported, Some(manifest.generation), "{stdout}");
        }
        assert_retirement(&store, &manifest, &due, &fresh);
        assert!(
            manifest
                .files_of(semon_asi::schema::FACT_LABEL.name)
                .all(|file| file.level == 1)
        );
        assert_eq!(manifest.origin_incarnations, shared.origin_incarnations);
        assert_eq!(manifest.origin_identities, shared.origin_identities);
        assert_eq!(live_rows(&store)["dim_machine"], machines);
    }
}

#[test]
fn local_oneshot_does_not_report_success_when_retirement_fails() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize(&home));
    let (due, _) = seed_unpublished_dimensions(&store);
    let due = store.join("analytics").join(due);
    fs::remove_file(&due).unwrap();
    fs::create_dir(due).unwrap();

    let output = materialize(&home);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    assert!(
        stderr.contains("analytics retirement: analytics i/o:"),
        "{stderr}"
    );
    assert!(!stdout.contains("analytics materialized"), "{stdout}");
}

#[test]
fn receiver_oneshot_retires_before_writing_status_with_no_selected_origins() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize(&home));
    let (due, fresh) = seed_unpublished_dimensions(&store);
    fs::create_dir(store.join("analytics/received-status.json.tmp")).unwrap();

    let output = materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--exclude-machine",
            OWNER_MACHINE,
            "--exclude-machine",
            HOST_MACHINE,
            "--exclude-machine",
            LOCAL_MIRROR,
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    assert!(stderr.contains("writing received-status.json:"), "{stderr}");
    assert!(!stdout.contains("analytics materialized"), "{stdout}");
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_retirement(&store, &manifest, &due, &fresh);
}

#[test]
fn quiet_oneshot_compacts_and_retires_with_or_without_selected_origins() {
    use semon_asi::schema::FACT_LABEL;

    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize(&home));
    let no_origins = [
        "--machines",
        "received",
        "--no-local",
        "--exclude-machine",
        OWNER_MACHINE,
        "--exclude-machine",
        HOST_MACHINE,
        "--exclude-machine",
        LOCAL_MIRROR,
    ];
    for args in [&[][..], no_origins.as_slice()] {
        let (due, fresh) = seed_unpublished_dimensions(&store);
        seed_compactable_labels(&store);
        let before = semon_asi::read_manifest(&store).unwrap().unwrap();
        let inputs: Vec<_> = before
            .files_of(FACT_LABEL.name)
            .filter(|file| file.level == 0)
            .map(|file| &file.path)
            .collect();
        let rows_before = live_rows(&store);
        #[cfg(feature = "asi-query")]
        let query_before = maintenance_query(&home);

        assert_success(materialize_with(&home, args));

        let after = semon_asi::read_manifest(&store).unwrap().unwrap();
        assert_eq!(after.generation, before.generation + 1);
        assert_eq!(after.checkpoints, before.checkpoints);
        assert!(after.files_of(FACT_LABEL.name).all(|file| file.level == 1));
        assert_retirement(&store, &after, &due, &fresh);
        for input in inputs {
            assert!(after.unpublished.contains_key(input));
            assert!(store.join("analytics").join(input).is_file());
        }
        assert_eq!(live_rows(&store), rows_before);
        #[cfg(feature = "asi-query")]
        assert_eq!(maintenance_query(&home), query_before);
    }
}

fn seed_unpublished_dimensions(root: &Path) -> (String, String) {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use semon_asi::{Clock, Store, SystemClock, TableBatch, Update, schema::DIM_MACHINE};

    let mut store = Store::open(root).unwrap();
    let dimension_path = |store: &Store| {
        store
            .manifest()
            .files_of(DIM_MACHINE.name)
            .next()
            .unwrap()
            .path
            .clone()
    };
    let due = dimension_path(&store);
    let batch = ParquetRecordBatchReaderBuilder::try_new(
        fs::File::open(store.analytics_dir().join(&due)).unwrap(),
    )
    .unwrap()
    .build()
    .unwrap()
    .next()
    .unwrap()
    .unwrap()
    .project(&(0..DIM_MACHINE.columns.len()).collect::<Vec<_>>())
    .unwrap();
    let update = Update {
        tables: vec![TableBatch {
            table: &DIM_MACHINE,
            batch,
        }],
        durable_revision: store.manifest().durable_revision,
        versions: store.manifest().versions.clone(),
        ..Update::default()
    };
    store.publish(&update).unwrap();
    let fresh = dimension_path(&store);
    store.publish(&update).unwrap();
    let mut manifest = store.manifest().clone();
    *manifest.unpublished.get_mut(&due).unwrap() =
        Some(SystemClock.now_ms() - semon_asi::RETIREMENT_DELAY_MS);
    fs::write(
        store.analytics_dir().join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    (due, fresh)
}

fn assert_retirement(root: &Path, manifest: &semon_asi::Manifest, due: &str, fresh: &str) {
    assert!(!manifest.unpublished.contains_key(due));
    assert!(!root.join("analytics").join(due).exists());
    assert!(manifest.unpublished.contains_key(fresh));
    assert!(root.join("analytics").join(fresh).is_file());
}

fn seed_compactable_labels(root: &Path) {
    use arrow::{
        array::{Float64Array, Int64Array, StringArray, TimestampMillisecondArray},
        record_batch::RecordBatch,
    };
    use semon_asi::{CompactionPolicy, Store, TableBatch, Update, schema::FACT_LABEL};
    use std::sync::Arc;

    let mut store = Store::open(root).unwrap();
    for index in 0..=CompactionPolicy::default().level0_max_files {
        let label = format!("maintenance-{}-{index}", store.manifest().generation);
        let batch = RecordBatch::try_new(
            Arc::new(FACT_LABEL.arrow_schema()),
            vec![
                Arc::new(StringArray::from(vec![label])),
                Arc::new(StringArray::from(vec!["session"])),
                Arc::new(StringArray::from(vec!["fixture-session"])),
                Arc::new(StringArray::from(vec!["activity"])),
                Arc::new(StringArray::from(vec!["coding"])),
                Arc::new(StringArray::from(vec!["human:fixture"])),
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(Float64Array::from(vec![1.0])),
                Arc::new(TimestampMillisecondArray::from(vec![1]).with_timezone("UTC")),
                Arc::new(Int64Array::from(vec![1])),
            ],
        )
        .unwrap();
        let update = Update {
            tables: vec![TableBatch {
                table: &FACT_LABEL,
                batch,
            }],
            durable_revision: store.manifest().durable_revision,
            versions: store.manifest().versions.clone(),
            ..Update::default()
        };
        store.publish(&update).unwrap();
    }
}

#[cfg(feature = "asi-query")]
fn maintenance_query(home: &fixture::Fixture) -> serde_json::Value {
    let stdout = assert_success(
        home.command(env!("CARGO_BIN_EXE_semon"))
            .args([
                "query",
                "sql",
                "SELECT label_id, value FROM fact_label ORDER BY label_id",
                "--json",
                "--cache",
                "state/index.json",
            ])
            .output()
            .unwrap(),
    );
    let result: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(!result["rows"].as_array().unwrap().is_empty());
    result["rows"].clone()
}

#[test]
fn received_only_skips_exclusions_without_opening_local_index() {
    let home = receiver_fixture();
    home.write("state/index.sqlite3", b"local index must not be opened");
    fs::remove_file(facts_path(&home, OWNER_MACHINE)).unwrap();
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
    let stdout = assert_success(result);
    assert!(stdout.contains("skipped=0"), "{stdout}");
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
    let mut prior = std::collections::HashMap::new();
    for (count, enrollment) in [None, Some(OWNER_MACHINE), Some(HOST_MACHINE), None]
        .into_iter()
        .enumerate()
    {
        let stdout = assert_success(materialize_with(&home, &options));
        if count < 3 {
            assert!(stdout.contains("more_work=true"), "{stdout}");
        }
        let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
        let live = semon_asi::read_live_map(&store, &manifest).unwrap();
        let new_origins: Vec<_> = live
            .keys()
            .filter(|uid| !prior.contains_key(*uid))
            .map(|uid| {
                let (origin, _) = uid.split_once('/').unwrap();
                manifest.origin_identities[origin].enrollment_id.as_deref()
            })
            .collect();
        assert_eq!(new_origins, [enrollment], "run {}", count + 1);
        assert_eq!(live.len(), count + 1);
        prior = live;
    }
    let stdout = assert_success(materialize_with(&home, &options));
    assert!(stdout.contains("more_work=false"), "{stdout}");
}

#[test]
fn distinct_received_machines_can_share_a_hostname() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    write_registry(&home, None);
    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["hostname"] = "remote-host".into();
        facts["host_id"] = serde_json::Value::Null;
    });
    let stdout = assert_success(materialize_with(&home, &["--machines", "received"]));
    assert!(stdout.contains("skipped=1 (remote-host)"), "{stdout}");
    let status = received_status(&store);
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([{"label": "remote-host", "origins": []}])
    );
    assert_eq!(live_session_rows(&store).len(), 3);

    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["host_id"] = format!("host-id:{}", "a".repeat(64)).into();
    });
    let stdout = assert_success(materialize_with(&home, &["--machines", "received"]));
    assert!(stdout.contains("skipped=0"), "{stdout}");
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    let machines = live_rows(&store).remove("dim_machine").unwrap();
    let mut keys = BTreeMap::new();
    for (id, hex) in [(OWNER_MACHINE, "a"), (HOST_MACHINE, "b")] {
        let (namespace, identity) = manifest
            .origin_identities
            .iter()
            .find(|(_, identity)| identity.enrollment_id.as_deref() == Some(id))
            .unwrap();
        assert_eq!(
            identity.host_id,
            Some(format!("host-id:{}", hex.repeat(64)))
        );
        assert!(
            machines
                .iter()
                .any(|row| &row[0] == namespace && row[1] == "remote-host")
        );
        keys.insert(id, namespace);
    }
    assert_eq!(live_session_rows(&store).len(), 4);

    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["host_id"] = serde_json::Value::Null;
    });
    let stdout = assert_success(materialize_with(&home, &["--machines", "received"]));
    assert!(stdout.contains("skipped=1"), "{stdout}");
    let status = received_status(&store);
    assert_eq!(
        status["skipped_machines"],
        serde_json::json!(["remote-host"])
    );
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([{"label": "remote-host", "origins": [keys[OWNER_MACHINE]]}])
    );
}

#[test]
fn separate_cache_self_mirror_stays_benign_after_local_namespace_is_created() {
    let home = receiver_fixture();
    assert_success(materialize(&home));
    let sender = semon_asi::read_manifest(&home.root.join("state/analytics-store"))
        .unwrap()
        .unwrap();
    let (sender_namespace, identity) = sender.origin_identities.first_key_value().unwrap();
    assert_eq!(identity.host_id.as_deref(), Some(LOCAL_HOST_ID));
    edit_facts(&home, LOCAL_MIRROR, |facts| {
        facts["host_id"] = serde_json::json!(identity.host_id);
        facts["analytics_namespace"] = serde_json::json!(sender_namespace);
    });

    let state = home.root.join("receiver-state");
    let store = state.join("analytics-store");
    let args = ["--machines", "received"];
    assert!(!state.exists());
    for _ in 0..2 {
        let output = materialize_at(&home, "receiver-state/index.json", &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(&format!(
            "skipping received machine {LOCAL_MIRROR} because its stable identity matches the local machine"
        )), "{stderr}");
        assert_success(output);
        let local_namespace = semon_sessions::read_analytics_namespace(&state)
            .unwrap()
            .unwrap();
        assert_ne!(&local_namespace, sender_namespace);
        let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
        assert_eq!(
            manifest.origin_identities[&local_namespace].host_id,
            identity.host_id
        );
        let status = received_status(&store);
        assert_eq!(status["skipped_count"], 0);
        assert_eq!(status["skipped_machines"], serde_json::json!([]));
        assert_eq!(status["skipped_entries"], serde_json::json!([]));
    }
    assert!(!store.join("received-indexes").join(LOCAL_MIRROR).exists());
}

#[test]
fn excluded_remote_namespace_claim_does_not_refuse_separate_cache_self_mirror() {
    let home = receiver_fixture();
    assert_success(materialize(&home));
    let sender_namespace = semon_sessions::read_analytics_namespace(&home.root.join("state"))
        .unwrap()
        .unwrap();
    for id in [LOCAL_MIRROR, OWNER_MACHINE] {
        edit_facts(&home, id, |facts| {
            facts["analytics_namespace"] = serde_json::json!(sender_namespace);
        });
    }

    let output = materialize_at(
        &home,
        "receiver-state/index.json",
        &["--machines", "received", "--exclude-machine", OWNER_MACHINE],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!(
        "skipping received machine {LOCAL_MIRROR} because its stable identity matches the local machine"
    )), "{stderr}");
    assert_success(output);
    let status = received_status(&home.root.join("receiver-state/analytics-store"));
    assert_eq!(status["skipped_count"], 0);
    assert_eq!(status["skipped_machines"], serde_json::json!([]));
    assert_eq!(status["skipped_entries"], serde_json::json!([]));
}

#[test]
fn a_copy_of_the_local_namespace_with_a_different_host_is_refused() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize(&home));
    let local_namespace = semon_sessions::read_analytics_namespace(&home.root.join("state"))
        .unwrap()
        .unwrap();
    edit_facts(&home, LOCAL_MIRROR, |facts| {
        facts["host_id"] = format!("host-id:{}", "c".repeat(64)).into();
        facts["analytics_namespace"] = local_namespace.into();
    });
    assert_success(materialize_with(&home, &["--machines", "received"]));
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 1);
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([
            {"label": "Renamed local mirror", "origins": []}
        ])
    );
    assert!(!store.join("received-indexes").join(LOCAL_MIRROR).exists());
}

#[test]
fn local_mirror_identity_survives_fqdn_and_case_differences() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["hostname"] = "box.example.lan".into();
    });
    edit_facts(&home, LOCAL_MIRROR, |facts| {
        facts["hostname"] = "box".into()
    });
    for hostname in ["box.example.lan", "BOX"] {
        home.write("empty-proc/sys/kernel/hostname", hostname.as_bytes());
        let output = materialize_with(&home, &["--machines", "received"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(&format!("skipping received machine {LOCAL_MIRROR}")));
        assert_success(output);
        assert_eq!(live_session_rows(&store).len(), 4);
        assert!(
            live_rows(&store)["dim_machine"]
                .iter()
                .any(|row| row[1] == hostname)
        );
    }
    assert!(!store.join("received-indexes").join(LOCAL_MIRROR).exists());
}

#[test]
fn local_mirror_identity_survives_host_rename() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    edit_facts(&home, LOCAL_MIRROR, |facts| {
        facts["hostname"] = "alpha".into()
    });
    for hostname in ["alpha", "beta"] {
        home.write("empty-proc/sys/kernel/hostname", hostname.as_bytes());
        let output = materialize_with(&home, &["--machines", "received"]);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("skipping received machine {LOCAL_MIRROR}"))
        );
        assert_success(output);
        assert_eq!(live_session_rows(&store).len(), 4);
        assert!(
            live_rows(&store)["dim_machine"]
                .iter()
                .any(|row| row[1] == hostname)
        );
    }
    assert!(!store.join("received-indexes").join(LOCAL_MIRROR).exists());
}

#[test]
fn received_analytics_requires_valid_facts_even_with_owner_name() {
    for case in ["missing", "unreadable", "absent", "invalid"] {
        let home = receiver_fixture();
        let store = home.root.join("state/analytics-store");
        let path = facts_path(&home, OWNER_MACHINE);
        assert_success(materialize_with(
            &home,
            &[
                "--machines",
                "received",
                "--no-local",
                "--exclude-machine",
                OWNER_MACHINE,
            ],
        ));
        let before = semon_asi::read_manifest(&store).unwrap().unwrap();
        let expected_name = if case == "invalid" {
            write_registry(&home, Some("Office/East"));
            "unknown"
        } else {
            "Named remote"
        };
        match case {
            "missing" => fs::remove_file(path).unwrap(),
            "unreadable" => fs::write(path, b"invalid json").unwrap(),
            "absent" => edit_facts(&home, OWNER_MACHINE, |facts| {
                facts.as_object_mut().unwrap().remove("host_id");
            }),
            _ => edit_facts(&home, OWNER_MACHINE, |facts| {
                facts["hostname"] = "macbook".into();
                facts["host_id"] = "host-id:bad".into();
                facts["analytics_namespace"] = "origin-invalid".into();
            }),
        }
        let output = materialize_with(&home, &["--machines", "received", "--no-local"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("skipping received machine {OWNER_MACHINE}")),
            "{case}: {stderr}"
        );
        assert!(stderr.contains("facts.json"), "{case}: {stderr}");
        let stdout = assert_success(output);
        assert!(
            stdout.contains(&format!("skipped=1 ({expected_name})")),
            "{case}: {stdout}"
        );
        let status = received_status(&store);
        assert_eq!(status["skipped_count"], 1, "{case}");
        assert_eq!(
            status["skipped_machines"],
            serde_json::json!([expected_name]),
            "{case}"
        );
        assert_eq!(
            status["skipped_entries"],
            serde_json::json!([{"label": expected_name, "origins": []}]),
            "{case}"
        );
        let after = semon_asi::read_manifest(&store).unwrap().unwrap();
        assert_eq!(after.generation, before.generation, "{case}");
        assert_eq!(after.partitions, before.partitions, "{case}");
        let rows = live_rows(&store);
        assert_eq!(rows["dim_machine"].len(), 2);
        assert_eq!(rows["dim_session"].len(), 2);
        assert!(!store.join("received-indexes").join(OWNER_MACHINE).exists());
    }
}

#[test]
fn received_status_without_a_manifest_survives_local_materialization_and_can_clear() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let facts = [OWNER_MACHINE, HOST_MACHINE, LOCAL_MIRROR].map(|id| {
        let path = facts_path(&home, id);
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        (path, bytes)
    });
    let stdout = assert_success(materialize_with(
        &home,
        &["--machines", "received", "--no-local"],
    ));
    assert!(
        stdout.contains(&format!(
            "skipped=3 (Named remote, {HOST_MACHINE}, Renamed local mirror)"
        )),
        "{stdout}"
    );
    assert!(semon_asi::read_manifest(&store).unwrap().is_none());
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 3);
    assert!(status["updated_at_utc"].as_str().unwrap().ends_with('Z'));
    assert_success(materialize(&home));
    assert_eq!(received_status(&store), status);

    for (path, bytes) in facts {
        fs::write(path, bytes).unwrap();
    }
    let stdout = assert_success(materialize_with(&home, &["--machines", "received"]));
    assert!(stdout.contains("skipped=0"), "{stdout}");
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 0);
    assert_eq!(status["skipped_machines"], serde_json::json!([]));
}

#[test]
fn a_renamed_published_enrollment_is_refused_if_its_host_identity_changes() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize_with(&home, &["--machines", "received"]));
    let status = store.join("analytics/received-status.json");
    let mut before = receiver_snapshot(&store.join("analytics"));
    before.remove(&status);
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    let original_host = format!("host-id:{}", "a".repeat(64));
    let (key, identity) = manifest
        .origin_identities
        .iter()
        .find(|(_, identity)| identity.enrollment_id.as_deref() == Some(OWNER_MACHINE))
        .unwrap();
    assert_eq!(identity.host_id.as_deref(), Some(original_host.as_str()));
    assert!(identity.analytics_namespace.is_none());
    write_registry(&home, Some("New owner label"));
    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["host_id"] = format!("host-id:{}", "d".repeat(64)).into();
    });
    let result = materialize_with(&home, &["--machines", "received"]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(OWNER_MACHINE) && stderr.contains("identity changed"),
        "{stderr}"
    );
    let stdout = assert_success(result);
    assert!(stdout.contains("skipped=1 (New owner label)"), "{stdout}");
    let received = received_status(&store);
    assert_eq!(received["skipped_count"], 1);
    assert_eq!(
        received["skipped_machines"],
        serde_json::json!(["New owner label"])
    );
    assert_eq!(
        received["skipped_entries"],
        serde_json::json!([{"label": "New owner label", "origins": [key]}])
    );
    assert!(
        live_rows(&store)["dim_machine"]
            .iter()
            .any(|row| { &row[0] == key && row[1] == "Named remote" })
    );
    // The manifest, live map, and every published table file are byte-for-byte unchanged.
    let mut after = receiver_snapshot(&store.join("analytics"));
    after.remove(&status);
    assert_eq!(after, before);
}

#[test]
fn duplicate_received_identity_is_refused_without_hostnames() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts.as_object_mut().unwrap().remove("hostname");
    });
    edit_facts(&home, HOST_MACHINE, |facts| {
        facts["hostname"] = "".into();
        facts["host_id"] = format!("host-id:{}", "a".repeat(64)).into();
    });
    let result = materialize_with(&home, &["--machines", "received", "--no-local"]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(OWNER_MACHINE) && stderr.contains(HOST_MACHINE),
        "{stderr}"
    );
    assert!(stderr.contains("--exclude-machine"), "{stderr}");
    let stdout = assert_success(result);
    assert!(stdout.contains("skipped=2"), "{stdout}");
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 2);
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([
            {"label": "Named remote", "origins": []},
            {"label": HOST_MACHINE, "origins": []}
        ])
    );
    assert_eq!(
        status["skipped_machines"],
        serde_json::json!(["Named remote", HOST_MACHINE])
    );
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(manifest.origin_identities.len(), 1);
    assert_eq!(
        manifest
            .origin_identities
            .values()
            .next()
            .unwrap()
            .enrollment_id
            .as_deref(),
        Some(LOCAL_MIRROR)
    );
    assert_eq!(live_session_rows(&store).len(), 1);
    for id in [OWNER_MACHINE, HOST_MACHINE] {
        assert!(!store.join("received-indexes").join(id).exists());
    }
}

#[test]
fn a_reenrolled_machine_cannot_publish_a_second_origin() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize_with(
        &home,
        &["--machines", "received", "--exclude-machine", HOST_MACHINE],
    ));
    let before = semon_asi::read_manifest(&store).unwrap().unwrap();
    let prior_live = semon_asi::read_live_map(&store, &before).unwrap();
    let registry = home.root.join("received/enrollment/registry.json");
    let mut updated: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    updated["machines"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": NEW_ENROLLMENT, "directory": NEW_ENROLLMENT, "owner_name": "Named remote",
        }));
    fs::write(registry, serde_json::to_vec(&updated).unwrap()).unwrap();
    home.write(
        &format!("received/machines/{NEW_ENROLLMENT}/facts.json"),
        &fs::read(facts_path(&home, OWNER_MACHINE)).unwrap(),
    );
    let result = materialize_with(&home, &["--machines", "received"]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(OWNER_MACHINE) && stderr.contains(NEW_ENROLLMENT),
        "{stderr}"
    );
    assert!(stderr.contains("--exclude-machine"), "{stderr}");
    let stdout = assert_success(result);
    assert!(stdout.contains("skipped=1 (Named remote)"), "{stdout}");
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 1);
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([{"label": "Named remote", "origins": []}])
    );
    assert_eq!(
        status["skipped_machines"],
        serde_json::json!(["Named remote"])
    );
    let after = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(
        after.origin_identities.len(),
        before.origin_identities.len() + 1
    );
    assert!(
        after
            .origin_identities
            .values()
            .any(|identity| { identity.enrollment_id.as_deref() == Some(HOST_MACHINE) })
    );
    for (namespace, identity) in before.origin_identities {
        assert_eq!(after.origin_identities[&namespace], identity);
    }
    let live = semon_asi::read_live_map(&store, &after).unwrap();
    assert_eq!(live.len(), prior_live.len() + 1);
    for (uid, generation) in prior_live {
        assert_eq!(live[&uid], generation);
    }
    assert!(!store.join("received-indexes").join(NEW_ENROLLMENT).exists());
}

#[test]
fn a_published_sender_can_enrich_its_identity_before_an_unpublished_claimant() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let args = [
        "--machines",
        "received",
        "--no-local",
        "--exclude-machine",
        LOCAL_MIRROR,
        "--max-batches",
        "1",
    ];
    assert_success(materialize_with(
        &home,
        &[args.as_slice(), &["--exclude-machine", HOST_MACHINE]].concat(),
    ));
    let before = semon_asi::read_manifest(&store).unwrap().unwrap();
    let (key, identity) = before.origin_identities.first_key_value().unwrap();
    assert_eq!(identity.enrollment_id.as_deref(), Some(OWNER_MACHINE));
    assert!(identity.host_id.is_some());
    assert!(identity.analytics_namespace.is_none());
    assert_eq!(live_session_rows(&store).len(), 1);

    // Use a sender namespace distinct from the receiver's published origin key.
    let namespace = format!("origin-{}", "a".repeat(64));
    assert_ne!(key, &namespace);
    for id in [OWNER_MACHINE, HOST_MACHINE] {
        edit_facts(&home, id, |facts| {
            facts["analytics_namespace"] = namespace.clone().into();
        });
    }
    // Rotation would give HOST_MACHINE the first batch if it were admitted.
    semon_asi::store::WriterLock::acquire(&store)
        .unwrap()
        .write_received_rotation(OWNER_MACHINE)
        .unwrap();
    assert_success(materialize_with(&home, &args));
    let status = received_status(&store);
    assert_eq!(
        status["skipped_machines"],
        serde_json::json!(["remote-host"])
    );
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([{"label": "remote-host", "origins": []}])
    );
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(manifest.origin_identities.len(), 1);
    assert_eq!(
        manifest.origin_identities[key]
            .analytics_namespace
            .as_deref(),
        Some(namespace.as_str())
    );
    assert!(!store.join("received-indexes").join(HOST_MACHINE).exists());

    let original_id = "00000000-0000-4000-8000-000000000001";
    let new_id = "00000000-0000-4000-8000-000000000003";
    let transcript = fs::read_to_string(
        home.claude
            .join(format!("projects/fixture/{original_id}.jsonl")),
    )
    .unwrap();
    home.write(
        &format!("received/machines/{OWNER_MACHINE}/claude/projects/fixture/{new_id}.jsonl"),
        transcript.replace(original_id, new_id).as_bytes(),
    );
    assert_success(materialize_with(&home, &args));
    assert_eq!(live_session_rows(&store).len(), 2);
    assert_eq!(
        received_status(&store)["skipped_entries"],
        status["skipped_entries"]
    );
}

#[test]
fn refused_mirror_cannot_block_a_published_sender() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let args = ["--machines", "received"];
    assert_success(materialize_with(&home, &args));
    let published = semon_sessions::read_analytics_namespace(
        &store.join("received-indexes").join(OWNER_MACHINE),
    )
    .unwrap()
    .unwrap();
    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["analytics_namespace"] = published.clone().into();
    });
    edit_facts(&home, LOCAL_MIRROR, |facts| {
        facts["analytics_namespace"] = published.clone().into();
    });

    let result = materialize_with(&home, &args);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(&format!("skipping received machine {LOCAL_MIRROR}")),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&format!("skipping received machine {OWNER_MACHINE}")),
        "{stderr}"
    );
    assert_success(result);
    let status = received_status(&store);
    assert_eq!(
        status["skipped_machines"],
        serde_json::json!(["Renamed local mirror"])
    );
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([{"label": "Renamed local mirror", "origins": []}])
    );
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(
        manifest.origin_identities[&published]
            .analytics_namespace
            .as_deref(),
        Some(published.as_str())
    );
    assert!(!store.join("received-indexes").join(LOCAL_MIRROR).exists());
}

#[test]
fn drifted_published_sender_cannot_refuse_a_separate_cache_self_mirror() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let args = ["--machines", "received"];
    assert_success(materialize_at(&home, "mirror-state/index.json", &[]));
    let mirror_namespace =
        semon_sessions::read_analytics_namespace(&home.root.join("mirror-state"))
            .unwrap()
            .unwrap();
    let remote_namespace = format!("origin-{}", "a".repeat(64));
    assert_ne!(mirror_namespace, remote_namespace);
    edit_facts(&home, LOCAL_MIRROR, |facts| {
        facts["analytics_namespace"] = serde_json::json!(mirror_namespace);
    });
    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["analytics_namespace"] = serde_json::json!(remote_namespace);
    });
    assert_success(materialize_with(&home, &args));
    let local_namespace = semon_sessions::read_analytics_namespace(&home.root.join("state"))
        .unwrap()
        .unwrap();
    assert_ne!(local_namespace, mirror_namespace);
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    let (published_origin, identity) = manifest
        .origin_identities
        .iter()
        .find(|(_, identity)| identity.enrollment_id.as_deref() == Some(OWNER_MACHINE))
        .unwrap();
    assert_eq!(
        identity.analytics_namespace.as_ref(),
        Some(&remote_namespace)
    );

    edit_facts(&home, OWNER_MACHINE, |facts| {
        facts["analytics_namespace"] = serde_json::json!(mirror_namespace);
    });
    let output = materialize_with(&home, &args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!(
        "machine identity changed for published origin {published_origin} for received enrollment {OWNER_MACHINE}"
    )), "{stderr}");
    assert!(stderr.contains(&format!(
        "skipping received machine {LOCAL_MIRROR} because its stable identity matches the local machine"
    )), "{stderr}");
    assert_success(output);
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 1);
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([{"label": "Named remote", "origins": [published_origin]}])
    );
    assert!(!store.join("received-indexes").join(LOCAL_MIRROR).exists());
}

#[test]
fn unpublished_sender_and_local_mirror_with_the_same_namespace_are_refused() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize(&home));
    let remote_namespace = format!("origin-{}", "a".repeat(64));
    for id in [OWNER_MACHINE, LOCAL_MIRROR] {
        edit_facts(&home, id, |facts| {
            facts["analytics_namespace"] = remote_namespace.clone().into();
        });
    }
    assert_success(materialize_with(&home, &["--machines", "received"]));
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 2);
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([
            {"label": "Renamed local mirror", "origins": []},
            {"label": "Named remote", "origins": []}
        ])
    );
    for id in [LOCAL_MIRROR, OWNER_MACHINE] {
        assert!(!store.join("received-indexes").join(id).exists());
    }
}

#[test]
fn unpublished_sender_and_local_mirror_with_the_same_host_id_are_refused() {
    let home = receiver_fixture();
    fs::remove_file(home.root.join("machine-id")).unwrap();
    let state = home.root.join("state");
    let store = state.join("analytics-store");
    assert_success(materialize(&home));
    let local_namespace = semon_sessions::read_analytics_namespace(&state)
        .unwrap()
        .unwrap();
    let host_id = format!("host-id:{}", "a".repeat(64));
    let remote_namespace = format!("origin-{}", "a".repeat(64));
    assert_ne!(local_namespace, remote_namespace);
    for (id, namespace) in [
        (LOCAL_MIRROR, &local_namespace),
        (OWNER_MACHINE, &remote_namespace),
    ] {
        edit_facts(&home, id, |facts| {
            facts["analytics_namespace"] = serde_json::json!(namespace);
            facts["host_id"] = serde_json::json!(host_id);
        });
    }

    assert_success(materialize_with(&home, &["--machines", "received"]));
    let status = received_status(&store);
    assert_eq!(status["skipped_count"], 2);
    assert_eq!(
        status["skipped_entries"],
        serde_json::json!([
            {"label": "Renamed local mirror", "origins": []},
            {"label": "Named remote", "origins": []}
        ])
    );
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(manifest.origin_identities[&local_namespace].host_id, None);
    assert!(
        manifest
            .origin_identities
            .values()
            .all(|identity| identity.host_id.as_deref() != Some(host_id.as_str()))
    );
}

#[test]
fn local_namespace_matches_even_an_existing_manifest_without_origin_identities() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize(&home));
    let path = store.join("analytics/manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(manifest["schema_version"], 10);
    manifest
        .as_object_mut()
        .unwrap()
        .remove("origin_identities")
        .unwrap();
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let local = semon_sessions::read_analytics_namespace(&home.root.join("state"))
        .unwrap()
        .unwrap();
    edit_facts(&home, LOCAL_MIRROR, |facts| {
        facts.as_object_mut().unwrap().remove("host_id");
        facts["analytics_namespace"] = local.clone().into();
    });
    let before = fs::read(&path).unwrap();
    let result = materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--exclude-machine",
            OWNER_MACHINE,
            "--exclude-machine",
            HOST_MACHINE,
        ],
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(&local) && stderr.contains(LOCAL_MIRROR),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("--exclude-machine {LOCAL_MIRROR}")),
        "{stderr}"
    );
    let stdout = assert_success(result);
    assert!(
        stdout.contains("skipped=1 (Renamed local mirror)"),
        "{stdout}"
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_success(materialize_with(&home, &["--machines", "received"]));
    assert_eq!(live_session_rows(&store).len(), 4);
}

fn publication_generations(store: &Path) -> std::collections::HashMap<String, i64> {
    let manifest = semon_asi::read_manifest(store).unwrap().unwrap();
    semon_asi::read_live_map(store, &manifest).unwrap()
}

fn add_claude_session(home: &fixture::Fixture, claude: &str, id: &str) {
    let user = format!("{id}-user");
    let records = [
        serde_json::json!({"type":"user", "uuid":user, "parentUuid":null,
            "sessionId":id, "timestamp":"2026-10-04T08:16:44Z", "cwd":"/fixture/probe/work",
            "message":{"role":"user", "content":"Synthetic live delta fixture"}}),
        serde_json::json!({"type":"assistant", "uuid":format!("{id}-assistant"),
            "parentUuid":user, "sessionId":id, "timestamp":"2026-10-04T08:16:45Z",
            "message":{"id":format!("{id}-message"), "role":"assistant", "model":"claude-sonnet-4-5",
                "content":[{"type":"text", "text":"Synthetic answer"}],
                "usage":{"input_tokens":10, "output_tokens":5}}}),
    ];
    let log = records.map(|record| record.to_string()).join("\n") + "\n";
    home.write(
        &format!("{claude}/projects/fixture/{id}.jsonl"),
        log.as_bytes(),
    );
}

#[test]
fn capped_pass_publishes_new_sessions_without_republishing_existing_rows() {
    let home = fixture::Fixture::new();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize(&home));
    let before = publication_generations(&store);
    assert_eq!(before.len(), 2);
    let namespace = semon_sessions::read_analytics_namespace(&home.root.join("state"))
        .unwrap()
        .unwrap();

    let capped = ["--batch-sessions", "1", "--max-batches", "1"];
    let first = "00000000-0000-4000-8000-000000000003";
    add_claude_session(&home, "configured-claude", first);
    assert!(assert_success(materialize_with(&home, &capped)).contains("more_work=false"));
    let after = publication_generations(&store);
    let first_uid = format!("{namespace}/claude/{first}");
    assert!(after.contains_key(&first_uid));
    for (uid, generation) in &before {
        assert_eq!(after[uid], *generation, "{uid}");
    }

    assert!(assert_success(materialize_with(&home, &capped)).contains("more_work=false"));
    let background = publication_generations(&store);
    assert_eq!(background[&first_uid], after[&first_uid]);
    let second = "00000000-0000-4000-8000-000000000004";
    add_claude_session(&home, "configured-claude", second);
    assert!(assert_success(materialize_with(&home, &capped)).contains("more_work=false"));
    let delta = publication_generations(&store);
    let second_uid = format!("{namespace}/claude/{second}");
    assert!(delta.contains_key(&second_uid));
    for (uid, generation) in &background {
        assert_eq!(delta[uid], *generation, "{uid}");
    }

    assert!(assert_success(materialize_with(&home, &capped)).contains("more_work=false"));
    let finished = publication_generations(&store);
    assert_eq!(finished[&first_uid], delta[&first_uid]);
    assert_eq!(finished[&second_uid], delta[&second_uid]);
    for (uid, generation) in before {
        assert_eq!(finished[&uid], generation, "{uid}");
    }
}

#[test]
fn shared_capped_pass_publishes_the_second_origins_delta() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let shared = ["--machines", "received", "--exclude-machine", HOST_MACHINE];
    assert_success(materialize_with(&home, &shared));
    let before = publication_generations(&store);
    assert_eq!(before.len(), 3);
    let id = "00000000-0000-4000-8000-000000000003";
    add_claude_session(
        &home,
        &format!("received/machines/{OWNER_MACHINE}/claude"),
        id,
    );
    let capped = [
        shared.as_slice(),
        &["--batch-sessions", "1", "--max-batches", "1"],
    ]
    .concat();
    let stdout = assert_success(materialize_with(&home, &capped));
    assert!(
        stdout.contains("status=complete batches=1 more_work=false"),
        "{stdout}"
    );
    let after = publication_generations(&store);
    assert_eq!(after.len(), before.len() + 1);
    assert!(after.keys().any(|uid| uid.ends_with(id)));
    for (uid, generation) in before {
        assert_eq!(after[&uid], generation, "{uid}");
    }
    assert!(assert_success(materialize_with(&home, &shared)).contains("more_work=false"));
}

#[test]
fn shared_batches_give_each_origin_a_turn() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let stdout = assert_success(materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--exclude-machine",
            HOST_MACHINE,
            "--max-batches",
            "2",
            "--batch-sessions",
            "1",
            "--batch-steps",
            "1",
        ],
    ));
    assert!(
        stdout.contains("partial batches=2 more_work=true"),
        "{stdout}"
    );
    let rows = live_rows(&store);
    assert_eq!(rows["dim_session"].len(), 2);
    assert!(
        rows["dim_machine"]
            .iter()
            .any(|row| row[1] == "fixture-local")
    );
    assert!(
        rows["dim_machine"]
            .iter()
            .any(|row| row[1] == "Named remote")
    );
}

#[test]
fn a_rename_does_not_spend_the_next_origins_batch() {
    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    assert_success(materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--exclude-machine",
            HOST_MACHINE,
            "--exclude-machine",
            LOCAL_MIRROR,
            "--max-batches",
            "1",
        ],
    ));
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    let prior_live = semon_asi::read_live_map(&store, &manifest).unwrap();
    let prior_identities = manifest.origin_identities;
    assert_eq!(prior_live.len(), 1);
    write_registry(&home, Some("Renamed remote"));

    assert_success(materialize_with(
        &home,
        &[
            "--machines",
            "received",
            "--no-local",
            "--exclude-machine",
            LOCAL_MIRROR,
            "--max-batches",
            "1",
        ],
    ));
    let rows = live_rows(&store);
    assert!(
        rows["dim_machine"]
            .iter()
            .any(|row| row[1] == "Renamed remote")
    );
    assert!(
        rows["dim_machine"]
            .iter()
            .any(|row| row[1] == "remote-host")
    );
    assert_eq!(rows["dim_session"].len(), 2);
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    for (namespace, identity) in prior_identities {
        assert_eq!(manifest.origin_identities[&namespace], identity);
    }
    let live = semon_asi::read_live_map(&store, &manifest).unwrap();
    for (uid, generation) in prior_live {
        assert_eq!(live[&uid], generation);
    }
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
    let partitions = semon_asi::store::read_partitions(root, &manifest).unwrap();
    let live = partition_generations(root, &manifest);
    let mut result = BTreeMap::new();
    for table in semon_asi::schema::TABLES {
        let mut rows = Vec::new();
        let entries = manifest
            .files_of(table.name)
            .map(|file| (None, file))
            .chain(partitions.iter().flat_map(|(dt, partition)| {
                partition
                    .files
                    .iter()
                    .filter(|file| file.table == table.name)
                    .map(move |file| (Some(dt), file))
            }));
        for (dt, entry) in entries {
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
                        let name = match table.partition {
                            semon_asi::schema::PartitionKind::EventTime(_) => "_gen",
                            semon_asi::schema::PartitionKind::SessionGrain(_) => "session_gen",
                            semon_asi::schema::PartitionKind::None
                            | semon_asi::schema::PartitionKind::DerivedDt => unreachable!(),
                        };
                        if live[dt.unwrap()][name].get(uids.value(row))
                            != Some(&generations.value(row))
                        {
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

type PartitionGenerations = BTreeMap<String, BTreeMap<&'static str, BTreeMap<String, i64>>>;

fn partition_generations(root: &Path, manifest: &semon_asi::Manifest) -> PartitionGenerations {
    use arrow::array::{Array, Int64Array, StringArray};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    manifest
        .partitions
        .iter()
        .map(|(dt, partition)| {
            let file = fs::File::open(root.join("analytics").join(&partition.live_map)).unwrap();
            let mut entries =
                BTreeMap::from([("_gen", BTreeMap::new()), ("session_gen", BTreeMap::new())]);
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
                for (name, generations) in &mut entries {
                    let stamps = batch
                        .column_by_name(name)
                        .unwrap()
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap();
                    for row in 0..batch.num_rows() {
                        if stamps.is_valid(row) {
                            generations.insert(uids.value(row).to_owned(), stamps.value(row));
                        }
                    }
                }
            }
            (dt.clone(), entries)
        })
        .collect()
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
    let partitions = semon_asi::store::read_partitions(root, &manifest).unwrap();
    for entry in partitions
        .values()
        .flat_map(|partition| &partition.files)
        .filter(|file| file.table == "dim_session")
    {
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
    use semon_asi::schema::DIM_SESSION;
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
            DIM_SESSION
                .columns
                .iter()
                .position(|column| column.name == name)
                .unwrap()
        };
        let suffix = format!("/copilot/{id}");
        let copilot: Vec<_> = rows["dim_session"]
            .iter()
            .filter(|row| row[column("session_uid")].ends_with(&suffix))
            .collect();
        assert_eq!(copilot.len(), 1);
        let row = copilot[0];
        assert_eq!(row[column("step_count")], "0");
        assert_eq!(row[column("step_coverage")], "none");
        assert_eq!(row[column("usage_coverage")], coverage);
        assert_eq!(row[column("source_status")], "complete");
        assert!(row[column("reported_usd")].is_empty());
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
    assert!(!published.partitions.is_empty());
    let identity_path = state.join("analytics-namespace");
    let identity_bytes = fs::read(&identity_path).unwrap();
    let manifest_bytes = fs::read(&manifest).unwrap();
    let partitions = semon_asi::store::read_partitions(&store, &published).unwrap();
    let files: Vec<_> = published
        .global_files
        .iter()
        .chain(partitions.values().flat_map(|partition| &partition.files))
        .map(|file| file.path.as_str())
        .chain(published.partitions.values().flat_map(|reference| {
            [
                reference.live_map.as_str(),
                reference.manifest_path.as_str(),
            ]
        }))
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
    let output = home
        .command(env!("CARGO_BIN_EXE_semon"))
        .args(["analytics", "publish-prices", "--cache"])
        .arg(&options.cache)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut expected = live_rows(&store_root);
    assert_eq!(
        expected["dim_machine"],
        vec![vec![binding.namespace.clone(), binding.namespace.clone()]]
    );
    expected.get_mut("dim_machine").unwrap()[0][1] = "cutover-host".to_owned();
    assert_eq!(expected["dim_session"].len(), 2);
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

    use semon_asi::schema::{DIM_SESSION, FACT_STEP, Table};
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
        rows["dim_session"]
            .iter()
            .filter(|row| row[column(&DIM_SESSION, "session_uid")].contains("/claude/"))
            .map(|row| {
                row[column(&DIM_SESSION, "step_count")]
                    .parse::<usize>()
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    let before = publish();
    assert_eq!(claude_totals(&before), vec![1, 1]);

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
    assert_eq!(claude_totals(&after), vec![2]);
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
fn received_magpie_receipts_update_only_their_session_without_native_bytes() {
    use semon_asi::schema::FACT_STEP;
    use semon_push::receiver::{Endpoint, Receiver};
    use semon_sessions::origin_projection::{InventoryWalks, checkpoint_status};
    use serde_json::json;
    use std::time::{Duration, Instant};

    let home = receiver_fixture();
    let store = home.root.join("state/analytics-store");
    let routed = "00000000-0000-4000-8000-000000000001";
    let direct = "00000000-0000-4000-8000-000000000003";
    #[cfg(feature = "asi-query")]
    {
        use semon_sessions::pricing::parity::{adapt, persist};

        // Read-time pricing needs a dated observation before the fixture usage.
        let mut table = adapt(
            include_bytes!("../../semon-sessions/src/pricing/fixtures/models-dev.json"),
            1,
        )
        .unwrap();
        table.observe_rates(None).unwrap();
        persist(
            &home
                .root
                .join("semon-state/semon/models-dev-rate-history.json"),
            &table,
        )
        .unwrap();
    }
    for (id, message) in [(routed, "msg_routed"), (direct, "msg_direct")] {
        let user = json!({
            "type": "user", "uuid": format!("{id}-prompt"), "sessionId": id,
            "timestamp": "2026-10-03T08:00:00Z",
            "message": {"role": "user", "content": "Synthetic request"}
        });
        let assistant = json!({
            "type": "assistant", "uuid": format!("{id}-reply"), "sessionId": id,
            "parentUuid": format!("{id}-prompt"), "timestamp": "2026-10-03T08:00:01Z",
            "message": {"id": message, "role": "assistant", "model": "claude-sonnet-4-5-20250929",
                       "content": [{"type": "text", "text": "Synthetic reply"}],
                       "usage": {"input_tokens": 100000, "output_tokens": 1000,
                                 "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}
        });
        home.write(
            &format!("received/machines/{OWNER_MACHINE}/claude/projects/fixture/{id}.jsonl"),
            format!("{user}\n{assistant}\n").as_bytes(),
        );
    }
    home.write(
        "local-routing/usage.jsonl",
        json!({"session":direct,"response_id":"msg_direct","cache_unknown":true})
            .to_string()
            .as_bytes(),
    );
    let command = || {
        let mut cmd = home.command(env!("CARGO_BIN_EXE_semon"));
        cmd.env("SEMON_MAGPIE_ROUTING_DIR", home.root.join("local-routing"))
            .env("SEMON_PRICING_REFRESH", "off")
            .args([
                "analytics",
                "materialize",
                "--all",
                "--machines",
                "received",
                "--no-local",
                "--exclude-machine",
                HOST_MACHINE,
                "--exclude-machine",
                LOCAL_MIRROR,
                "--cache",
                "state/index.json",
            ]);
        cmd
    };
    let first = command().output().unwrap();
    assert_success(first);
    let mut before = semon_asi::read_manifest(&store).unwrap().unwrap();
    let namespace = before.checkpoints.keys().next().unwrap().clone();
    assert_eq!(before.checkpoints.len(), 1);
    let live_before = semon_asi::read_live_map(&store, &before).unwrap();
    let session_uid = format!("{namespace}/claude/{routed}");
    let direct_uid = format!("{namespace}/claude/{direct}");
    let column = |name| {
        FACT_STEP
            .columns
            .iter()
            .filter(|c| c.name != "_gen")
            .position(|c| c.name == name)
            .unwrap()
    };
    let flagged = |uid: &str| {
        let rows = live_rows(&store);
        rows["fact_step"]
            .iter()
            .find(|row| row[column("session_uid")] == uid)
            .unwrap()[column("cache_unknown")]
        .parse::<bool>()
        .unwrap()
    };
    assert!(!flagged(&session_uid));
    assert!(!flagged(&direct_uid));
    #[cfg(feature = "asi-query")]
    let assert_price_basis = |cache_unknown| {
        use semon_asi::query;
        let mut query = query::Request::new(format!(
            "SELECT cache_unknown, exact_usd, proxy_usd FROM v_step_cost WHERE session_uid = '{session_uid}'"
        ));
        query.timeout_ms = 10_000;
        let rows = query::run(Path::new(env!("CARGO_BIN_EXE_semon")), &store, &query)
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], cache_unknown);
        let (charged, empty) = if cache_unknown { (2, 1) } else { (1, 2) };
        assert!(
            rows[0][charged].as_f64().is_some_and(|usd| usd > 0.0),
            "expected positive cost with cache_unknown={cache_unknown}: {:?}",
            rows[0]
        );
        assert!(rows[0][empty].is_null());
    };
    #[cfg(feature = "asi-query")]
    assert_price_basis(false);

    // Reproduce a completed checkpoint written with the receiver's local
    // receipts, including a session absent from this remote Index.
    let checkpoint = before.checkpoints.get_mut(&namespace).unwrap();
    let mut saved: serde_json::Value = serde_json::from_str(checkpoint).unwrap();
    saved["cache_receipts"] = json!({"receiver-only": ["msg_receiver_only"]});
    saved.as_object_mut().unwrap().remove("inventory_walks");
    *checkpoint = saved.to_string();
    fs::write(
        store.join("analytics/manifest.json"),
        serde_json::to_vec(&before).unwrap(),
    )
    .unwrap();
    let receiver = Receiver::new(home.root.join("received")).unwrap();
    let post = |pairs: serde_json::Value| {
        let body = json!({"version": 1, "pairs": pairs}).to_string();
        assert_eq!(
            receiver
                .handle(
                    OWNER_MACHINE,
                    Endpoint::MagpieCacheReceipts,
                    body.as_bytes()
                )
                .status,
            200
        );
    };
    post(json!({(routed): ["msg_routed"]}));
    let second = command().output().unwrap();
    assert!(!String::from_utf8_lossy(&second.stderr).contains("full_inventory_"));
    assert_success(second);

    let after = semon_asi::read_manifest(&store).unwrap().unwrap();
    let live_after = semon_asi::read_live_map(&store, &after).unwrap();
    assert!(live_after[&session_uid] > live_before[&session_uid]);
    assert_eq!(live_after[&direct_uid], live_before[&direct_uid]);
    let walks = |manifest: &semon_asi::Manifest| {
        checkpoint_status(&manifest.checkpoints[&namespace])
            .unwrap()
            .inventory_walks
            .unwrap_or_default()
    };
    assert_eq!(walks(&after), InventoryWalks::default());
    assert!(flagged(&session_uid));
    assert!(!flagged(&direct_uid));
    #[cfg(feature = "asi-query")]
    assert_price_basis(true);

    let stdout_path = home.root.join("watch.stdout");
    let stderr_path = home.root.join("watch.stderr");
    let mut watcher = command()
        .args(["--watch", "--poll-secs", "1"])
        .stdout(fs::File::create(&stdout_path).unwrap())
        .stderr(fs::File::create(&stderr_path).unwrap())
        .spawn()
        .unwrap();
    let wait_for = |ready: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if ready() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    let mut idle = || fs::read_to_string(&stdout_path).is_ok_and(|out| out.contains("status=idle"));
    let started = wait_for(&mut idle);
    let mut committed = || {
        semon_asi::read_manifest(&store).is_ok_and(|latest| {
            latest.is_some_and(|latest| {
                latest.checkpoints[&namespace] != after.checkpoints[&namespace]
            })
        })
    };
    let updated = if started {
        // Calling the receiver directly writes the snapshot without the HTTP
        // wake signal. The supervisor must pick it up on its next poll.
        post(json!({}));
        wait_for(&mut committed)
    } else {
        false
    };
    let _ = watcher.kill();
    watcher.wait().unwrap();
    let stderr = fs::read_to_string(&stderr_path).unwrap();
    assert!(
        started && updated,
        "watch did not materialize the receipt change: {stderr}"
    );
    assert!(!stderr.contains("full_inventory_"));
    assert!(!flagged(&session_uid));
    let final_manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert_eq!(walks(&final_manifest), InventoryWalks::default());
}

#[test]
fn materialization_logs_and_counts_a_full_inventory_fallback_once() {
    use semon_asi::{Store, Update};
    use semon_sessions::origin_projection::checkpoint_status;

    let home = fixture::Fixture::new();
    let root = home.root.join("state/analytics-store");
    let first = materialize(&home);
    assert!(String::from_utf8_lossy(&first.stderr).contains("full_inventory_start"));
    assert_success(first);
    let mut store = Store::open(&root).unwrap();
    let (origin, checkpoint) = store.manifest().checkpoints.iter().next().unwrap();
    let origin = origin.clone();
    let mut stale: serde_json::Value = serde_json::from_str(checkpoint).unwrap();
    stale["incarnation"] = serde_json::json!("0".repeat(32));
    store
        .publish(&Update {
            checkpoints: BTreeMap::from([(origin.clone(), stale.to_string())]),
            versions: store.manifest().versions.clone(),
            durable_revision: store.manifest().durable_revision,
            ..Update::default()
        })
        .unwrap();
    drop(store);

    let bounded = ["--batch-sessions", "1", "--max-batches", "1"];
    let fallback = materialize_with(&home, &bounded);
    assert!(String::from_utf8_lossy(&fallback.stderr).contains(&format!(
        "full_inventory_fallback origin={origin:?} reason=index_incarnation_mismatch"
    )));
    assert_success(fallback);
    let walks = || {
        let manifest = semon_asi::read_manifest(&root).unwrap().unwrap();
        checkpoint_status(&manifest.checkpoints[&origin])
            .unwrap()
            .inventory_walks
            .unwrap()
    };
    let after_fallback = walks();
    assert_eq!(after_fallback.started, 2);
    assert_eq!(after_fallback.fallbacks, 1);
    assert_eq!(
        after_fallback.last_started_at_ms,
        after_fallback.last_fallback_at_ms
    );
    let resumed = materialize_with(&home, &bounded);
    assert!(!String::from_utf8_lossy(&resumed.stderr).contains("full_inventory_"));
    assert_success(resumed);
    assert_eq!(walks(), after_fallback);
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
    assert_eq!(one_shot.generation, 2);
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
            let checkpoint = |manifest: &semon_asi::Manifest| {
                let mut state: serde_json::Value =
                    serde_json::from_str(&manifest.checkpoints[&namespace]).unwrap();
                let walks = state
                    .as_object_mut()
                    .unwrap()
                    .remove("inventory_walks")
                    .unwrap();
                assert_eq!(walks["started"], 1);
                assert_eq!(walks["fallbacks"], 0);
                state
            };
            assert_eq!(checkpoint(&manifest), checkpoint(&one_shot));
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
    for change in ["cache receipts", "rules version"] {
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
            saved["warehouse_versions"]["targets"]["rules"] = serde_json::json!(0);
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

        if change == "cache receipts" {
            // Finish the pinned inventory first. The next incremental pass
            // admits the new source and applies the changed receipts together.
            let resumed = materialize_with(&home, &["--max-batches", "1"]);
            assert!(!String::from_utf8_lossy(&resumed.stderr).contains("full_inventory_"));
            let stdout = assert_success(resumed);
            assert!(
                stdout.contains("status=partial batches=1 more_work=true"),
                "{stdout}"
            );
            assert_eq!(
                live_session_rows(&home.root.join("state/analytics-store")).len(),
                2
            );
        }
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
fn materialize_refuses_invalid_lock_wait_before_creating_state() {
    let home = fixture::Fixture::new();
    for value in ["-1", "no"] {
        let result = materialize_with(&home, &["--lock-wait-secs", value]);
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("requires a non-negative integer")
        );
        assert!(!home.root.join("state").exists());
    }
}

#[test]
fn materialize_validates_supervisor_flags_before_creating_state() {
    let home = fixture::Fixture::new();
    for (flag, value) in [
        ("--debounce-secs", "0"),
        ("--poll-secs", "1"),
        ("--local-scan-secs", "1"),
        ("--t3-interval-secs", "1"),
        ("--antigravity-interval-secs", "1"),
        ("--thermal-sensor", "auto"),
        ("--thermal-pause-c", "75"),
        ("--thermal-resume-c", "65"),
    ] {
        let result = materialize_with(&home, &[flag, value]);
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(&format!("{flag} requires --watch"))
        );
    }
    for (args, expected) in [
        (
            vec!["--watch", "--thermal-pause-c", "75"],
            "require --thermal-sensor",
        ),
        (
            vec![
                "--watch",
                "--thermal-sensor",
                "auto",
                "--thermal-resume-c",
                "75",
            ],
            "must be less than --thermal-pause-c",
        ),
        (
            vec!["--watch", "--poll-secs", "0"],
            "requires a positive integer",
        ),
        (
            vec!["--watch", "--local-scan-secs", "0"],
            "requires a positive integer",
        ),
        (
            vec!["--watch", "--t3-interval-secs", "0"],
            "requires a positive integer",
        ),
        (
            vec!["--watch", "--antigravity-interval-secs", "0"],
            "requires a positive integer",
        ),
    ] {
        let result = materialize_with(&home, &args);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(expected));
    }
    assert!(!home.root.join("state").exists());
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
fn materialize_can_wait_for_a_busy_writer_and_reports_timeout() {
    use std::time::{Duration, Instant};

    let home = fixture::Fixture::new();
    let lock_path = home.root.join("state/analytics-store/analytics.lock");
    fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let lock = fs::File::create(lock_path).unwrap();
    lock.lock().unwrap();

    let started = Instant::now();
    let timeout = materialize_with(&home, &["--lock-wait-secs", "1"]);
    assert!(!timeout.status.success());
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(
        String::from_utf8_lossy(&timeout.stderr)
            .contains("Another process is writing local analytics")
    );
    assert!(!home.root.join("state/index.sqlite3").exists());

    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            lock.unlock().unwrap();
        });
        assert_success(materialize_with(&home, &["--lock-wait-secs", "5"]));
    });
    assert_eq!(
        live_session_rows(&home.root.join("state/analytics-store")).len(),
        2
    );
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
        "--lock-wait-secs SECS",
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
    let identity_path = state.join("analytics-namespace");
    let mut identity: serde_json::Value =
        serde_json::from_slice(&fs::read(&identity_path).unwrap()).unwrap();
    fs::remove_file(&identity_path).unwrap();
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported or inconsistent"));
    assert_eq!(fs::read(&manifest).unwrap(), before);
    assert!(!identity_path.exists());

    identity["namespace"] = format!("origin-{}", "f".repeat(64)).into();
    let foreign_identity = serde_json::to_vec(&identity).unwrap();
    fs::write(&identity_path, &foreign_identity).unwrap();
    let output = materialize(&home);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(
        "Local analytics do not match the requested enrollment; existing data was preserved."
    ));
    assert_eq!(fs::read(manifest).unwrap(), before);
    assert_eq!(fs::read(identity_path).unwrap(), foreign_identity);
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
            analytics.join("dim_session/g999999.parquet"),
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

#[test]
fn migration_command_refuses_overlapping_store_roots() {
    let fixture = fixture::Fixture::new();
    let store = fixture.root.join("store");
    fs::create_dir(&store).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_semon"))
        .args(["analytics", "migrate-v9-to-v10", "--from"])
        .arg(&store)
        .arg("--to")
        .arg(store.join("nested"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("source and destination overlap"));
    assert!(!store.join("nested").exists());
}

#[test]
fn only_complete_materialization_advances_the_watermark() {
    use semon_asi::store::MaterializeWatermark;

    let home = fixture::Fixture::new();
    let root = home.root.join("state/analytics-store");
    let path = root.join("analytics/materialize-watermark.json");
    let manifest = || semon_asi::read_manifest(&root).unwrap().unwrap();
    let watermark = || {
        MaterializeWatermark::matched(&root, &manifest())
            .unwrap()
            .unwrap()
    };

    assert_success(materialize(&home));
    let first = watermark();
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert_success(materialize(&home));
    let quiet = watermark();
    assert_eq!(first.manifest_generation, quiet.manifest_generation);
    assert!(first.as_of_ms < quiet.as_of_ms);
    let complete = fs::read(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let lock = semon_asi::WriterLock::acquire(&root).unwrap();
    assert!(!materialize(&home).status.success());
    assert_eq!(fs::read(&path).unwrap(), complete);
    drop(lock);
    for native_id in [
        "00000000-0000-4000-8000-000000000008",
        "00000000-0000-4000-8000-000000000009",
        "00000000-0000-4000-8000-000000000010",
    ] {
        add_claude_session(&home, "configured-claude", native_id);
    }
    let partial = assert_success(materialize_with(
        &home,
        &["--batch-sessions", "1", "--max-batches", "1"],
    ));
    assert!(partial.contains("more_work=true"), "{partial}");
    let mut deferred = MaterializeWatermark::read(&root).unwrap().unwrap();
    assert!(deferred.partial_drain_deferred);
    deferred.partial_drain_deferred = false;
    assert_eq!(deferred, quiet);
    assert!(
        MaterializeWatermark::matched(&root, &manifest())
            .unwrap()
            .is_none()
    );
    assert_success(materialize(&home));
    assert!(!watermark().partial_drain_deferred);
}

#[cfg(feature = "asi-query")]
#[test]
fn standalone_t3_commit_requalifies_spend_before_the_next_session_poll() {
    use std::time::{Duration, Instant};

    use semon_asi::store::MaterializeWatermark;

    let home = fixture::Fixture::new();
    home.write("machine-id", b"11111111111111111111111111111111\n");
    let root = home.root.join("state/analytics-store");
    let snapshot_path = root.join("analytics/published/spend/today-utc.json");
    let db = rusqlite::Connection::open(home.root.join("t3.sqlite3")).unwrap();
    db.execute_batch(include_str!(
        "../../../tests/fixtures/compatibility/t3-telemetry.sql"
    ))
    .unwrap();

    let mut watcher = materialize_command(&home, "state/index.json")
        .env("SEMON_PRICING_REFRESH", "off")
        .args([
            "--watch",
            "--t3-db",
            "t3.sqlite3",
            "--t3-interval-secs",
            "2",
            "--local-scan-secs",
            "300",
            "--poll-secs",
            "300",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let changed = (|| -> Option<u64> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !snapshot_path.exists() {
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let before = semon_asi::read_manifest(&root).ok()??;
        db.execute(
            "UPDATE orchestration_v2_projection_threads SET updated_at = '2026-12-02T03:00:00Z'
             WHERE thread_id = 'thread-codex'",
            [],
        )
        .ok()?;

        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let manifest = semon_asi::read_manifest(&root).ok()??;
            if manifest.generation > before.generation
                && MaterializeWatermark::matched(&root, &manifest)
                    .ok()
                    .flatten()
                    .is_some()
            {
                return Some(manifest.generation);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    })();
    let _ = watcher.kill();
    watcher.wait().unwrap();
    let generation = changed.expect("T3 commit did not requalify before the session poll");

    assert_success(materialize_with(&home, &["--publish-spend"]));
    let published: serde_json::Value =
        serde_json::from_slice(&fs::read(snapshot_path).unwrap()).unwrap();
    assert!(published["manifest_generation"].as_u64().unwrap() >= generation);
}
