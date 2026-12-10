//! Drive the supervised writer against synthetic local and receiver inputs.
#![cfg(unix)]

#[path = "../../../tests/support/native_home_cli.rs"]
mod fixture;

use std::{
    fs::{self, File},
    io,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant},
};

use semon_push::{
    receiver::{T3_TELEMETRY_FILE, WAKE_FILE, WakeSignal},
    wire::{T3_TELEMETRY_VERSION, T3TelemetryPush},
};

const REMOTE: &str = "machine-aaaaaaaaaaaaaaaa";
const SESSIONS: &str = "WATCHDOG=1\nSTATUS=materializing sessions";
const SESSIONS_FINISHED: &str = "WATCHDOG=1\nSTATUS=sessions finished";
const CHECKING: &str = "WATCHDOG=1\nSTATUS=checking inputs";

fn last_session_pass(output: &str) -> &str {
    output
        .lines()
        .rfind(|line| line.starts_with("semon analytics materialize: session_pass "))
        .expect("session pass diagnostics")
}

fn pass_count(pass: &str, name: &str) -> usize {
    pass.split_ascii_whitespace()
        .filter_map(|field| field.split_once('='))
        .find(|(key, _)| *key == name)
        .unwrap_or_else(|| panic!("missing {name} in {pass}"))
        .1
        .parse()
        .unwrap()
}

struct Daemon {
    child: Child,
    notify: UnixDatagram,
    log: PathBuf,
    _socket_dir: tempfile::TempDir,
}

impl Daemon {
    fn start(mut command: Command, root: &Path) -> Self {
        let socket_dir = tempfile::tempdir().unwrap();
        let socket = socket_dir.path().join("notify");
        let notify = UnixDatagram::bind(&socket).unwrap();
        let log = root.join("materialize.log");
        let output = File::create(&log).unwrap();
        let child = command
            .env("NOTIFY_SOCKET", socket)
            .env("WATCHDOG_USEC", "300000")
            .env("SEMON_PRICING_REFRESH", "off")
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self {
            child,
            notify,
            log,
            _socket_dir: socket_dir,
        }
    }

    fn receive(&self, until: Instant) -> Option<String> {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        self.notify.set_read_timeout(Some(remaining)).unwrap();
        let mut bytes = [0; 512];
        match self.notify.recv(&mut bytes) {
            Ok(size) => Some(String::from_utf8(bytes[..size].to_vec()).unwrap()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                None
            }
            Err(error) => panic!("notify socket: {error}"),
        }
    }

    fn wait_for(&self, expected: &str) {
        self.wait_until(expected, Instant::now() + Duration::from_secs(30));
    }

    fn wait_until(&self, expected: &str, until: Instant) {
        while let Some(message) = self.receive(until) {
            if message == expected {
                return;
            }
        }
        panic!("missing {expected:?}\n{}", self.output());
    }

    fn assert_sessions_idle(&self) {
        let until = Instant::now() + Duration::from_secs(3);
        while let Some(message) = self.receive(until) {
            assert_ne!(
                message,
                SESSIONS,
                "unexpected session pass\n{}",
                self.output()
            );
        }
    }

    fn output(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }

    fn terminate(mut self) -> String {
        // SAFETY: the test signals only its own child process.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) },
            0
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        self.wait_until("STOPPING=1", deadline);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{}", self.output());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit: {}",
                self.output()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        self.output()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn receiver(home: &fixture::Fixture, machines: serde_json::Value) -> PathBuf {
    home.write(
        "received/enrollment/registry.json",
        serde_json::json!({
            "format": semon_sessions::received_registry::RECEIVER_FORMAT,
            "machines": machines,
        })
        .to_string()
        .as_bytes(),
    );
    home.root.join("received")
}

fn watch_command(home: &fixture::Fixture) -> Command {
    let mut command = home.command(env!("CARGO_BIN_EXE_semon"));
    command
        .args([
            "analytics",
            "materialize",
            "--all",
            "--watch",
            "--proc-root",
        ])
        .arg(home.root.join("empty-proc"))
        .arg("--cache")
        .arg(home.root.join("state/index.json"));
    command
}

fn command(home: &fixture::Fixture, receiver: &Path) -> Command {
    let mut command = watch_command(home);
    command.arg("--machines").arg(receiver);
    command
}

fn signal(dir: &Path, sessions: u64, t3: u64) {
    let temporary = dir.join(".fixture-wake");
    fs::write(
        &temporary,
        serde_json::to_vec(&WakeSignal {
            epoch: 1,
            sessions,
            t3,
        })
        .unwrap(),
    )
    .unwrap();
    fs::rename(temporary, dir.join(WAKE_FILE)).unwrap();
}

const LOCAL_CODEX_SESSION: &str = "00000000-0000-4000-8000-000000000003";

fn write_codex_rollout(home: &fixture::Fixture) {
    let relative = format!(
        "configured-codex/sessions/2026/12/04/rollout-2026-12-04T07-49-53-{LOCAL_CODEX_SESSION}.jsonl"
    );
    let rollout = include_str!(
        "../../../tests/fixtures/compatibility/codex-0.159.0-alpha.3/initial-rollout.jsonl"
    )
    .replace("native-codex-compat", LOCAL_CODEX_SESSION)
    .replace("2026-10-03", "2026-12-04")
    .replace("1791013793", "1796370593");
    home.write(&relative, rollout.as_bytes());
}

#[test]
fn local_watcher_wakes_on_jsonl_and_zst_without_wake_file_and_stays_idle() {
    let home = fixture::Fixture::new();
    let mut command = watch_command(&home);
    command.args([
        "--poll-secs",
        "300",
        "--debounce-secs",
        "1",
        "--local-scan-secs",
        "1",
    ]);
    let daemon = Daemon::start(command, &home.root);
    daemon.wait_for("READY=1\nSTATUS=ready");
    daemon.wait_for(SESSIONS_FINISHED);

    let store = home.root.join("state/analytics-store");
    let initial = semon_asi::read_manifest(&store)
        .unwrap()
        .unwrap()
        .generation;
    daemon.assert_sessions_idle();
    assert_eq!(
        initial,
        semon_asi::read_manifest(&store)
            .unwrap()
            .unwrap()
            .generation
    );

    write_codex_rollout(&home);
    let until = Instant::now() + Duration::from_secs(8);
    daemon.wait_until(SESSIONS, until);
    daemon.wait_until(SESSIONS_FINISHED, until);
    let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
    assert!(
        semon_asi::store::MaterializeWatermark::matched(&store, &manifest)
            .unwrap()
            .is_some()
    );
    assert!(manifest.generation > initial);
    assert!(
        semon_asi::read_live_map(&store, &manifest)
            .unwrap()
            .keys()
            .any(|key| key.ends_with(&format!("/codex/{LOCAL_CODEX_SESSION}")))
    );
    let output = daemon.output();
    let pass = last_session_pass(&output);
    let count = |name| pass_count(pass, name);
    assert_eq!(count("qualifications"), 1, "{pass}");
    assert_eq!(count("writers_opened"), 1, "{pass}");
    assert!(count("admission_unchanged") > 0, "{pass}");
    assert!(
        count("admission_unchanged_check_ms") <= count("admission_check_ms"),
        "{pass}"
    );
    assert!(count("admission_scans") > 0, "{pass}");
    assert!(count("input_changes") > 0, "{pass}");
    assert!(count("rollup_new_fragments") > 0, "{pass}");
    assert!(
        count("rollup_reused_fragment_ms") + count("rollup_new_fragment_ms") <= count("rollup_ms"),
        "{pass}"
    );
    assert!(pass.contains("compaction_attempted=true"), "{pass}");
    assert!(
        !pass.contains('/') && !pass.contains(LOCAL_CODEX_SESSION),
        "{pass}"
    );

    // A Zstandard frame containing one JSONL line. Only the wake is under test.
    home.write(
        "configured-codex/archived_sessions/rollout.jsonl.zst",
        b"\x28\xb5\x2f\xfd\x20\x03\x19\x00\x00{}\n",
    );
    let until = Instant::now() + Duration::from_secs(8);
    daemon.wait_until(SESSIONS, until);
    daemon.wait_until(SESSIONS_FINISHED, until);
    daemon.assert_sessions_idle();
    daemon.terminate();
}

#[test]
fn no_local_skips_local_watcher() {
    let home = fixture::Fixture::new();
    let receiver = receiver(&home, serde_json::json!([]));
    let mut command = command(&home, &receiver);
    command.args([
        "--no-local",
        "--poll-secs",
        "300",
        "--debounce-secs",
        "0",
        "--local-scan-secs",
        "1",
    ]);
    let daemon = Daemon::start(command, &home.root);
    daemon.wait_for("READY=1\nSTATUS=ready");
    daemon.wait_for(SESSIONS_FINISHED);
    write_codex_rollout(&home);
    daemon.assert_sessions_idle();
    daemon.terminate();
}

#[test]
fn debounce_coalesces_pushes_and_a_wake_during_work_gets_another_pass() {
    let home = fixture::Fixture::new();
    let receiver = receiver(&home, serde_json::json!([]));
    signal(&receiver, 0, 0);
    let mut command = command(&home, &receiver);
    command.args([
        "--no-local",
        "--debounce-secs",
        "4",
        "--lock-wait-secs",
        "10",
    ]);
    let daemon = Daemon::start(command, &home.root);
    daemon.wait_for("READY=1\nSTATUS=ready");
    daemon.wait_for(SESSIONS_FINISHED);

    // Holding the same lock an export would use keeps the next pass in flight.
    let root = home.root.join("state/analytics-store");
    let lock = semon_asi::store::WriterLock::acquire(&root).unwrap();
    signal(&receiver, 1, 0);
    daemon.wait_for(CHECKING);
    daemon.wait_for(CHECKING);
    signal(&receiver, 2, 0);
    daemon.wait_for(SESSIONS);
    signal(&receiver, 3, 0);
    drop(lock);
    daemon.wait_for(SESSIONS_FINISHED);
    daemon.wait_for(SESSIONS);
    daemon.wait_for(SESSIONS_FINISHED);

    let until = Instant::now() + Duration::from_secs(5);
    while let Some(message) = daemon.receive(until) {
        assert_ne!(message, SESSIONS, "a coalesced wake started an extra pass");
    }
    daemon.terminate();
}

#[test]
fn watch_pass_gives_each_origin_one_batch_and_defers_compaction_when_partial() {
    let peer = "machine-bbbbbbbbbbbbbbbb";
    for bounded_input in [false, true] {
        let home = fixture::Fixture::new();
        home.write("empty-proc/sys/kernel/hostname", b"fixture-local\n");
        let receiver = receiver(
            &home,
            serde_json::json!([
                {"id": REMOTE, "directory": REMOTE},
                {"id": peer, "directory": peer},
            ]),
        );
        let log = "projects/fixture/00000000-0000-4000-8000-000000000001.jsonl";
        let transcript = fs::read(home.claude.join(log)).unwrap();
        for (id, identity) in [(REMOTE, "a"), (peer, "b")] {
            let facts = semon_sessions::Facts {
                version: semon_sessions::FACTS_VERSION,
                hostname: format!("fixture-{identity}"),
                host_id: Some(format!("host-id:{}", identity.repeat(64))),
                ..Default::default()
            };
            let remote = format!("received/machines/{id}");
            home.write(
                &format!("{remote}/facts.json"),
                &serde_json::to_vec(&facts).unwrap(),
            );
            home.write(&format!("{remote}/claude/{log}"), &transcript);
        }

        let mut command = command(&home, &receiver);
        if bounded_input {
            command.args(["--batch-sessions", "1", "--batch-steps", "1"]);
        }
        let daemon = Daemon::start(command, &home.root);
        daemon.wait_for(SESSIONS_FINISHED);
        if bounded_input {
            daemon.wait_for(SESSIONS_FINISHED);
        }
        let store = home.root.join("state/analytics-store");
        let manifest = semon_asi::read_manifest(&store).unwrap().unwrap();
        assert!(
            semon_asi::store::MaterializeWatermark::matched(&store, &manifest)
                .unwrap()
                .is_some(),
            "{}",
            daemon.output()
        );
        let output = daemon.terminate();
        if bounded_input {
            assert!(
                output.lines().any(|line| {
                    line.starts_with("semon analytics materialize: session_pass ")
                        && line.contains("batches=3 more_work=true")
                        && line.contains("compaction_attempted=false")
                }),
                "{output}"
            );
            assert!(
                output.contains("compaction_deferred batches=3 more_work=true"),
                "{output}"
            );
            assert!(
                output.contains("status=partial batches=3 more_work=true skipped=0"),
                "{output}"
            );
            assert!(
                output.contains("status=complete batches=1 more_work=false skipped=0"),
                "{output}"
            );
        } else {
            assert!(
                output.contains("status=complete batches=3 more_work=false skipped=0"),
                "{output}"
            );
            assert!(!output.contains("more_work=true"), "{output}");
        }
    }
}

#[test]
fn term_interrupts_the_writer_lock_wait() {
    let home = fixture::Fixture::new();
    let lock =
        semon_asi::store::WriterLock::acquire(&home.root.join("state/analytics-store")).unwrap();
    let mut command = watch_command(&home);
    command.args(["--lock-wait-secs", "30"]);
    let daemon = Daemon::start(command, &home.root);
    daemon.wait_for("WATCHDOG=1\nSTATUS=materializing sessions machine=local");
    daemon.terminate();
    drop(lock);
}

#[test]
fn an_active_t3_sqlite_query_pings_the_watchdog_and_handles_term() {
    let home = fixture::Fixture::new();
    let t3 = home.root.join("slow.sqlite");
    rusqlite::Connection::open(&t3)
        .unwrap()
        .execute_batch(concat!(
            include_str!("../../../tests/fixtures/compatibility/t3-telemetry.sql"),
            "ALTER TABLE projection_projects RENAME TO projects;
         CREATE VIEW projection_projects AS
         SELECT project_id, (
            WITH RECURSIVE work(n) AS (
                SELECT 1 UNION ALL SELECT n+1 FROM work WHERE n < 1000000000
            ) SELECT CAST(sum(n) AS TEXT) || title FROM work
         ) AS title, workspace_root FROM projects;"
        ))
        .unwrap();
    let mut command = watch_command(&home);
    command.arg("--t3-db").arg(t3);
    let daemon = Daemon::start(command, &home.root);
    let active = "WATCHDOG=1\nSTATUS=materializing T3 telemetry machine=local";
    daemon.wait_for(active);
    daemon.wait_for(active);
    daemon.wait_for(active);
    daemon.terminate();
}

#[test]
fn hot_writer_keeps_its_watchdog_alive_and_commits_after_cooling() {
    let home = fixture::Fixture::new();
    let receiver = receiver(&home, serde_json::json!([]));
    let sensor = home.root.join("temp");
    fs::write(&sensor, "80000\n").unwrap();
    let mut command = command(&home, &receiver);
    command.arg("--thermal-sensor").arg(&sensor);
    let daemon = Daemon::start(command, &home.root);
    daemon.wait_for("READY=1\nSTATUS=ready");
    daemon.wait_for("WATCHDOG=1\nSTATUS=thermal_paused temp=80C");

    let root = home.root.join("state/analytics-store");
    assert!(semon_asi::read_manifest(&root).unwrap().is_none());
    fs::write(&sensor, "70000\n").unwrap();
    daemon.wait_for("WATCHDOG=1\nSTATUS=thermal_paused temp=70C");
    assert!(semon_asi::read_manifest(&root).unwrap().is_none());
    fs::write(&sensor, "60000\n").unwrap();
    daemon.wait_for(SESSIONS_FINISHED);
    let manifest = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert!(
        !semon_asi::read_live_map(&root, &manifest)
            .unwrap()
            .is_empty()
    );
    daemon.terminate();
}

#[test]
fn one_daemon_runs_all_three_legs_and_t3_pushes_use_the_received_only_path() {
    let home = fixture::Fixture::new();
    home.write("empty-proc/sys/kernel/hostname", b"fixture-local\n");
    let receiver = receiver(
        &home,
        serde_json::json!([
            {"id": REMOTE, "directory": REMOTE, "owner_name": "Remote fixture"}
        ]),
    );
    let remote = format!("received/machines/{REMOTE}");
    let facts = serde_json::to_vec(&semon_sessions::Facts {
        version: semon_sessions::FACTS_VERSION,
        hostname: "fixture-remote".into(),
        host_id: Some(format!("host-id:{}", "a".repeat(64))),
        ..Default::default()
    })
    .unwrap();
    home.write(&format!("{remote}/facts.json"), &facts);
    signal(&receiver, 0, 0);

    let t3 = home.root.join("statev2.sqlite");
    rusqlite::Connection::open(&t3)
        .unwrap()
        .execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-telemetry.sql"
        ))
        .unwrap();
    let conversations = home.root.join("conversations");
    fs::create_dir(&conversations).unwrap();
    rusqlite::Connection::open(conversations.join("fixture-cascade+.db"))
        .unwrap()
        .execute_batch(include_str!("../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/conversations/fixture-cascade+.db.sql"))
        .unwrap();

    let mut command = command(&home, &receiver);
    command
        .args(["--debounce-secs", "0", "--t3-db"])
        .arg(&t3)
        .arg("--antigravity-conversations")
        .arg(conversations)
        .args(["--t3-provider-instance", "local-ag-instance"]);
    let daemon = Daemon::start(command, &home.root);
    daemon.wait_for("READY=1\nSTATUS=ready");
    daemon.wait_for("WATCHDOG=1\nSTATUS=T3 telemetry finished machine=local");
    daemon.wait_for("WATCHDOG=1\nSTATUS=managed Antigravity finished");
    daemon.wait_for(SESSIONS_FINISHED);
    let root = home.root.join("state/analytics-store");
    let manifest = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert_eq!(manifest.schema_version, 10);
    assert!(
        semon_asi::read_live_map(&root, &manifest)
            .unwrap()
            .keys()
            .any(|key| key.ends_with("/antigravity/fixture-cascade%2B"))
    );
    let telemetry_path = format!("{remote}/{T3_TELEMETRY_FILE}");
    let telemetry = serde_json::to_vec(&T3TelemetryPush {
        version: T3_TELEMETRY_VERSION,
        observed_at_ms: 1,
        snapshot: Default::default(),
    })
    .unwrap();
    fs::rename(&t3, home.root.join("offline.sqlite")).unwrap();
    home.write(&telemetry_path, &telemetry);
    signal(&receiver, 0, 1);
    let wake = fs::read(receiver.join(WAKE_FILE)).unwrap();
    daemon.wait_for(&format!(
        "WATCHDOG=1\nSTATUS=T3 telemetry finished machine={REMOTE}"
    ));
    let manifest = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert_eq!(
        manifest.t3_snapshots["Remote fixture"]
            .enrollment_id
            .as_deref(),
        Some(REMOTE)
    );
    let output = daemon.terminate();
    assert!(!output.to_lowercase().contains("writer busy"), "{output}");
    assert_eq!(fs::read(receiver.join(WAKE_FILE)).unwrap(), wake);
    assert_eq!(
        fs::read(home.root.join(&telemetry_path)).unwrap(),
        telemetry
    );
    assert_eq!(
        fs::read(home.root.join(format!("{remote}/facts.json"))).unwrap(),
        facts
    );
    assert_eq!(
        fs::read_dir(receiver.join("machines").join(REMOTE))
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn received_antigravity_wake_materializes_under_no_local_without_t3() {
    use semon_push::receiver::{Endpoint, Receiver};
    use serde_json::json;

    let home = fixture::Fixture::new();
    let receiver_dir = receiver(&home, json!([{"id": REMOTE, "directory": REMOTE}]));
    let namespace = format!("origin-{}", "a".repeat(64));
    let uid = format!("{namespace}/antigravity/fixture-conversation");
    home.write(
        &format!("received/machines/{REMOTE}/facts.json"),
        &serde_json::to_vec(&semon_sessions::Facts {
            version: semon_sessions::FACTS_VERSION,
            hostname: "fixture".into(),
            analytics_namespace: Some(namespace.clone()),
            ..Default::default()
        })
        .unwrap(),
    );
    signal(&receiver_dir, 0, 0);
    let mut command = command(&home, &receiver_dir);
    command.args(["--no-local", "--debounce-secs", "0", "--poll-secs", "300"]);
    let daemon = Daemon::start(command, &home.root);
    daemon.wait_for("READY=1\nSTATUS=ready");
    daemon.wait_for(SESSIONS_FINISHED);

    let receiver = Receiver::new(&receiver_dir).unwrap();
    let request = json!({
        "version": 1,
        "watermark": "2026-01-01T00:02:00Z",
        "runs": [{
            "session_uid": uid,
            "run_id": "fixture-run",
            "thread_id": "fixture-thread",
            "provider_instance_id": "fixture-provider",
            "started_at": "2026-01-01T00:00:00Z",
            "ended_at": null,
            "duration_ms": null,
            "selected_model": null,
            "turn_uid": null,
            "executed_model": null,
            "updated_at": "2026-01-01T00:01:00Z"
        }],
        "transcript_steps": [{
            "session_uid": uid,
            "step_index": 4,
            "observed_at": "2026-01-01T00:00:01Z",
            "step_kind": "checkpoint",
            "executed_model": null,
            "input_tokens": null,
            "cache_read_tokens": null,
            "output_tokens": null,
            "cache_write_tokens": null,
            "reasoning_tokens": null,
            "provider": "google",
            "model_alias": null,
            "speed": null,
            "service_tier": "standard",
            "prompt_size_tokens": null
        }]
    });
    let post = |request: &serde_json::Value| {
        let reply = receiver.handle(
            REMOTE,
            Endpoint::AntigravityTelemetry,
            &serde_json::to_vec(request).unwrap(),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(reply.body["watermark"], request["watermark"]);
    };
    post(&request);
    signal(&receiver_dir, 1, 0);
    daemon.wait_for(SESSIONS_FINISHED);

    let output = daemon.output();
    let pass = last_session_pass(&output);
    assert_eq!(pass_count(pass, "writer_open_rollup_days"), 1, "{pass}");
    assert_eq!(pass_count(pass, "rollup_days"), 0, "{pass}");
    assert!(
        pass_count(pass, "writer_open_rollup_ms") <= pass_count(pass, "writer_open_ms"),
        "{pass}"
    );

    let root = home.root.join("state/analytics-store");
    let first = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert!(first.t3_snapshots.is_empty());
    assert_eq!(first.origin_identities.len(), 1);
    let (origin, identity) = first.origin_identities.first_key_value().unwrap();
    assert_eq!(
        identity.analytics_namespace.as_deref(),
        Some(namespace.as_str())
    );
    let live = semon_asi::read_live_map(&root, &first).unwrap();
    assert_eq!(live.len(), 1);
    assert!(live.contains_key(&format!("{origin}/antigravity/fixture-conversation")));
    let partitions = semon_asi::store::read_partitions(&root, &first).unwrap();
    for table in ["fact_antigravity_run", "fact_antigravity_transcript_step"] {
        assert_eq!(
            partitions
                .values()
                .flat_map(|part| &part.files)
                .filter(|file| file.table == table)
                .map(|file| file.rows)
                .sum::<u64>(),
            1
        );
    }

    let mut completed = request;
    completed["watermark"] = json!("2026-01-01T00:03:00Z");
    completed["runs"][0]["ended_at"] = json!("2026-01-01T00:02:00Z");
    completed["runs"][0]["duration_ms"] = json!(120_000);
    completed["runs"][0]["updated_at"] = json!("2026-01-01T00:02:00Z");
    completed["transcript_steps"] = json!([]);
    post(&completed);
    signal(&receiver_dir, 2, 0);
    daemon.wait_for(SESSIONS_FINISHED);

    let last = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert!(last.generation > first.generation);
    assert!(last.t3_snapshots.is_empty());
    assert!(last.source_missing.is_empty());
    let live_after = semon_asi::read_live_map(&root, &last).unwrap();
    assert_eq!(
        live.keys().collect::<Vec<_>>(),
        live_after.keys().collect::<Vec<_>>()
    );
    let output = daemon.terminate();
    assert!(
        !output.contains("invalid Antigravity telemetry"),
        "{output}"
    );
}
