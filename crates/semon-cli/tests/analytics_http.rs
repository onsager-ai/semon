#![cfg(feature = "asi-query")]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Days, Utc};
use semon_asi::{
    Clock, Store, SystemClock,
    projection::t3::{InteractionHour, Snapshot, Wait},
    publish::publish_t3_snapshot,
    schema::ASI_SCHEMA_VERSION,
};
use serde_json::{Value, json};

#[cfg(unix)]
#[test]
fn warm_worker_recovers_after_timeout_and_query_error() {
    use semon_asi::query::{Request, WorkerPool};

    let home = fixture::Fixture::new();
    let cache = home.root.join("state/index.json");
    successful(
        home.command(SEMON)
            .args(["analytics", "materialize", "--all", "--cache"])
            .arg(&cache)
            .env("SEMON_PRICING_REFRESH", "off")
            .output()
            .unwrap(),
    );
    let root = home.root.join("state/analytics-store");
    let prepared = WorkerPool::with_capacity(1);
    let mut count = Request::new("SELECT COUNT(*) >= 0 FROM fact_step");
    count.timeout_ms = 20_000;
    prepared
        .prewarm(
            Path::new(SEMON),
            Some((root.as_path(), vec![count.query.clone()])),
        )
        .unwrap();
    assert!(prepared.is_ready());
    assert_eq!(
        prepared.run(Path::new(SEMON), &root, &count).unwrap().rows,
        vec![vec![json!(true)]]
    );
    drop(prepared);

    let workers = WorkerPool::default();
    let query = |request| workers.run(Path::new(SEMON), &root, &request);
    let good = || query(Request::new("SELECT 42")).unwrap().rows;
    assert!(!workers.is_ready());
    assert_eq!(good(), vec![vec![json!(42)]]);
    assert!(workers.is_ready());

    let mut slow = Request::new(
        "WITH n AS (SELECT * FROM (VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10)) t(i))
         SELECT sum(a.i * b.i * c.i * d.i * e.i * f.i * g.i * h.i)
         FROM n a, n b, n c, n d, n e, n f, n g, n h",
    );
    slow.timeout_ms = 25;
    assert_eq!(query(slow).unwrap_err().error.code, "query_timeout");
    assert_eq!(good(), vec![vec![json!(42)]]);

    assert!(query(Request::new("SELECT * FROM nonexistent_table")).is_err());
    assert_eq!(good(), vec![vec![json!(42)]]);
}

#[test]
fn t3_reports_read_daily_shards_and_retain_old_open_tasks() {
    let home = fixture::Fixture::new();
    let cache = home.root.join("state/index.json");
    let root = home.root.join("state/analytics-store");
    let path = home.root.join("t3.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(include_str!(
        "../../../tests/fixtures/compatibility/t3-telemetry.sql"
    ))
    .unwrap();
    db.execute_batch(
        "DELETE FROM orchestration_v2_projection_messages;
         DELETE FROM orchestration_v2_projection_runtime_requests;",
    )
    .unwrap();
    let now = SystemClock.now_ms();
    let insert = |id: &str, days: i64, footer: &str| {
        let at = DateTime::<Utc>::from_timestamp_millis(now - days * DAY_MS - 60_000)
            .unwrap()
            .to_rfc3339();
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES
                 (?1, 'thread-codex', 'user', ?2, '{}', ?3)",
            rusqlite::params![id, at, footer],
        )
        .unwrap();
    };
    for days in 0..120 {
        insert(&format!("status-{days}"), days, "-- WB_MSG kind=status");
    }
    insert("open", 100, "-- WB_MSG kind=task id=fixture:open");
    insert("closed", 81, "-- WB_MSG kind=task id=fixture:closed");
    insert("result", 80, "-- WB_MSG kind=result re=fixture:closed");
    drop(db);

    successful(
        home.command(SEMON)
            .args(["analytics", "materialize", "--all", "--cache"])
            .arg(&cache)
            .arg("--t3-db")
            .arg(&path)
            .env(
                "AGENT_WORKBENCH_STATE_HOME",
                home.root.join("fixture-state"),
            )
            .env("SEMON_PRICING_REFRESH", "off")
            .output()
            .unwrap(),
    );
    let hot = std::fs::read(root.join("local-t3-telemetry.json")).unwrap();
    assert!(hot.len() <= 4_500_000);
    let hot: Snapshot = serde_json::from_slice(&hot).unwrap();
    assert!(hot.wb_messages.iter().any(|row| row.message_id == "open"));
    assert!(!hot.wb_messages.iter().any(|row| row.message_id == "closed"));

    let (receiver, cookie) = Receiver::start_local(&home, &cache);
    let get = |path| {
        let reply =
            receiver.request_with_headers("GET", path, &receiver.address, [cookie.as_str()]);
        assert_eq!(reply.status, 200, "{}", reply.body);
        reply.body
    };
    let communication = get("/api/analytics/communication?days=60");
    assert_eq!(communication["summary"]["current"]["messages"], 60);
    assert_eq!(communication["summary"]["prior"]["messages"], 63);
    let report = get("/api/analytics/tasks?days=90");
    let tasks = report["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["status"], "done");
    assert_eq!(tasks[1]["status"], "open");
}

// Exercises the same query worker, snapshot loader and auth entry points as the Viewer.
#[test]
fn task_and_communication_reports_join_three_body_free_hosts() {
    use semon_asi::projection::t3::{Run, Thread, WbMessage};
    use semon_push::{
        receiver::T3_TELEMETRY_FILE,
        wire::{T3_TELEMETRY_VERSION, T3TelemetryPush},
    };

    let home = fixture::Fixture::new();
    let cache = home.root.join("state/index.json");
    let root = home.root.join("state/analytics-store");
    let dir = home.root.join("receiver");
    successful(
        home.command(SEMON)
            .args(["analytics", "materialize", "--all", "--cache"])
            .arg(&cache)
            .env("SEMON_PRICING_REFRESH", "off")
            .output()
            .unwrap(),
    );
    let now = SystemClock.now_ms();
    let opened = now - HOUR_MS;
    let minute = 60_000;
    let local_host = semon_sessions::observed_local_hostname(&semon_sessions::Options::default())
        .unwrap_or_else(|| "localhost".to_owned())
        .to_ascii_lowercase();
    let message =
        |id: &str, thread: &str, kind: &str, wb: Option<&str>, re: Option<&str>, time| WbMessage {
            message_id: id.to_owned(),
            thread_id: thread.to_owned(),
            observed_at: time,
            kind: kind.to_owned(),
            wb_id: wb.map(str::to_owned),
            re: re.map(str::to_owned),
            from_env: None,
            from_thread: None,
            sender_thread_id: None,
            footer_sent_at: None,
            eta_at: None,
            goal_id: None,
        };
    let thread = |id: &str, parent: Option<&str>| Thread {
        thread_id: id.to_owned(),
        project_id: "fixture-project".to_owned(),
        parent_thread_id: parent.map(str::to_owned),
        root_thread_id: Some(parent.unwrap_or(id).to_owned()),
        relationship_to_parent: None,
        repo_key: "fixture/repo".to_owned(),
        project_title: None,
        workspace_root: Some("/fixture/repo".to_owned()),
        created_at: opened,
        updated_at: now,
    };
    let mut task = message("opening", "manager", "task", Some("task-a"), None, opened);
    task.eta_at = Some(opened + 10 * minute);
    task.goal_id = Some("weekly-1".into());
    let run = Run {
        run_id: "worker-run".into(),
        thread_id: "worker".into(),
        ordinal: 1,
        provider: "codex".into(),
        provider_instance_id: None,
        native_session_id: None,
        status: "completed".into(),
        selected_model: None,
        executed_model: None,
        requested_at: opened - 3 * minute,
        started_at: Some(opened - 2 * minute),
        completed_at: Some(opened + 50 * minute),
    };
    let spend_run = Run {
        run_id: "spend-run".into(),
        thread_id: "spend-worker".into(),
        ordinal: 1,
        provider: "codex".into(),
        provider_instance_id: None,
        native_session_id: Some("00000000-0000-4000-8000-000000000002".into()),
        status: "completed".into(),
        selected_model: None,
        executed_model: None,
        requested_at: opened - 10 * minute,
        started_at: Some(opened - 10 * minute),
        completed_at: Some(opened - 5 * minute),
    };
    let local = Snapshot {
        threads: vec![
            thread("manager", None),
            thread("worker", Some("manager")),
            thread("spend-worker", Some("manager")),
        ],
        runs: vec![run, spend_run],
        wb_messages: vec![
            task,
            message(
                "prefix",
                "manager",
                "result",
                None,
                Some("task"),
                opened + minute,
            ),
        ],
        ..Snapshot::default()
    };
    let mut revise = message(
        "revise",
        "chief",
        "status",
        None,
        Some("task-a"),
        opened + 4 * minute,
    );
    revise.eta_at = Some(opened + 20 * minute);
    revise.from_thread = Some("manager".into());
    let mut request = message(
        "request",
        "chief",
        "decision-request",
        Some("request-a"),
        Some("task-a"),
        opened + 5 * minute,
    );
    request.from_thread = Some("manager".into());
    let mut routine = message(
        "routine",
        "chief",
        "status",
        None,
        None,
        opened + 6 * minute,
    );
    routine.from_thread = Some("manager".into());
    let prior = message("prior", "chief", "status", None, None, opened - 8 * DAY_MS);
    let remote_chief = Snapshot {
        threads: vec![thread("chief", None)],
        waits: vec![
            Wait {
                request_id: "answered".into(),
                thread_id: "chief".into(),
                run_id: None,
                kind: "user_input".into(),
                status: "resolved".into(),
                has_answers: true,
                issued_at: opened + 7 * minute,
                resolved_at: Some(opened + 8 * minute),
            },
            Wait {
                request_id: "pending".into(),
                thread_id: "chief".into(),
                run_id: None,
                kind: "user_input".into(),
                status: "pending".into(),
                has_answers: false,
                issued_at: opened + 9 * minute,
                resolved_at: None,
            },
        ],
        wb_messages: vec![revise, request, routine, prior],
        ..Snapshot::default()
    };
    let remote_reply = Snapshot {
        threads: vec![thread("lane-other", None)],
        wb_messages: vec![
            message(
                "decision",
                "lane-other",
                "decision",
                None,
                Some("request-a"),
                opened + 11 * minute,
            ),
            message(
                "close",
                "lane-other",
                "result",
                None,
                Some("task-a"),
                opened + 30 * minute,
            ),
            message(
                "later",
                "lane-other",
                "result",
                None,
                Some("task-a"),
                opened + 45 * minute,
            ),
        ],
        ..Snapshot::default()
    };
    home.write(
        "state/analytics-store/local-t3-telemetry.json",
        &serde_json::to_vec(&local).unwrap(),
    );
    let chief_id = "machine-aaaaaaaaaaaaaaaa";
    let reply_id = "machine-bbbbbbbbbbbbbbbb";
    semon_push::tokens::prepare_private_dir(&dir, true).unwrap();
    let mut enrollment = semon_push::enrollment::Store::initialize(&dir).unwrap();
    let snapshot = enrollment.snapshot().unwrap();
    let mut registry = serde_json::to_value(&snapshot).unwrap();
    registry["machines"] = json!([
        {"id": chief_id, "directory": chief_id, "owner_name": "Remote-One"},
        {"id": reply_id, "directory": reply_id, "owner_name": null}
    ]);
    let next =
        semon_push::enrollment::Registry::parse(&serde_json::to_vec(&registry).unwrap()).unwrap();
    enrollment.commit(snapshot.revision(), &next).unwrap();
    drop(enrollment);
    let mut store = Store::open(&root).unwrap();
    let versions = store.manifest().versions.clone();
    for (id, host, observed_hostname, host_hex, snapshot) in [
        (chief_id, "remote-one", "raw-hostname", "a", remote_chief),
        (reply_id, "remote-two", "remote-two", "b", remote_reply),
    ] {
        home.write(
            &format!("receiver/machines/{id}/facts.json"),
            &serde_json::to_vec(&semon_sessions::Facts {
                version: semon_sessions::FACTS_VERSION,
                hostname: observed_hostname.into(),
                host_id: Some(format!("host-id:{}", host_hex.repeat(64))),
                ..Default::default()
            })
            .unwrap(),
        );
        home.write(
            &format!("receiver/machines/{id}/{T3_TELEMETRY_FILE}"),
            &serde_json::to_vec(&T3TelemetryPush {
                version: T3_TELEMETRY_VERSION,
                observed_at_ms: now,
                snapshot: snapshot.clone(),
            })
            .unwrap(),
        );
        publish_t3_snapshot(&mut store, host, None, snapshot, versions.clone()).unwrap();
    }
    publish_t3_snapshot(&mut store, &local_host, None, local, versions).unwrap();
    assert_eq!(ASI_SCHEMA_VERSION, 11);
    let generation = store.manifest().generation.to_string();
    drop(store);

    let sql = semon_asi::read_pricing::task_spend_query(include_str!("../src/analytics_tasks.sql"));
    let usage_time = DateTime::parse_from_rfc3339("2026-10-03T07:49:53.321Z")
        .unwrap()
        .timestamp_millis();
    let mut query = semon_asi::query::Request::new(sql);
    query.params = vec![json!(json!([
        {"task_index":0, "host":local_host, "family":"manager", "opened":usage_time-100, "ended":usage_time+100},
        {"task_index":1, "host":local_host, "family":"manager", "opened":usage_time+10_000, "ended":usage_time+20_000},
    ]).to_string()), json!("[]"), json!("2026-10-03"), json!("2026-10-03")];
    let spend = semon_asi::query::run(Path::new(SEMON), &root, &query).unwrap();
    assert_eq!(spend.asi_schema_version, 11);
    assert_eq!(spend.rows.len(), 2);
    assert_eq!(spend.rows[0][1], 8);
    assert_eq!(spend.rows[1][1], 0);

    let mut query =
        semon_asi::query::Request::new(include_str!("../src/analytics_communication.sql"));
    query.params = vec![
        json!(now - DAY_MS),
        json!(opened),
        json!(now),
        json!(0),
        json!("chief"),
        Value::Null,
        json!(0),
        Value::Null,
    ];
    let communication = semon_asi::query::run(Path::new(SEMON), &root, &query).unwrap();
    assert_eq!(communication.asi_schema_version, 11);
    assert!(!communication.rows.is_empty());

    home.write(
        "private/peers.md",
        format!(
            "| Fixture lane | {local_host} | env | manager | active | /fixture/repo | |\n\
             | Coase · Chief of Staff | remote-one | env | chief | active | /fixture/repo | |\n"
        )
        .as_bytes(),
    );
    let receiver = Receiver::start_with(&home, &dir, &cache, |command| {
        command
            .env("SEMON_PEERS_FILE", home.root.join("private/peers.md"))
            .env_remove("SEMON_LANE_MAP")
            .env_remove("SEMON_CHIEF_PM_THREAD")
            .env("SEMON_NO_MAGPIE", "1");
    });
    let credentials = String::from_utf8(successful(
        home.command(SEMON)
            .args(["token", "--dir"])
            .arg(&dir)
            .output()
            .unwrap(),
    ))
    .unwrap();
    let token = credentials
        .lines()
        .find_map(|line| line.split_once("?t=").map(|(_, token)| token))
        .unwrap();
    let host = &receiver.address;
    let bootstrap = receiver.request("GET", &format!("/?t={token}"), host, None);
    assert_eq!(bootstrap.status, 303);
    let cookie = bootstrap
        .headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.split(';').next().unwrap())
        })
        .unwrap();
    let cookie = format!("Cookie: {cookie}");
    for report in ["tasks", "communication"] {
        let path = format!("/api/analytics/{report}");
        assert_eq!(receiver.request("GET", &path, host, None).status, 403);
        assert_eq!(
            receiver
                .request("GET", &format!("{path}?t={token}"), host, Some(token))
                .status,
            403
        );
        assert_eq!(
            receiver.request("POST", &path, host, Some(token)).status,
            405
        );
        for query in ["days=0", "days=7&days=8", "unknown=1"] {
            let reply = receiver.request("GET", &format!("{path}?{query}"), host, Some(token));
            assert_eq!(reply.status, 400, "{query} {}", reply.body);
            assert_eq!(reply.body["error"]["code"], "invalid_argument");
        }
        assert_eq!(
            receiver
                .request_with_headers("GET", &path, host, [cookie.as_str()])
                .status,
            200
        );
        let reply = receiver.request("GET", &path, host, Some(token));
        assert_eq!(reply.status, 200, "{}", reply.body);
        let body = reply.body;
        let version = if report == "tasks" { "v2" } else { "v1" };
        assert_eq!(
            body["schema"],
            format!("semon-analytics-{report}/{version}")
        );
        assert_eq!(body["asiSnapshot"], generation);
        if report == "tasks" {
            // The response cache fixes the evaluation time across these requests,
            // so negotiation must preserve the exact serialized JSON bytes.
            let auth = format!("Authorization: Bearer {token}");
            let plain = receiver.request("GET", &path, host, Some(token));
            assert!(plain.raw_body.len() >= 1024);
            assert!(
                !plain
                    .headers
                    .to_ascii_lowercase()
                    .contains("content-encoding:")
            );
            let compressed = receiver.request_with_headers(
                "GET",
                &path,
                host,
                [auth.as_str(), "Accept-Encoding: gzip"],
            );
            assert_eq!(compressed.status, 200);
            assert!(
                compressed
                    .headers
                    .to_ascii_lowercase()
                    .contains("content-encoding: gzip")
            );
            assert!(
                compressed
                    .headers
                    .to_ascii_lowercase()
                    .contains("vary: accept-encoding")
            );
            assert_eq!(
                semon_sessions::gunzip_bytes(&compressed.raw_body).unwrap(),
                plain.raw_body
            );
            assert!(compressed.raw_body.len() < plain.raw_body.len());
            let length: usize = compressed
                .headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            assert_eq!(length, compressed.raw_body.len());
            let refused = receiver.request_with_headers(
                "GET",
                &path,
                host,
                [auth.as_str(), "Accept-Encoding: gzip;q=0"],
            );
            assert!(
                !refused
                    .headers
                    .to_ascii_lowercase()
                    .contains("content-encoding:")
            );
            assert_eq!(refused.raw_body, plain.raw_body);
            assert!(body["threads"].is_array());
            assert!(body["laneOverhead"]["totals"].is_object());
            assert!(body["laneOverhead"]["byLane"].is_array());
            assert_eq!(body["pagination"]["threads"]["limit"], 500);
            assert_eq!(body["pagination"]["tasks"]["limit"], 100);
            for query in ["status=pending", "planned=yes", "goalId=a%20b"] {
                assert_eq!(
                    receiver
                        .request("GET", &format!("{path}?{query}"), host, Some(token))
                        .status,
                    400
                );
            }
            let task = &body["tasks"][0];
            assert_eq!(task["spend"].as_object().unwrap().len(), 10);
            assert!(task["attribution"].is_object());
            assert_eq!(task["status"], "done");
            assert_eq!(task["goalId"], "weekly-1");
            assert_eq!(task["lane"], "Fixture lane");
            assert_eq!(task["etaRevisionCount"], 1);
            assert_eq!(task["isPastEta"], true);
            assert_eq!(task["actualWallClockMinutes"], 30.0);
            assert_eq!(task["workerActiveMinutes"], 30.0);
            assert_eq!(body["byLane"][0]["calibrationRatio"], 3.0);
            assert_eq!(body["totals"]["plannedCount"], 1);
            assert_eq!(body["totals"]["unplannedCount"], 0);
            assert_eq!(body["totals"]["plannedShare"], 1.0);
            assert_eq!(body["totals"]["unplannedShare"], 0.0);
        } else {
            let hosts = body["sources"]["telemetryHosts"].as_array().unwrap();
            assert!(hosts.contains(&json!(local_host)));
            assert!(hosts.contains(&json!("remote-one")));
            assert!(hosts.contains(&json!("remote-two")));
            assert_eq!(body["sources"]["chiefThreadId"], "chief");
            assert_eq!(body["summary"]["current"]["routineStatusDirect"], 1);
            assert_eq!(body["summary"]["prior"]["routineStatusDirect"], 1);
            assert_eq!(body["summary"]["delta"]["routineStatusDirect"], 0);
            assert_eq!(
                body["turnaround"]["laneToCoase"]["current"]["medianMinutes"],
                6.0
            );
            assert_eq!(
                body["turnaround"]["coaseToOwner"]["current"]["medianMinutes"],
                1.0
            );
        }
    }
    let spend = receiver.request(
        "GET",
        "/api/analytics/spend?date=2026-10-03",
        host,
        Some(token),
    );
    assert_eq!(spend.status, 200, "{}", spend.body);
    assert!(spend.body["window"].get("by_lane").is_none());
    assert!(spend.body["window"]["by_scope"].is_array());

    let (local, cookie) = Receiver::start_local(&home, &cache);
    for report in ["tasks", "communication"] {
        let path = format!("/api/analytics/{report}");
        assert_eq!(
            local.request("GET", &path, &local.address, None).status,
            403
        );
        let reply = local.request_with_headers("GET", &path, &local.address, [cookie.as_str()]);
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
}

#[path = "../../../tests/support/native_home_cli.rs"]
mod fixture;

const SEMON: &str = env!("CARGO_BIN_EXE_semon");
const PUBLIC_HOST: &str = "semon.onsager.ai";
const TAILNET_HOST: &str = "tailnet.example:8737";

struct Receiver {
    child: Child,
    address: String,
}

impl Receiver {
    fn start(home: &fixture::Fixture, dir: &Path, cache: &Path) -> Self {
        Self::start_with(home, dir, cache, |_| {})
    }

    fn start_with(
        home: &fixture::Fixture,
        dir: &Path,
        cache: &Path,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let mut command = home.command(SEMON);
        let lane_map = home.root.join("semon-state/agent-workbench/lane-map.json");
        if lane_map.is_file() {
            command.env("SEMON_LANE_MAP", lane_map);
        }
        command
            .args(["receive", "--listen", "127.0.0.1:0", "--dir"])
            .arg(dir)
            .arg("--cache")
            .arg(cache)
            .args([
                "--public-url",
                "https://semon.onsager.ai",
                "--public-url",
                "https://tailnet.example:8737",
            ]);
        configure(&mut command);
        let mut child = command
            .env("SEMON_PRICING_REFRESH", "off")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut receiver = Self {
            child,
            address: String::new(),
        };
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("{line}");
                let _ = send.send(line);
            }
        });
        loop {
            let line = lines.recv_timeout(Duration::from_secs(30)).unwrap();
            if let Some(address) = line.strip_prefix("semon receive: listening on http://") {
                receiver.address = address.split_once(',').unwrap().0.to_owned();
                return receiver;
            }
        }
    }

    fn start_local(home: &fixture::Fixture, cache: &Path) -> (Self, String) {
        let child = home
            .command(SEMON)
            .args(["sessions", "--serve", "--listen", "127.0.0.1:0", "--cache"])
            .arg(cache)
            .env("SEMON_PRICING_REFRESH", "off")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Self {
            child,
            address: String::new(),
        };
        let stdout = server.child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(BufReader::new(stdout).lines().next());
        });
        let url = receive
            .recv_timeout(Duration::from_secs(30))
            .unwrap()
            .unwrap()
            .unwrap();
        let (address, token) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once("/?t=")
            .unwrap();
        server.address = address.to_owned();
        (server, format!("Cookie: semon_session={token}"))
    }

    fn request(&self, method: &str, path: &str, host: &str, token: Option<&str>) -> HttpReply {
        let auth = token.map(|token| format!("Authorization: Bearer {token}"));
        self.request_with_headers(method, path, host, auth.as_deref())
    }

    fn request_with_headers<'a>(
        &self,
        method: &str,
        path: &str,
        host: &str,
        headers: impl IntoIterator<Item = &'a str>,
    ) -> HttpReply {
        self.request_with_headers_and_origin(method, path, host, headers, None)
    }

    fn request_with_origin(
        &self,
        method: &str,
        path: &str,
        host: &str,
        token: Option<&str>,
        origin: Option<&str>,
    ) -> HttpReply {
        let auth = token.map(|token| format!("Authorization: Bearer {token}"));
        self.request_with_headers_and_origin(method, path, host, auth.as_deref(), origin)
    }

    fn request_with_headers_and_origin<'a>(
        &self,
        method: &str,
        path: &str,
        host: &str,
        headers: impl IntoIterator<Item = &'a str>,
        origin: Option<&str>,
    ) -> HttpReply {
        let mut connection = TcpStream::connect(&self.address).unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let body = if method == "POST" { "{}" } else { "" };
        write!(
            connection,
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len(),
        )
        .unwrap();
        for header in headers {
            write!(connection, "{header}\r\n").unwrap();
        }
        if let Some(origin) = origin {
            write!(connection, "Origin: {origin}\r\n").unwrap();
        }
        write!(connection, "\r\n{body}").unwrap();
        let mut response = Vec::new();
        connection.read_to_end(&mut response).unwrap();
        let separator = response.windows(4).position(|b| b == b"\r\n\r\n").unwrap();
        let headers = String::from_utf8(response[..separator].to_vec()).unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = &response[separator + 4..];
        let raw_body = if headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"))
        {
            let mut decoded = Vec::new();
            chunked_transfer::Decoder::new(body)
                .read_to_end(&mut decoded)
                .unwrap();
            decoded
        } else {
            body.to_vec()
        };
        let decoded = if headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("content-encoding: gzip"))
        {
            semon_sessions::gunzip_bytes(&raw_body).unwrap()
        } else {
            raw_body.clone()
        };
        let parsed = if decoded.is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_slice(&decoded)
        };
        let body = parsed.unwrap_or_else(|error| {
            panic!(
                "status={status} non-JSON body={:?}: {error}",
                String::from_utf8_lossy(body)
            )
        });
        HttpReply {
            status,
            headers,
            body,
            raw_body,
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HttpReply {
    raw_body: Vec<u8>,
    status: u16,
    headers: String,
    body: Value,
}

fn successful(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn stable_report(mut value: Value) -> Value {
    let report = value.as_object_mut().unwrap();
    for field in [
        "as_of",
        "evaluated_at",
        "generated_at",
        "generated_at_utc",
        "served_from",
        "refresh_interval_seconds",
        "snapshot_age_seconds",
        "stale",
        "stale_after_seconds",
        "overlay_as_of",
        "overlay_reason",
    ] {
        report.remove(field);
    }
    let completeness = if value["schema"] == "semon-analytics-spend/v2" {
        let window = value["window"].as_object_mut().unwrap();
        window.remove("end");
        window.remove("as_of");
        for (period, total) in value["totals"].as_object_mut().unwrap() {
            if let Some(window) = total.get_mut("window").and_then(Value::as_object_mut) {
                window.remove("as_of");
                if period != "prev_7d" {
                    window.remove("end");
                }
                if window.get("kind").and_then(Value::as_str) == Some("rolling") {
                    window.remove("start");
                }
            }
        }
        if let Some(last) = value["hourly_attribution"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            && last["partial"] == true
        {
            last.as_object_mut().unwrap().remove("end");
        }
        let freshness = value["freshness"].as_object_mut().unwrap();
        freshness.remove("generated_at_utc");
        freshness.remove("elapsed_day_fraction");
        value["totals"]["eod_projection"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key.ends_with("_prev_7d_daily_usd"));
        let completeness = &mut value["completeness"];
        completeness
            .as_object_mut()
            .unwrap()
            .remove("generated_at_utc");
        completeness
    } else {
        &mut value
    };
    for source in completeness["sources"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        if source["lag_minutes"].is_number() {
            source.as_object_mut().unwrap().remove("lag_minutes");
        }
    }
    value
}

fn assert_report_freshness(report: &Value) {
    let completeness = if report["schema"] == "semon-analytics-spend/v2" {
        let clock = report["generated_at_utc"].as_str().unwrap();
        let hours: f64 = clock[11..13].parse().unwrap();
        let minutes: f64 = clock[14..16].parse().unwrap();
        let seconds: f64 = clock[17..23].parse().unwrap();
        let elapsed = hours * 3600.0 + minutes * 60.0 + seconds;
        let fraction = &report["freshness"]["elapsed_day_fraction"];
        assert_eq!(
            *fraction,
            report["totals"]["eod_projection"]["elapsed_day_fraction"]
        );
        if elapsed < 600.0 {
            assert!(fraction.is_null());
        } else {
            assert!((fraction.as_f64().unwrap() - elapsed / 86_400.0).abs() < 1e-12);
        }
        &report["completeness"]
    } else {
        report
    };
    let sources = completeness["sources"].as_object().unwrap();
    assert_eq!(sources.len(), 5);
    for provider in ["claude", "codex"] {
        let source = &sources[provider];
        let last_ingest = source["last_ingest_utc"].as_str().unwrap();
        assert!(last_ingest.starts_with("2026-10-03T") && last_ingest.ends_with('Z'));
        assert!(source["lag_minutes"].as_f64().unwrap() >= 0.0);
    }
    for provider in ["antigravity", "kiro", "t3"] {
        let source = &sources[provider];
        assert_eq!(source.get("last_ingest_utc"), Some(&Value::Null));
        assert_eq!(source.get("lag_minutes"), Some(&Value::Null));
    }
}

#[test]
fn spend_http_reuses_magpie_and_only_publishes_harness_billing_and_sanitized_quotas() {
    let home = fixture::Fixture::new();
    let cache = home.root.join("analytics-state/index.json");
    let dir = home.root.join("receiver");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let current_date = Utc::now().date_naive();
    let start = current_date - Days::new(7);
    let (calls_tx, calls_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        if release_rx.recv().is_err() {
            return;
        }
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let has_auth = reader
                .lines()
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .any(|line| line.eq_ignore_ascii_case("authorization: Bearer fixture-read"));
            assert!(has_auth);
            let body = if request.contains("period=today") {
                json!({"total": 1, "rows": [{"t": format!("{current_date}T00:00:00Z"),
                    "provider":"typesafe", "access":"api", "agent":"claude", "cost":70.0}]})
            } else if request.contains("period=30d") {
                assert!(request.contains("provider=openrouter"));
                json!({"total": 3, "rows": [
                    {"t":format!("{current_date}T00:00:00Z"),"provider":"openrouter","access":"api","cost":70.0},
                    {"t":format!("{start}T00:00:00Z"),"provider":"openrouter","access":"api","cost":7.0},
                    {"t":format!("{}T23:59:59Z", start - Days::new(1)),"provider":"openrouter","access":"api","cost":70.0},
                ]})
            } else {
                assert!(request.contains("/v1/magpie/quotas"));
                json!({"data": [
                    {"provider":"copilot","kind":"subscription","user":"redacted@example.invalid", "account":"hidden-id",
                     "windows":[{"name":"Premium requests","used":-0.0,"remaining":100,"amount":5,"limit":10,"unit":"requests"}]},
                    {"provider":"kiro","kind":"subscription",
                     "windows":[{"name":"Credits","amount":10,"limit":20,"unit":"credits"}]}
                ]})
            }.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            calls_tx.send(()).unwrap();
        }
    });
    home.write("magpie.hdr", b"Authorization: Bearer fixture-read");
    let receiver = Receiver::start_with(&home, &dir, &cache, |command| {
        command
            .env("SEMON_MAGPIE_TEST_HTTP", "1")
            .env("SEMON_MAGPIE_URL", format!("{base}/usage"))
            .env("SEMON_MAGPIE_HEADER_FILE", home.root.join("magpie.hdr"));
    });
    let credentials = String::from_utf8(successful(
        home.command(SEMON)
            .args(["token", "--dir"])
            .arg(&dir)
            .output()
            .unwrap(),
    ))
    .unwrap();
    let bearer = credentials
        .lines()
        .find_map(|line| line.split_once("?t=").map(|(_, token)| token))
        .unwrap();
    successful(
        home.command(SEMON)
            .args([
                "analytics",
                "materialize",
                "--publish-spend",
                "--all",
                "--proc-root",
            ])
            .arg(home.root.join("empty-proc"))
            .arg("--cache")
            .arg(&cache)
            .arg("--machines")
            .arg(&dir)
            .env("SEMON_PRICING_REFRESH", "off")
            .output()
            .unwrap(),
    );
    let path = "/api/analytics/spend";
    let subscriptions = || {
        receiver.request(
            "GET",
            "/api/analytics/subscriptions",
            &receiver.address,
            Some(bearer),
        )
    };
    let before_spend = subscriptions();
    assert_eq!(before_spend.status, 200, "{}", before_spend.body);
    assert_eq!(
        before_spend.body["gateway_overlay"]["unknown_reason"],
        "no_cached_overlay"
    );
    let fetch = || receiver.request("GET", path, &receiver.address, Some(bearer));
    let cold = fetch();
    release_tx.send(()).unwrap();
    assert_eq!(cold.status, 200, "{}", cold.body);
    assert_eq!(cold.body["overlay_reason"], "refreshing");
    assert_eq!(cold.body["overlay_as_of"], Value::Null);
    for _ in 0..3 {
        calls_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    server.join().unwrap();
    let applied = Instant::now();
    let warm = loop {
        let reply = fetch();
        if reply.body["overlay_as_of"].is_string() {
            break reply;
        }
        assert!(applied.elapsed() < Duration::from_secs(2), "{}", reply.body);
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(warm.body["overlay_reason"], Value::Null);
    assert_eq!(warm.body["as_of"], cold.body["as_of"]);
    assert_eq!(warm.body["generated_at"], cold.body["generated_at"]);
    assert_ne!(cold.body["quota_headroom"], warm.body["quota_headroom"]);
    assert_ne!(
        cold.body["billing_headline"]["metered_cash"],
        warm.body["billing_headline"]["metered_cash"]
    );
    assert_ne!(
        cold.body["digest"]["markdown_lines"],
        warm.body["digest"]["markdown_lines"]
    );
    assert!(cold.body["by_scope"].is_array());
    assert!(cold.body["window"]["by_scope"].is_array());
    assert!(cold.body["by_scope_model"].is_array());
    assert!(cold.body["digest"]["markdown_lines"].is_array());
    let cash = &warm.body["billing_headline"]["metered_cash"];
    assert_eq!(cash["today_usd"], 0.0);
    assert_eq!(cash["prev_7d_daily_avg_usd"], 1.0);
    assert_eq!(cash["routes"][0]["route"], "magpie:openrouter");
    let plans = cold.body["billing_headline"]["subscription_plans"]
        .as_array()
        .unwrap();
    assert_eq!(plans.len(), 4);
    assert!(
        plans[1..]
            .iter()
            .all(|plan| plan["status"] == "price_not_recorded" && plan["monthly_usd"].is_null())
    );
    let quotas = &warm.body["quota_headroom"];
    assert_eq!(
        quotas[0]["used_pct"].as_f64().unwrap().to_bits(),
        0.0f64.to_bits()
    );
    assert_eq!(quotas[0]["remaining_pct"], 100.0);
    assert!(quotas[0].get("credits_used").is_none());
    assert_eq!(quotas[1]["credits_used"], 10.0);
    let subscriptions = subscriptions();
    assert_eq!(subscriptions.status, 200, "{}", subscriptions.body);
    let overlay = &subscriptions.body["gateway_overlay"];
    assert_eq!(overlay["fetched_at"], warm.body["overlay_as_of"]);
    let readings = &overlay["unassigned_quotas"];
    assert_eq!(readings[0]["observation"]["remaining"], 100.0);
    assert!(readings[0]["remaining"].is_null());
    assert!(readings[0]["subscription_id"].is_null());
    assert_eq!(readings[1]["observation"]["used"], 10.0);
    assert!(subscriptions.body["billing"]["exact_billed_usd"].is_null());
    let json = format!("{}{}", warm.body, subscriptions.body);
    for private in ["example.invalid", "hidden-id", "fixture-read", "cash-burn"] {
        assert!(!json.contains(private));
    }
    // The mock has closed. Both report keys still share the successful TTL lookup.
    for suffix in ["", "?range=7d"] {
        let warm = receiver.request(
            "GET",
            &format!("{path}{suffix}"),
            &receiver.address,
            Some(bearer),
        );
        assert_eq!(warm.status, 200);
        assert_eq!(warm.body["billing_headline"]["metered_cash"], *cash);
        assert_eq!(warm.body["quota_headroom"], *quotas);
    }
}

#[test]
fn receiver_admits_only_read_bearers_and_picks_up_a_published_snapshot() {
    use std::fs;

    let home = fixture::Fixture::new();
    let cache = home.root.join("analytics-state/index.json");
    let dir = home.root.join("receiver");
    let receiver = Receiver::start(&home, &dir, &cache);
    let token_command = |arguments: &[&str]| {
        successful(
            home.command(SEMON)
                .args(["token", "--dir"])
                .arg(&dir)
                .args(arguments)
                .output()
                .unwrap(),
        )
    };
    let tokens = String::from_utf8(token_command(&[])).unwrap();
    let read_token = tokens
        .lines()
        .find_map(|line| line.split_once("?t=").map(|(_, token)| token))
        .unwrap();
    let snapshot_token = String::from_utf8(token_command(&["--snapshot"])).unwrap();
    let credential = Some(read_token);
    let local = &receiver.address;

    for (host, origin) in [
        (PUBLIC_HOST, "https://semon.onsager.ai"),
        (TAILNET_HOST, "https://tailnet.example:8737"),
    ] {
        let reply = receiver.request_with_origin(
            "GET",
            "/api/session-sources",
            host,
            credential,
            Some(origin),
        );
        assert_eq!(reply.status, 200, "{host}: {}", reply.body);
    }
    assert_eq!(
        receiver
            .request_with_origin(
                "GET",
                "/api/session-sources",
                "evil.example",
                credential,
                Some("https://evil.example"),
            )
            .status,
        403
    );
    assert_eq!(
        receiver
            .request_with_origin(
                "GET",
                "/api/session-sources",
                TAILNET_HOST,
                credential,
                Some("https://semon.onsager.ai"),
            )
            .status,
        403
    );

    for report in ["spend", "spend/lane-daily", "completeness", "subscriptions"] {
        let path = format!("/api/analytics/{report}");
        for token in [None, Some(snapshot_token.trim())] {
            assert_eq!(receiver.request("GET", &path, local, token).status, 403);
        }
        let missing = receiver.request("GET", &path, local, credential);
        assert_eq!(missing.status, 503);
        if matches!(report, "spend" | "spend/lane-daily" | "subscriptions") {
            assert_eq!(missing.body["error"]["detail"], "snapshot_uninitialized");
        } else {
            assert_eq!(missing.body["error"]["code"], "capability_unavailable");
        }
        for key in ["t", "%74"] {
            let url = format!("{path}?{key}={read_token}");
            let refused = receiver.request("GET", &url, local, credential);
            assert_eq!(refused.status, 403);
            assert!(!refused.headers.to_ascii_lowercase().contains("set-cookie"));
            assert_eq!(receiver.request("GET", &url, local, None).status, 403);
        }
        assert_eq!(
            receiver
                .request("GET", &format!("{path}?extra=1"), local, credential)
                .status,
            400
        );
        assert_eq!(
            receiver.request("POST", &path, local, credential).status,
            405
        );
    }
    let anonymous = receiver.request("GET", "/api/analytics/subscriptions", local, None);
    assert_eq!(anonymous.body["error"]["code"], "not_allowed");
    assert_eq!(anonymous.body["error"]["detail"], "authorization");

    successful(
        home.command(SEMON)
            .args([
                "analytics",
                "materialize",
                "--publish-spend",
                "--all",
                "--proc-root",
            ])
            .arg(home.root.join("empty-proc"))
            .arg("--cache")
            .arg(&cache)
            .arg("--machines")
            .arg(&dir)
            .env_remove("SEMON_LANE_MAP")
            .output()
            .unwrap(),
    );

    let subscriptions = receiver.request("GET", "/api/analytics/subscriptions", local, credential);
    assert_eq!(subscriptions.status, 200, "{}", subscriptions.body);
    assert_eq!(
        subscriptions.body["schema"],
        "semon-analytics-subscriptions/v1"
    );
    assert!(
        subscriptions
            .headers
            .to_ascii_lowercase()
            .contains("cache-control: no-store")
    );
    let cli: Value = serde_json::from_slice(&successful(
        home.command(SEMON)
            .args(["analytics", "subscriptions", "--json", "--cache"])
            .arg(&cache)
            .output()
            .unwrap(),
    ))
    .unwrap();
    for field in [
        "schema",
        "subscriptions",
        "spend_snapshot",
        "gateway_overlay",
        "billing",
    ] {
        assert_eq!(cli[field], subscriptions.body[field]);
    }

    let canonical = [
        ("", "today"),
        ("?range=today", "today"),
        ("?tz=UTC", "today"),
        ("?range=today&tz=UTC", "today"),
        ("?range=today&granularity=hour&tz=UTC", "today"),
        ("?range=7d", "7d"),
        ("?range=7d&granularity=day&tz=UTC", "7d"),
        ("?range=30d", "30d"),
        ("?range=30d&granularity=day&tz=UTC", "30d"),
    ];
    for (suffix, range) in canonical {
        let reply = receiver.request(
            "GET",
            &format!("/api/analytics/spend{suffix}"),
            local,
            credential,
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(reply.body["served_from"], "published_snapshot");
        assert_eq!(reply.body["window"]["range"], range);
        assert_eq!(reply.body["as_of"], reply.body["generated_at_utc"]);
        assert_eq!(reply.body["refresh_interval_seconds"], 300);
        let headers = reply.headers.to_ascii_lowercase();
        assert!(
            headers.contains("content-type: application/json"),
            "{headers}"
        );
        assert!(headers.contains("cache-control: max-age=300"), "{headers}");
        assert!(!headers.contains("cache-control: no-store"), "{headers}");
    }
    let root = cache.parent().unwrap().join("analytics-store");
    let lane = receiver.request("GET", "/api/analytics/spend/lane-daily", local, credential);
    assert_eq!(lane.status, 200, "{}", lane.body);
    assert_eq!(lane.body["schema"], "semon-analytics-spend-lane-daily/v1");
    assert_eq!(lane.body["lane_map_revision"], "unconfigured");
    assert_eq!(lane.body["served_from"], "published_snapshot");
    assert_eq!(lane.body["days"].as_array().unwrap().len(), 30);
    assert!(
        lane.headers
            .to_ascii_lowercase()
            .contains("cache-control: max-age=300")
    );
    let schema: Value = serde_json::from_str(include_str!(
        "../../../docs/reference/schemas/analytics-spend-lane-daily-v1.schema.json"
    ))
    .unwrap();
    assert_eq!(lane.body["schema"], schema["properties"]["schema"]["const"]);
    let today = root.join("analytics/published/spend/today-utc.json");
    let good = fs::read(&today).unwrap();
    fs::write(&today, b"{").unwrap();
    let retained = receiver.request("GET", "/api/analytics/spend", local, credential);
    assert_eq!(retained.status, 200, "{}", retained.body);
    drop(receiver);
    let cold = Receiver::start(&home, &dir, &cache);
    let error = cold.request("GET", "/api/analytics/spend", &cold.address, credential);
    assert_eq!(error.status, 500);
    assert_eq!(error.body["error"]["code"], "internal_error");
    assert_eq!(error.body["error"]["detail"], "snapshot_corrupt");
    let temporary = today.with_extension("tmp");
    let mut duplicate: Value = serde_json::from_slice(&good).unwrap();
    let plans = duplicate["payload"]["billing_headline"]["subscription_plans"]
        .as_array_mut()
        .unwrap();
    plans[1] = plans[0].clone();
    fs::write(&temporary, serde_json::to_vec(&duplicate).unwrap()).unwrap();
    fs::rename(&temporary, &today).unwrap();
    let invalid = cold.request(
        "GET",
        "/api/analytics/subscriptions",
        &cold.address,
        credential,
    );
    assert_eq!(invalid.status, 500, "{}", invalid.body);
    assert_eq!(invalid.body["error"]["code"], "internal_error");
    assert_eq!(
        invalid.body["error"]["detail"],
        "invalid_subscription_plan_evidence"
    );
    fs::write(&temporary, good).unwrap();
    fs::rename(temporary, today).unwrap();
    // A fresh receiver can serve snapshots with the ASI manifest absent.
    let manifest = root.join("analytics/manifest.json");
    let hidden_manifest = manifest.with_extension("hidden");
    fs::rename(&manifest, &hidden_manifest).unwrap();
    drop(cold);
    let receiver = Receiver::start(&home, &dir, &cache);
    let local = &receiver.address;
    let early = receiver.request("GET", "/api/analytics/spend", local, credential);
    assert_eq!(early.status, 200, "{}", early.body);
    fs::rename(hidden_manifest, manifest).unwrap();
    for query in [
        "range=7d&granularity=hour&tz=UTC",
        "range=30d&granularity=day&tz=Asia%2FShanghai",
        "from=2026-10-02&to=2026-10-03&granularity=day",
        "date=2026-10-03&tz=%2B08%3A00",
    ] {
        let reply = receiver.request(
            "GET",
            &format!("/api/analytics/spend?{query}"),
            local,
            credential,
        );
        assert_eq!(reply.status, 200, "{query}: {}", reply.body);
        assert_eq!(reply.body["schema"], "semon-analytics-spend/v2");
        assert!(reply.body.get("by_lane").is_none());
        assert!(reply.body["window"].get("by_lane").is_none());
        assert!(reply.body.get("top_drivers_today").is_none());
        assert!(reply.body["totals"].is_object());
        assert!(reply.body["by_route"].is_array());
        assert!(reply.body["digest"]["markdown_lines"].is_array());
        for (rows, total) in [
            (&reply.body["by_scope"], &reply.body["totals"]["today"]),
            (
                &reply.body["by_scope_model"],
                &reply.body["totals"]["today"],
            ),
            (
                &reply.body["window"]["by_scope"],
                &reply.body["window"]["current"],
            ),
        ] {
            let tokens: u64 = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["total_tokens"].as_u64().unwrap())
                .sum();
            assert_eq!(Some(tokens), total["total_tokens"].as_u64());
        }
        assert_eq!(reply.body["served_from"], "live_query");
        assert!(reply.body["window"]["buckets"].is_array());
        assert!(reply.body["window"]["prior_comparable"].is_object());
        assert_eq!(
            reply.body["billing_headline"]["metered_cash"]["today_usd"],
            Value::Null
        );
        assert_eq!(reply.body["quota_headroom"], json!([]));
        assert!(!reply.body["digest"].to_string().contains("cash-burn"));
    }
    for query in [
        "range=30d&granularity=hour",
        "range=1d",
        "range=today&date=2026-10-03",
        "date=2026-02-30",
        "from=2026-01-01",
        "from=2026-01-01&to=2026-04-01",
        "from=2026-10-03&to=2026-10-02",
        "tz=Asia%2FNoSuchPlace",
        "tz=%2B24%3A00",
        "tz=UTC&tz=UTC",
    ] {
        let reply = receiver.request(
            "GET",
            &format!("/api/analytics/spend?{query}"),
            local,
            credential,
        );
        assert_eq!(reply.status, 400, "{query}: {}", reply.body);
        assert_eq!(reply.body["error"]["code"], "invalid_argument");
    }
    let markdown = successful(
        home.command(SEMON)
            .args([
                "analytics",
                "spend",
                "--range",
                "today",
                "--format",
                "markdown",
                "--cache",
            ])
            .arg(&cache)
            .env("SEMON_NO_MAGPIE", "1")
            .env("SEMON_LANE_MAP", home.root.join("missing-lane-map.json"))
            .output()
            .unwrap(),
    );
    let markdown = String::from_utf8(markdown).unwrap();
    assert!(markdown.contains("Metered cash"));
    assert!(markdown.contains("Top drivers"));
    assert!(!markdown.contains("cash-burn"));

    for report in ["spend", "completeness"] {
        let path = format!("/api/analytics/{report}");
        let cli: Value = serde_json::from_slice(&successful(
            home.command(SEMON)
                .args(["analytics", report, "--json", "--cache"])
                .arg(&cache)
                .arg("--machines")
                .arg(&dir)
                .output()
                .unwrap(),
        ))
        .unwrap();
        let version = if report == "spend" { "v2" } else { "v1" };
        assert_eq!(cli["schema"], format!("semon-analytics-{report}/{version}"));
        assert_report_freshness(&cli);
        for host in [local.as_str(), PUBLIC_HOST] {
            let reply = receiver.request("GET", &path, host, credential);
            assert_eq!(reply.status, 200, "{}", reply.body);
            assert!(reply.headers.lines().any(|line| line.eq_ignore_ascii_case(
                if report == "spend" {
                    "cache-control: max-age=300"
                } else {
                    "cache-control: no-store"
                }
            )));
            assert_report_freshness(&reply.body);
            assert_eq!(stable_report(reply.body), stable_report(cli.clone()));
        }
    }

    for (method, path) in [
        ("GET", "/api/asi/schema"),
        ("POST", "/api/asi/sql"),
        ("POST", "/api/asi/search"),
        ("POST", "/api/asi/view"),
    ] {
        let reply = receiver.request(method, path, local, credential);
        assert_eq!(reply.status, 503);
        assert_eq!(reply.body["error"]["code"], "capability_unavailable");
    }

    let tokens = String::from_utf8(token_command(&["--list"])).unwrap();
    let id = tokens
        .lines()
        .find(|line| line.ends_with("\tread"))
        .unwrap()
        .split('\t')
        .next()
        .unwrap();
    token_command(&["--revoke", id]);
    for report in ["spend", "completeness"] {
        let path = format!("/api/analytics/{report}");
        assert_eq!(
            receiver.request("GET", &path, local, credential).status,
            403
        );
    }
}

const OWNER_INTERACTIONS: &str = "/api/analytics/owner-interactions";
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

fn hour_label(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap()
        .format("%Y-%m-%dT%H")
        .to_string()
}

#[test]
fn owner_interactions_reports_three_v9_hosts_and_filters_a_utc_window() {
    let home = fixture::Fixture::new();
    let cache = home.root.join("state/index.json");
    let dir = home.root.join("receiver");
    successful(
        home.command(SEMON)
            .args(["analytics", "materialize", "--all", "--proc-root"])
            .arg(home.root.join("empty-proc"))
            .arg("--cache")
            .arg(&cache)
            .env("SEMON_PRICING_REFRESH", "off")
            .output()
            .unwrap(),
    );

    let now = SystemClock.now_ms();
    let floor_hour = now - now.rem_euclid(HOUR_MS);
    let first = floor_hour - 3 * HOUR_MS;
    let old = first - 40 * DAY_MS;
    let wait = |kind: &str, issued_at| Wait {
        request_id: kind.to_owned(),
        thread_id: "fixture-thread".into(),
        run_id: None,
        kind: kind.to_owned(),
        status: "resolved".into(),
        has_answers: kind == "user_input",
        issued_at,
        resolved_at: Some(issued_at + 2),
    };
    let mut store = Store::open(&home.root.join("state/analytics-store")).unwrap();
    let versions = store.manifest().versions.clone();
    let interaction = |hour_start| InteractionHour {
        hour_start,
        first_at: hour_start + 100,
        latest_at: hour_start + 100,
        typed_messages: 3,
        user_input_issued: 9,
        user_input_answered: 1,
        secret_prompts: 2,
        secret_saved: 1,
    };
    for (host, snapshot) in [
        (
            "alpha",
            Snapshot {
                interactions: vec![interaction(first)],
                waits: vec![
                    wait("approval", first + 101),
                    wait("user_input", first + 102),
                    wait("unknown", first + 103),
                ],
                ..Snapshot::default()
            },
        ),
        (
            "beta",
            Snapshot {
                interactions: vec![interaction(old), interaction(first)],
                ..Snapshot::default()
            },
        ),
        ("empty", Snapshot::default()),
    ] {
        publish_t3_snapshot(&mut store, host, None, snapshot, versions.clone()).unwrap();
    }
    let manifest = store.manifest();
    assert_eq!(ASI_SCHEMA_VERSION, 11);
    assert_eq!(manifest.schema_version, ASI_SCHEMA_VERSION);
    let snapshot = format!("gen-{}", manifest.generation);
    drop(store);

    let receiver = Receiver::start(&home, &dir, &cache);
    let token_output = successful(
        home.command(SEMON)
            .args(["token", "--dir"])
            .arg(&dir)
            .output()
            .unwrap(),
    );
    let credentials = String::from_utf8(token_output).unwrap();
    let token = credentials
        .lines()
        .find_map(|line| line.split_once("?t=").map(|(_, token)| token))
        .unwrap();
    let host = &receiver.address;
    let all = format!("{OWNER_INTERACTIONS}?days=35");
    assert_eq!(receiver.request("GET", &all, host, None).status, 403);
    for query in ["days=0", "days=91", "days=7&days=8", "extra=1"] {
        let invalid = receiver.request(
            "GET",
            &format!("{OWNER_INTERACTIONS}?{query}"),
            host,
            Some(token),
        );
        assert_eq!(invalid.status, 400, "{query} {}", invalid.body);
    }
    let bootstrap = receiver.request("GET", &format!("/?t={token}"), host, None);
    assert_eq!(bootstrap.status, 303);
    let cookie = bootstrap
        .headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.split(';').next().unwrap())
        })
        .unwrap();
    let cookie_header = format!("Cookie: {cookie}");
    let reply = receiver.request_with_headers("GET", &all, host, [cookie_header.as_str()]);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let report = reply.body;
    assert_eq!(report["schema"], "semon-owner-interactions/v1");
    assert_eq!(report["windowDays"], 35);
    assert_eq!(report["asiSnapshot"], snapshot);
    let sources = report["sources"].as_array().unwrap();
    let hosts = report["hosts"].as_array().unwrap();
    for (rows, expected) in [
        (sources, ["alpha", "beta", "empty"]),
        (hosts, ["alpha", "beta", "empty"]),
    ] {
        assert_eq!(
            rows.iter()
                .map(|row| row["hostId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
    }
    let generated = DateTime::parse_from_rfc3339(report["generatedAt"].as_str().unwrap()).unwrap();
    let current = generated.timestamp_millis() - generated.timestamp_millis().rem_euclid(HOUR_MS);
    let hours = hosts[0]["hours"].as_array().unwrap();
    let labels: Vec<_> = (first..=current)
        .step_by(HOUR_MS as usize)
        .map(hour_label)
        .collect();
    assert_eq!(
        hours
            .iter()
            .map(|hour| hour["hourUtc"].as_str().unwrap())
            .collect::<Vec<_>>(),
        labels
    );
    assert_eq!(
        hours[0],
        json!({
            "hourUtc": hour_label(first),
            "typedMessages": 3, "cardAnswers": 1, "cardPrompts": 2,
            "secretPrompts": 2, "secretSaved": 1
        })
    );
    assert_eq!(
        hours[1],
        json!({
            "hourUtc": hour_label(first + HOUR_MS),
            "typedMessages": 0, "cardAnswers": 0, "cardPrompts": 0,
            "secretPrompts": 0, "secretSaved": 0
        })
    );
    assert_eq!(hosts[0]["days"][0]["cardPrompts"], 2);
    assert!(sources[2]["coverageStartAt"].is_null());
    assert_eq!(hosts[2]["hours"], json!([]));

    let filtered = receiver.request(
        "GET",
        &format!("{OWNER_INTERACTIONS}?days=7&host=beta"),
        host,
        Some(token),
    );
    assert_eq!(filtered.status, 200, "{}", filtered.body);
    let filtered = filtered.body;
    assert_eq!(filtered["windowDays"], 7);
    assert_eq!(filtered["sources"], json!([sources[1]]));
    assert_eq!(filtered["hosts"].as_array().unwrap().len(), 1);
    let beta = &filtered["hosts"][0];
    assert_eq!(beta["hostId"], "beta");
    assert_eq!(beta["days"].as_array().unwrap().len(), 2);
    assert_eq!(beta["days"][0]["day"], &hour_label(old)[..10]);
    assert_eq!(beta["days"][0]["cardPrompts"], 9);
    assert_eq!(beta["days"][1]["cardPrompts"], 9);
    let generated = DateTime::parse_from_rfc3339(filtered["generatedAt"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let start = generated
        .date_naive()
        .checked_sub_days(Days::new(6))
        .unwrap();
    let hours = beta["hours"].as_array().unwrap();
    assert_eq!(hours[0]["hourUtc"], format!("{start}T00"));
    assert_eq!(
        hours.last().unwrap()["hourUtc"],
        generated.format("%Y-%m-%dT%H").to_string()
    );
    assert!(
        hours
            .iter()
            .any(|hour| hour["hourUtc"] == hour_label(first) && hour["cardPrompts"] == 9)
    );

    let unknown = receiver.request(
        "GET",
        &format!("{OWNER_INTERACTIONS}?host=unknown"),
        host,
        Some(token),
    );
    assert_eq!(unknown.status, 200, "{}", unknown.body);
    assert_eq!(unknown.body["windowDays"], 35);
    assert_eq!(unknown.body["sources"], json!([]));
    assert_eq!(unknown.body["hosts"], json!([]));

    let (local, cookie) = Receiver::start_local(&home, &cache);
    let host = &local.address;
    let route = format!("{OWNER_INTERACTIONS}?days=1&host=alpha");
    assert_eq!(local.request("GET", &route, host, None).status, 403);
    assert_eq!(
        local
            .request_with_headers(
                "GET",
                &route,
                host,
                [cookie.as_str(), "Origin: https://other.example"]
            )
            .status,
        403
    );
    let origin = format!("Origin: http://{host}");
    let reply = local.request_with_headers("GET", &route, host, [cookie.as_str(), origin.as_str()]);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body["sources"], json!([sources[0]]));
    assert_eq!(reply.body["windowDays"], 1);
}

#[test]
fn checkpoints_serve_shared_and_local_metadata_with_read_auth() {
    use semon_asi::{
        Update,
        store::{OriginIdentity, SourceCheckpoint},
    };
    use std::{
        collections::BTreeMap,
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    const ROUTE: &str = "/api/analytics/checkpoints";
    const MACHINE: &str = "machine-123456789abcdeff";
    let home = fixture::Fixture::new();
    let cache = home.root.join("state/index.json");
    let receiver_dir = home.root.join("receiver");
    let receiver = Receiver::start(&home, &receiver_dir, &cache);
    let host = &receiver.address;
    let now = SystemClock.now_ms();
    let token_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (token, _) = semon_push::read_token::create(&receiver_dir, token_time).unwrap();
    let token = token.expose();
    let snapshot = semon_push::read_token::create_snapshot(&receiver_dir, token_time).unwrap();
    for credential in [None, Some(snapshot.expose())] {
        assert_eq!(receiver.request("GET", ROUTE, host, credential).status, 403);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let empty = loop {
        let reply = receiver.request("GET", ROUTE, host, Some(token));
        assert_eq!(reply.status, 200, "{}", reply.body);
        if reply.body["queryWorkerReady"] == true {
            break reply;
        }
        assert_eq!(reply.body["queryWorkerReady"], false);
        assert!(
            std::time::Instant::now() < deadline,
            "query worker never became ready"
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(empty.body["asiSnapshot"], "0");
    assert_eq!(empty.body["sources"], json!([]));
    assert_eq!(empty.body["inventoryWalks"], json!([]));
    assert!(empty.body["storeUpdatedAt"].is_null());
    for key in ["t", "%74"] {
        let url = format!("{ROUTE}?{key}={token}");
        assert_eq!(receiver.request("GET", &url, host, Some(token)).status, 403);
    }
    assert_eq!(
        receiver.request("POST", ROUTE, host, Some(token)).status,
        405
    );
    let invalid = receiver.request("GET", &format!("{ROUTE}?extra=1"), host, Some(token));
    assert_eq!(invalid.status, 400);
    assert_eq!(invalid.body["error"]["code"], "invalid_argument");

    successful(
        home.command(SEMON)
            .args(["analytics", "materialize", "--all", "--proc-root"])
            .arg(home.root.join("empty-proc"))
            .arg("--cache")
            .arg(&cache)
            .env("SEMON_PRICING_REFRESH", "off")
            .output()
            .unwrap(),
    );

    let (local, cookie) = Receiver::start_local(&home, &cache);
    let local_host = &local.address;
    assert_eq!(local.request("GET", ROUTE, local_host, None).status, 403);
    let local_token = cookie.strip_prefix("Cookie: semon_session=").unwrap();
    let reply = local.request("GET", ROUTE, local_host, Some(local_token));
    assert_eq!(reply.status, 200, "{}", reply.body);
    let reply = local.request_with_headers("GET", ROUTE, local_host, [cookie.as_str()]);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body["schema"], "semon-analytics-checkpoints/v1");
    assert_eq!(reply.body["queryWorkerReady"], true);
    assert_eq!(
        local
            .request_with_headers("POST", ROUTE, local_host, [cookie.as_str()])
            .status,
        405
    );
    drop(local);

    let mut registry = semon_push::enrollment::Store::open(&receiver_dir).unwrap();
    let current = registry.snapshot().unwrap();
    let mut next = serde_json::to_value(&current).unwrap();
    next["machines"] = json!([{
        "id": MACHINE, "directory": MACHINE, "owner_name": "  Remote Test  "
    }]);
    registry
        .commit(current.revision(), &serde_json::from_value(next).unwrap())
        .unwrap();

    let origin = format!("origin-{}", "a".repeat(64));
    let incarnation = format!("producer-{}", "b".repeat(64));
    let staged = format!("state/analytics-store/received-indexes/{MACHINE}");
    home.write(
        &format!("{staged}/analytics-namespace"),
        json!({
            "format": "semon-producer-1", "namespace": origin, "origin_incarnation": incarnation
        })
        .to_string()
        .as_bytes(),
    );
    home.write(
        &format!("{staged}/facts.json"),
        br#"{"hostname":"staged.test","native_names":[{"harness":"Claude"}]}"#,
    );

    let root = home.root.join("state/analytics-store");
    let mut store = Store::open(&root).unwrap();
    store
        .bind_machine_identity(
            &origin,
            OriginIdentity {
                enrollment_id: Some(MACHINE.into()),
                analytics_namespace: None,
                host_id: Some(format!("host-id:{}", "d".repeat(64))),
            },
        )
        .unwrap();
    store.bind_origin(&origin, &incarnation).unwrap();
    let versions = store.manifest().versions.clone();
    store
        .publish(&Update {
            checkpoints: BTreeMap::from([(
                origin.clone(),
                json!({
                    "namespace": origin, "incarnation": "c".repeat(32), "cache_receipts": "",
                    "warehouse_versions": {"schema": ASI_SCHEMA_VERSION, "targets": versions},
                    "inventory_walks": {
                        "started": 3, "fallbacks": 2,
                        "last_started_at_ms": now, "last_fallback_at_ms": now,
                    },
                    "cursor": {"phase": "incremental", "after": 0},
                })
                .to_string(),
            )]),
            source_checkpoints: BTreeMap::from([(
                origin,
                BTreeMap::from([(
                    "claude".into(),
                    SourceCheckpoint {
                        last_event_at_ms: Some(now - 250_000),
                        last_ingested_at_ms: Some(now - 125_000),
                        pending_backlog: 1,
                        ..SourceCheckpoint::default()
                    },
                )]),
            )]),
            durable_revision: store.manifest().durable_revision,
            versions: versions.clone(),
            ..Update::default()
        })
        .unwrap();
    let generation = publish_t3_snapshot(
        &mut store,
        "t3-key",
        Some(MACHINE),
        Snapshot {
            interactions: vec![InteractionHour {
                hour_start: now - now.rem_euclid(HOUR_MS),
                first_at: now,
                latest_at: now,
                typed_messages: 1,
                user_input_issued: 0,
                user_input_answered: 0,
                secret_prompts: 0,
                secret_saved: 0,
            }],
            ..Snapshot::default()
        },
        versions,
    )
    .unwrap();
    let live_map = root.join("analytics").join(
        &store
            .manifest()
            .files_of("fact_t3_owner_interaction_hour")
            .next()
            .unwrap()
            .path,
    );
    drop(store);
    fs::rename(&live_map, live_map.with_extension("unavailable")).unwrap();

    let bootstrap = receiver.request("GET", &format!("/?t={token}"), host, None);
    assert_eq!(bootstrap.status, 303);
    let cookie = bootstrap
        .headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.split(';').next().unwrap())
        })
        .unwrap();
    let cookie = format!("Cookie: {cookie}");
    let bearer = format!("Authorization: Bearer {token}");
    for headers in [bearer.as_str(), cookie.as_str()] {
        let reply = receiver.request_with_headers("GET", ROUTE, host, [headers]);
        assert_eq!(reply.status, 200, "{}", reply.body);
        let report = reply.body;
        assert_eq!(report.as_object().unwrap().len(), 8);
        assert!(report["queryWorkerReady"].is_boolean());
        assert_eq!(report["schema"], "semon-analytics-checkpoints/v1");
        assert_eq!(report["asiSnapshot"], generation.to_string());
        for key in ["observedAt", "storeUpdatedAt"] {
            let stamp = report[key].as_str().unwrap();
            assert_eq!(stamp.len(), 20);
            assert!(stamp.ends_with('Z'));
            DateTime::parse_from_rfc3339(stamp).unwrap();
        }
        let inventory = report["inventoryWalks"].as_array().unwrap();
        assert_eq!(inventory.len(), 2);
        let remote_inventory = inventory
            .iter()
            .find(|row| row["host"] == "remote test")
            .unwrap();
        assert_eq!(remote_inventory["started"], 3);
        assert_eq!(remote_inventory["fallbacks"], 2);
        let fallback_at = remote_inventory["lastFallbackAt"].as_str().unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(fallback_at)
                .unwrap()
                .timestamp_millis(),
            now - now.rem_euclid(1000)
        );
        let rows = report["sources"].as_array().unwrap();
        assert!(rows.windows(2).all(|pair| {
            fn key(row: &Value) -> (&str, &str) {
                (
                    row["host"].as_str().unwrap(),
                    row["source"].as_str().unwrap(),
                )
            }
            key(&pair[0]) < key(&pair[1])
        }));
        assert!(
            rows.iter()
                .any(|row| row["source"] == "codex" && row["kind"] == "harness")
        );
        let remote: Vec<_> = rows
            .iter()
            .filter(|row| row["host"] == "remote test")
            .collect();
        assert_eq!(remote.len(), 2);
        assert_eq!(remote[0].as_object().unwrap().len(), 9);
        assert_eq!(remote[0]["source"], "claude");
        assert_eq!(remote[0]["status"], "lagging");
        assert_eq!(remote[0]["pendingBacklog"], 1);
        assert!(remote[0]["lagSeconds"].as_u64().unwrap() >= 250);
        assert!(remote[0]["cause"].is_string());
        assert_eq!(remote[1]["source"], "t3");
        assert_eq!(remote[1]["kind"], "t3");
        assert_eq!(remote[1]["status"], "ok");
        assert!(remote[1]["cause"].is_null());
        assert_eq!(
            report["alerts"],
            json!({
                "anyPendingOlderThan120s": true,
                "missingHeartbeatSources": ["remote test/claude", "remote test/t3"],
            })
        );
    }

    let manifest_path = root.join("analytics/manifest.json");
    let mut legacy: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("source_checkpoints");
    fs::write(&manifest_path, legacy.to_string()).unwrap();
    let baseline = receiver.request("GET", ROUTE, host, Some(token));
    assert_eq!(baseline.status, 200, "{}", baseline.body);
    let rows = baseline.body["sources"].as_array().unwrap();
    for source in ["claude", "t3"] {
        let row = rows
            .iter()
            .find(|row| row["host"] == "remote test" && row["source"] == source)
            .unwrap();
        assert!(row["lastEventAt"].is_null());
        assert!(row["lastIngestedAt"].is_null());
        assert_eq!(row["pendingBacklog"], 0);
    }
}

#[test]
fn price_publication_changes_live_spend_without_rewriting_facts() {
    use semon_asi::{
        input::{
            AdmittedSession, Coverage, ManagedAntigravity, ManagedRun, ManagedTiming, ManagedTurn,
            ManagedUsage, ParentMethod, RecordedVersions, Repo, Role, Session, Status,
            StepCoverage, UsageCoverage,
        },
        publish::publish_managed_antigravity,
    };
    use semon_sessions::pricing::parity::{adapt, add_bundled_google_history, persist};
    use std::{
        collections::BTreeMap,
        fs,
        path::PathBuf,
        time::{Instant, SystemTime, UNIX_EPOCH},
    };

    let home = fixture::Fixture::new();
    fs::remove_dir_all(home.claude.join("projects")).unwrap();
    fs::remove_dir_all(home.codex.join("sessions")).unwrap();
    let cache = home.root.join("state/index.json");
    let store_root = home.root.join("state/analytics-store");
    let pricing = home
        .root
        .join("semon-state/semon/models-dev-rate-history.json");
    let at = SystemClock.now_ms() - 60_000;
    let timestamp = DateTime::<Utc>::from_timestamp_millis(at)
        .unwrap()
        .to_rfc3339();
    let publish_cache = |factor| {
        let mut data: Value = serde_json::from_slice(include_bytes!(
            "../../semon-sessions/src/pricing/fixtures/models-dev.json"
        ))
        .unwrap();
        data["anthropic"]["models"]["claude-v10-fixture"] = json!({
            "id":"claude-v10-fixture",
            "cost":{"input":2 * factor,"output":3 * factor}
        });
        data["google"] = json!({"id":"google","models":{"gemini-4-neon":{
            "id":"gemini-4-neon",
            "cost":{"input":7 * factor,"output":11 * factor,"cache_read":factor}
        }}});
        let mut table = adapt(&serde_json::to_vec(&data).unwrap(), (at - 1) as u64).unwrap();
        persist(&pricing, &table).unwrap();
        add_bundled_google_history(&mut table);
        table.fingerprint
    };
    let version_a = publish_cache(1);
    for (index, model) in ["claude-v10-fixture", "group/auto-claude-v10-fixture"]
        .into_iter()
        .enumerate()
    {
        let id = format!("00000000-0000-4000-8000-{:012}", index + 1);
        let records = [
            json!({"type":"user", "uuid":"prompt", "sessionId":id, "timestamp":timestamp,
                   "message":{"role":"user", "content":"Synthetic request"}}),
            json!({"type":"assistant", "uuid":"reply", "parentUuid":"prompt",
                   "sessionId":id, "timestamp":timestamp,
                   "message":{"id":format!("usage-{index}"), "role":"assistant", "model":model,
                              "content":[{"type":"text", "text":"Synthetic reply"}],
                              "usage":{"input_tokens":1_000_000,"output_tokens":1_000_000}}}),
        ];
        home.write(
            &format!("configured-claude/projects/fixture/{id}.jsonl"),
            format!("{}\n{}\n", records[0], records[1]).as_bytes(),
        );
    }
    successful(
        home.command(SEMON)
            .args(["analytics", "materialize", "--all", "--cache"])
            .arg(&cache)
            .output()
            .unwrap(),
    );

    let mut store = Store::open(&store_root).unwrap();
    assert_eq!(
        store.manifest().active_price_version.as_deref(),
        Some(version_a.as_str())
    );
    let origin = store
        .manifest()
        .origin_incarnations
        .keys()
        .next()
        .unwrap()
        .clone();
    let versions = store.manifest().versions.clone();
    let timing = ManagedTiming {
        started_at: Some(at),
        ended_at: Some(at),
        duration_ms: Some(0),
    };
    publish_managed_antigravity(
        &mut store,
        &origin,
        vec![AdmittedSession {
            session_uid: format!("{origin}/antigravity/managed"),
            source_witness: Default::default(),
            last_event_at_ms: Some(at),
            derivation: Default::default(),
            versions: RecordedVersions {
                transform: semon_asi::ANALYTICS_TRANSFORM_VERSION,
                rules: 0,
                taxonomy: None,
                coverage: Coverage {
                    session_count: 1,
                    ..Default::default()
                },
            },
            session: Session {
                machine: origin.clone(),
                machine_display_name: None,
                harness: "antigravity".into(),
                native_session_id: "managed".into(),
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
                reported_usd: None,
            },
            managed_antigravity: Some(ManagedAntigravity {
                trajectory_id: "managed-fixture".into(),
                current_thread: None,
                runs: vec![ManagedRun {
                    run_id: "run".into(),
                    thread_id: "thread".into(),
                    provider_instance_id: "antigravity".into(),
                    timing: timing.clone(),
                    selected_model: Some("gemini-4-neon".into()),
                    turns: vec![ManagedTurn {
                        provider_turn_id: "turn".into(),
                        timing,
                        executed_model: None,
                        usage: ManagedUsage {
                            scope: Some("main_agent"),
                            status: Some("complete"),
                            input_tokens: Some(1_000_000),
                            output_tokens: Some(1_000_000),
                            cached_input_tokens: Some(0),
                            ..Default::default()
                        },
                    }],
                }],
                transcript_steps: Vec::new(),
            }),
            steps: Vec::new(),
            compactions: Vec::new(),
            step_coverage: StepCoverage::None,
            usage_coverage: UsageCoverage::None,
        }],
        versions,
    )
    .unwrap();
    let before = store.manifest().clone();
    drop(store);
    let snapshot_files = || {
        fn collect(dir: &Path, files: &mut BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    collect(&path, files);
                } else if path.extension().is_some_and(|ext| ext == "parquet") {
                    files.insert(
                        path.clone(),
                        (
                            fs::read(path).unwrap(),
                            entry.metadata().unwrap().modified().unwrap(),
                        ),
                    );
                }
            }
        }
        let mut files = BTreeMap::new();
        collect(&store_root.join("analytics"), &mut files);
        files.retain(|path, _| !path.starts_with(store_root.join("analytics/dim_price")));
        files
    };
    let facts_before = snapshot_files();
    assert!(!facts_before.is_empty());
    let receiver_dir = home.root.join("receiver");
    let receiver = Receiver::start(&home, &receiver_dir, &cache);
    let token_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (token, _) = semon_push::read_token::create(&receiver_dir, token_time).unwrap();
    let spend = || {
        let response = receiver.request(
            "GET",
            "/api/analytics/spend?range=90d",
            &receiver.address,
            Some(token.expose()),
        );
        assert_eq!(response.status, 200, "{}", response.body);
        response.body["totals"]["24h"].clone()
    };
    let spending_a = spend();
    assert_eq!(spending_a["exact_usd"], 5.0);
    assert_eq!(spending_a["metered_exact_plus_proxy_usd"], 10.0);
    assert_eq!(spending_a["antigravity_list_usd"], 18.0);

    let version_b = publish_cache(2);
    assert_ne!(version_a, version_b);
    let start = Instant::now();
    successful(
        home.command(SEMON)
            .args(["analytics", "publish-prices", "--cache"])
            .arg(&cache)
            .output()
            .unwrap(),
    );
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let after = semon_asi::read_manifest(&store_root).unwrap().unwrap();
    assert_eq!(after.generation, before.generation + 1);
    let rate_file = after.files_of("dim_price").next().unwrap();
    assert_eq!(
        rate_file.path,
        format!("dim_price/g{}.parquet", after.generation)
    );
    assert_eq!(before.partitions, after.partitions);
    assert_eq!(before.checkpoints, after.checkpoints);
    assert_eq!(before.durable_revision, after.durable_revision);
    assert_eq!(facts_before, snapshot_files());
    let spending_b = spend();
    for key in [
        "exact_usd",
        "metered_exact_plus_proxy_usd",
        "antigravity_list_usd",
        "exact_plus_proxy_usd",
    ] {
        assert_eq!(
            spending_b[key],
            spending_a[key].as_f64().unwrap() * 2.0,
            "{key}"
        );
    }
    let coverage: Value = serde_json::from_slice(&successful(
        home.command(SEMON)
            .args(["analytics", "coverage", "--json", "--cache"])
            .arg(&cache)
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(coverage["active_price_version"], version_b);
}

#[test]
fn context_alerts_serve_canonical_files_and_use_the_matched_watermark_for_live_filters() {
    use std::fs;

    const ROUTE: &str = "/api/analytics/context-alerts";
    const DAY: &[u8] =
        include_bytes!("../../../docs/reference/fixtures/context-alerts-v1/24h-utc.json");
    const WEEK: &[u8] =
        include_bytes!("../../../docs/reference/fixtures/context-alerts-v1/7d-utc.json");

    let home = fixture::Fixture::new();
    let source = home.root.join("receiver");
    let snapshot_cache = home.root.join("snapshot-state/index.json");
    let analytics = home.root.join("snapshot-state/analytics-store/analytics");
    let dir = analytics.join("published/context-alerts");
    let start = |cache: &Path| {
        Receiver::start_with(&home, &source, cache, |command| {
            command.args(["--query-workers", "1"]);
        })
    };
    let receiver = start(&snapshot_cache);
    let (secret, _) =
        semon_push::read_token::create(&source, semon_push::simple_pair::now().unwrap()).unwrap();
    let id = semon_push::read_token::list(&source).unwrap().remove(0).0;
    let token = Some(secret.expose());
    let local = &receiver.address;
    let check = |receiver: &Receiver, path: &str, expected: u16, cache: &str| {
        let reply = receiver.request("GET", path, &receiver.address, token);
        assert_eq!(reply.status, expected, "{}", reply.body);
        let headers: Vec<_> = reply
            .headers
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("cache-control")
                    .then(|| value.trim())
            })
            .collect();
        assert_eq!(headers, [cache]);
        reply.body
    };
    assert_eq!(receiver.request("GET", ROUTE, local, None).status, 403);
    let cookie = format!("Cookie: semon_session={id}.{}", secret.expose());
    assert_eq!(
        receiver
            .request_with_headers("GET", ROUTE, local, [cookie.as_str()])
            .status,
        403
    );
    assert_eq!(
        receiver
            .request(
                "GET",
                &format!("{ROUTE}?%74={}", secret.expose()),
                local,
                token
            )
            .status,
        403
    );
    for suffix in ["?limit=201", "?window=7d&window=24h", "?unknown=value"] {
        check(&receiver, &format!("{ROUTE}{suffix}"), 400, "no-store");
    }
    let missing = check(&receiver, ROUTE, 503, "no-store");
    assert_eq!(missing["error"]["code"], "not_materialized");
    assert_eq!(missing["error"]["detail"], "snapshot_uninitialized");

    fs::create_dir_all(&dir).unwrap();
    let day = dir.join("24h-utc.json");
    fs::write(&day, b"{").unwrap();
    let broken = check(&receiver, ROUTE, 500, "no-store");
    assert_eq!(broken["error"]["code"], "internal_error");
    assert_eq!(broken["error"]["detail"], "snapshot_corrupt");

    fs::write(&day, DAY).unwrap();
    fs::write(dir.join("7d-utc.json"), WEEK).unwrap();
    for (suffix, range) in [("", "24h"), ("?window=24h", "24h"), ("?window=7d", "7d")] {
        let report = check(&receiver, &format!("{ROUTE}{suffix}"), 200, "max-age=300");
        assert_eq!(report["served_from"], "published_snapshot");
        assert_eq!(report["window"]["range"], range);
        assert_eq!(report["refresh_interval_seconds"], 300);
    }
    let replacement = day.with_extension("json.tmp");
    fs::write(&replacement, b"{").unwrap();
    fs::rename(replacement, &day).unwrap();
    let fallback = check(&receiver, ROUTE, 200, "max-age=300");
    assert_eq!(fallback["stale"], true);
    assert_eq!(fallback["summary"]["compactions"], 5);
    let filtered = format!("{ROUTE}?limit=100");
    let live = check(&receiver, &filtered, 503, "no-store");
    assert_eq!(live["error"]["detail"], "manifest_uninitialized");
    assert!(!analytics.join("manifest.json").exists());
    drop(receiver);

    // Keep the hand-written snapshots out of the store materialize initializes.
    let cache = home.root.join("state/index.json");
    let analytics = home.root.join("state/analytics-store/analytics");
    let receiver = start(&cache);
    successful(
        home.command(SEMON)
            .args([
                "analytics",
                "materialize",
                "--all",
                "--publish-context-alerts",
                "--cache",
            ])
            .arg(&cache)
            .env("SEMON_PRICING_REFRESH", "off")
            .output()
            .unwrap(),
    );
    let published = check(&receiver, ROUTE, 200, "max-age=300");
    assert_eq!(published["stale"], false);
    let same_window = check(&receiver, &filtered, 200, "no-store");
    assert_eq!(same_window["served_from"], "live_query");
    for key in [
        "as_of",
        "window",
        "thresholds",
        "summary",
        "coverage",
        "sessions",
        "compactions",
    ] {
        assert_eq!(same_window[key], published[key], "{key}");
    }
    let stamp = analytics.join("materialize-watermark.json");
    let mut mismatched: Value = serde_json::from_slice(&fs::read(&stamp).unwrap()).unwrap();
    mismatched["manifest_generation"] =
        json!(mismatched["manifest_generation"].as_u64().unwrap() + 1);
    fs::write(&stamp, serde_json::to_vec(&mismatched).unwrap()).unwrap();
    let fallback_clock = check(&receiver, &filtered, 200, "no-store");
    assert_eq!(fallback_clock["as_of"], fallback_clock["evaluated_at"]);
    fs::remove_file(&stamp).unwrap();
    let fallback_clock = check(&receiver, &filtered, 200, "no-store");
    assert_eq!(fallback_clock["as_of"], fallback_clock["evaluated_at"]);
}
